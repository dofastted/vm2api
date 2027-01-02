use crate::live_logs::{LiveLogs, live_entry_to_row, normalize_live_raw_entry};
use crate::logview;
use crate::sse::{SnapshotRequired, SseFrame};
use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, watch};
use vm2_store::Store;
use vm2_store::jscompat_local::{js_trim, parse_date_ms, to_js_string, truthy};
use vm2_store::usage_logs_view::{Built, SessionFilter, build_filter};

mod events;
mod subscription;
mod worker;

pub use events::{
    BroadcastItem, CompiledStreamFilter, KeyOwnerCheck, PublishedLogEvent, UsageLogStreamEvent,
    log_remove_sse_frame, snapshot_required_409_body, snapshot_required_sse_frame,
    usage_logs_stream_after,
};
pub use subscription::{SubscriberGuard, UsageLogSubscription};

pub const DEFAULT_RING_CAPACITY: usize = 2_000;
pub const DEFAULT_RING_MAX_AGE_MS: i64 = 120_000;
pub const DEFAULT_RING_MAX_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_BATCH_WINDOW_MS: u64 = 50;
pub const DEFAULT_BATCH_MAX_IDS: usize = 64;
pub const DEFAULT_BROADCAST_CAPACITY: usize = 2_048;
pub const DEFAULT_INGEST_QUEUE_CAPACITY: usize = 4_096;
pub const DEFAULT_SEND_TIMEOUT_MS: u64 = 5_000;
pub const DEFAULT_AUTH_RECHECK_INTERVAL_MS: u64 = 5_000;
const DEDUP_CACHE_MAX_ENTRIES: usize = 16_384;
const DEFAULT_RECHECK_MAX_ATTEMPTS: u8 = 3;
const DEFAULT_RECHECK_BASE_DELAY_MS: u64 = 250;
const DEFAULT_RECHECK_MAX_DELAY_MS: u64 = 5_000;
const DEFAULT_RECHECK_MAX_ENTRIES: usize = 2_048;
const DEFAULT_RECHECK_MAX_BYTES: usize = 8 * 1024 * 1024;
const DEFAULT_PENDING_MAX_ENTRIES: usize = 4_096;
const DEFAULT_PENDING_MAX_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_INFLIGHT_TRACKER_MAX_ENTRIES: usize = 8_192;
const DEFAULT_INFLIGHT_TRACKER_MAX_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_EVICTED_ACTIVE_MAX_TOMBSTONES: usize = 65_536;
pub const DEFAULT_SESSION_ALIAS_MAX_ENTRIES: usize = 1_024;
pub const DEFAULT_SESSION_ALIAS_MAX_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug)]
pub struct UsageLogStreamConfig {
    pub ring_capacity: usize,
    pub ring_max_age_ms: i64,
    pub ring_max_bytes: usize,
    pub batch_window: Duration,
    pub batch_max_ids: usize,
    pub broadcast_capacity: usize,
    pub ingest_queue_capacity: usize,
    pub send_timeout: Duration,
    pub auth_recheck_interval: Duration,
    pub recheck_max_attempts: u8,
    pub recheck_base_delay: Duration,
    pub recheck_max_entries: usize,
    pub recheck_max_bytes: usize,
    pub pending_max_entries: usize,
    pub pending_max_bytes: usize,
    pub inflight_tracker_max_entries: usize,
    pub inflight_tracker_max_bytes: usize,
    pub evicted_active_max_tombstones: usize,
    pub session_alias_max_entries: usize,
    pub session_alias_max_bytes: usize,
}

impl Default for UsageLogStreamConfig {
    fn default() -> Self {
        Self {
            ring_capacity: DEFAULT_RING_CAPACITY,
            ring_max_age_ms: DEFAULT_RING_MAX_AGE_MS,
            ring_max_bytes: DEFAULT_RING_MAX_BYTES,
            batch_window: Duration::from_millis(DEFAULT_BATCH_WINDOW_MS),
            batch_max_ids: DEFAULT_BATCH_MAX_IDS,
            broadcast_capacity: DEFAULT_BROADCAST_CAPACITY,
            ingest_queue_capacity: DEFAULT_INGEST_QUEUE_CAPACITY,
            send_timeout: Duration::from_millis(DEFAULT_SEND_TIMEOUT_MS),
            auth_recheck_interval: Duration::from_millis(DEFAULT_AUTH_RECHECK_INTERVAL_MS),
            recheck_max_attempts: DEFAULT_RECHECK_MAX_ATTEMPTS,
            recheck_base_delay: Duration::from_millis(DEFAULT_RECHECK_BASE_DELAY_MS),
            recheck_max_entries: DEFAULT_RECHECK_MAX_ENTRIES,
            recheck_max_bytes: DEFAULT_RECHECK_MAX_BYTES,
            pending_max_entries: DEFAULT_PENDING_MAX_ENTRIES,
            pending_max_bytes: DEFAULT_PENDING_MAX_BYTES,
            inflight_tracker_max_entries: DEFAULT_INFLIGHT_TRACKER_MAX_ENTRIES,
            inflight_tracker_max_bytes: DEFAULT_INFLIGHT_TRACKER_MAX_BYTES,
            evicted_active_max_tombstones: DEFAULT_EVICTED_ACTIVE_MAX_TOMBSTONES,
            session_alias_max_entries: DEFAULT_SESSION_ALIAS_MAX_ENTRIES,
            session_alias_max_bytes: DEFAULT_SESSION_ALIAS_MAX_BYTES,
        }
    }
}

#[derive(Default)]
pub struct UsageLogStreamMetrics {
    pub published_events: AtomicU64,
    pub published_inflight: AtomicU64,
    pub published_committed: AtomicU64,
    pub published_live_recent: AtomicU64,
    pub deduped_events: AtomicU64,
    pub missed_events: AtomicU64,
    pub dropped_slow_consumers: AtomicU64,
    pub lagged_disconnects: AtomicU64,
    pub send_timeout_disconnects: AtomicU64,
    pub session_alias_overflows: AtomicU64,
    pub conflict_409: AtomicU64,
    pub reconnects: AtomicU64,
    pub redis_reconnects: AtomicU64,
    pub epoch_resets: AtomicU64,
    pub pg_batch_queries: AtomicU64,
    pub pg_batch_rows: AtomicU64,
    pub pg_recheck_enqueued: AtomicU64,
    pub pg_recheck_resolved: AtomicU64,
    pub pg_recheck_expired: AtomicU64,
    pub backlog_pending_ids: AtomicUsize,
    pub ring_len: AtomicUsize,
    pub ring_bytes: AtomicUsize,
    pub active_subscribers: AtomicUsize,
}

impl UsageLogStreamMetrics {
    pub fn snapshot(&self) -> Value {
        json!({
            "published_events": self.published_events.load(Ordering::Relaxed),
            "published_inflight": self.published_inflight.load(Ordering::Relaxed),
            "published_committed": self.published_committed.load(Ordering::Relaxed),
            "published_live_recent": self.published_live_recent.load(Ordering::Relaxed),
            "deduped_events": self.deduped_events.load(Ordering::Relaxed),
            "missed_events": self.missed_events.load(Ordering::Relaxed),
            "dropped_slow_consumers": self.dropped_slow_consumers.load(Ordering::Relaxed),
            "lagged_disconnects": self.lagged_disconnects.load(Ordering::Relaxed),
            "send_timeout_disconnects": self.send_timeout_disconnects.load(Ordering::Relaxed),
            "session_alias_overflows": self.session_alias_overflows.load(Ordering::Relaxed),
            "conflict_409": self.conflict_409.load(Ordering::Relaxed),
            "reconnects": self.reconnects.load(Ordering::Relaxed),
            "redis_reconnects": self.redis_reconnects.load(Ordering::Relaxed),
            "epoch_resets": self.epoch_resets.load(Ordering::Relaxed),
            "pg_batch_queries": self.pg_batch_queries.load(Ordering::Relaxed),
            "pg_batch_rows": self.pg_batch_rows.load(Ordering::Relaxed),
            "pg_recheck_enqueued": self.pg_recheck_enqueued.load(Ordering::Relaxed),
            "pg_recheck_resolved": self.pg_recheck_resolved.load(Ordering::Relaxed),
            "pg_recheck_expired": self.pg_recheck_expired.load(Ordering::Relaxed),
            "backlog_pending_ids": self.backlog_pending_ids.load(Ordering::Relaxed),
            "ring_len": self.ring_len.load(Ordering::Relaxed),
            "ring_bytes": self.ring_bytes.load(Ordering::Relaxed),
            "active_subscribers": self.active_subscribers.load(Ordering::Relaxed),
        })
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn generate_epoch() -> String {
    let bytes = crate::jscompat_local::random_bytes::<8>();
    format!("ul-{}", hex::encode(bytes))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DedupEntry {
    committed: bool,
    hash: u64,
    len: usize,
    version: u64,
}

#[derive(Default)]
struct DedupState {
    by_request_id: IndexMap<String, DedupEntry>,
}

impl DedupState {
    fn accept(&mut self, request_id: &str, in_flight: bool, projected_json: &str) -> Option<u64> {
        let hash = fnv1a_64(projected_json.as_bytes());
        let len = projected_json.len();
        if let Some(prev) = self.by_request_id.get(request_id).copied() {
            if in_flight && prev.committed {
                // Never regress a completed request back to in-flight.
                return None;
            }
            if prev.committed == !in_flight && prev.hash == hash && prev.len == len {
                return None;
            }
            let next_ver = prev.version.saturating_add(1);
            self.by_request_id.shift_remove(request_id);
            self.by_request_id.insert(
                request_id.to_owned(),
                DedupEntry {
                    committed: !in_flight,
                    hash,
                    len,
                    version: next_ver,
                },
            );
            return Some(next_ver);
        }
        if self.by_request_id.len() >= DEDUP_CACHE_MAX_ENTRIES {
            self.by_request_id.shift_remove_index(0);
        }
        self.by_request_id.insert(
            request_id.to_owned(),
            DedupEntry {
                committed: !in_flight,
                hash,
                len,
                version: 1,
            },
        );
        Some(1)
    }

    fn clear(&mut self) {
        self.by_request_id.clear();
    }
}

const MAX_VERSIONS_PER_INFLIGHT: usize = 32;

#[derive(Clone)]
struct TrackedInflight {
    first_seq: u64,
    versions: Vec<PublishedLogEvent>,
    approx_bytes: usize,
}

#[derive(Clone)]
struct FinishedInflight {
    finish_seq: u64,
    start_seq: u64,
    versions: Vec<PublishedLogEvent>,
    approx_bytes: usize,
}

struct RingState {
    epoch: String,
    latest_seq: u64,
    total_bytes: usize,
    buffer: VecDeque<PublishedLogEvent>,
    /// Separate from `buffer` so long-running in-flight rows evicted from the ring still emit `log_remove` on resume.
    active_inflight: IndexMap<String, TrackedInflight>,
    active_inflight_bytes: usize,
    finished_inflight: VecDeque<FinishedInflight>,
    finished_inflight_bytes: usize,
    /// Tombstones for evicted active in-flight rows; cleared on completion to advance
    /// `inflight_incomplete_until_seq` so newer cursors recover instead of 409ing forever.
    evicted_active_inflight: IndexMap<String, u64>,
    evicted_active_overflowed: bool,
    inflight_incomplete_until_seq: u64,
    /// Zeroed on epoch reset so new-epoch events do not trigger spurious `api_keys` owner SELECTs.
    last_key_mutation_seq: u64,
    reset_coalesce_active: bool,
    /// Forces an epoch rotation before cursor resume after events were skipped while idle.
    idle_gap: bool,
}

impl RingState {
    fn new(epoch: String, cap: usize) -> Self {
        Self {
            epoch,
            latest_seq: 0,
            total_bytes: 0,
            buffer: VecDeque::with_capacity(cap.min(4096)),
            active_inflight: IndexMap::new(),
            active_inflight_bytes: 0,
            finished_inflight: VecDeque::new(),
            finished_inflight_bytes: 0,
            evicted_active_inflight: IndexMap::new(),
            evicted_active_overflowed: false,
            inflight_incomplete_until_seq: 0,
            last_key_mutation_seq: 0,
            reset_coalesce_active: false,
            idle_gap: false,
        }
    }

    fn reset_for_new_epoch(&mut self, next_epoch: String, coalesce_active: bool) {
        self.epoch = next_epoch;
        self.latest_seq = 0;
        self.total_bytes = 0;
        self.buffer.clear();
        self.active_inflight.clear();
        self.active_inflight_bytes = 0;
        self.finished_inflight.clear();
        self.finished_inflight_bytes = 0;
        self.evicted_active_inflight.clear();
        self.evicted_active_overflowed = false;
        self.inflight_incomplete_until_seq = 0;
        self.last_key_mutation_seq = 0;
        self.reset_coalesce_active = coalesce_active;
        self.idle_gap = false;
    }

    fn mark_evicted_active(&mut self, req_id: String, first_seq: u64, max_tombstones: usize) {
        if let Some(prev) = self.evicted_active_inflight.get_mut(&req_id) {
            *prev = (*prev).min(first_seq);
            return;
        }
        if self.evicted_active_inflight.len() >= max_tombstones {
            self.evicted_active_overflowed = true;
            return;
        }
        self.evicted_active_inflight.insert(req_id, first_seq);
    }

    fn record_inflight_transition(&mut self, ev: &PublishedLogEvent, cfg: &UsageLogStreamConfig) {
        let req_id = &ev.event.request_id;
        if req_id.is_empty() {
            return;
        }
        let max_entries = cfg.inflight_tracker_max_entries.max(1);
        let max_bytes = cfg.inflight_tracker_max_bytes.max(1024);
        let max_tombstones = cfg.evicted_active_max_tombstones.max(1);
        if ev.event.in_flight {
            if self.evicted_active_inflight.contains_key(req_id) {
                return;
            }
            let ev_bytes = ev.event.approx_bytes;
            let version_cap_hit = self
                .active_inflight
                .get(req_id)
                .is_some_and(|existing| existing.versions.len() >= MAX_VERSIONS_PER_INFLIGHT);
            if version_cap_hit {
                if let Some(dropped) = self.active_inflight.shift_remove(req_id) {
                    self.active_inflight_bytes = self
                        .active_inflight_bytes
                        .saturating_sub(dropped.approx_bytes);
                    self.mark_evicted_active(req_id.clone(), dropped.first_seq, max_tombstones);
                }
                return;
            }
            if let Some(existing) = self.active_inflight.get_mut(req_id) {
                existing.versions.push(ev.clone());
                existing.approx_bytes = existing.approx_bytes.saturating_add(ev_bytes);
                self.active_inflight_bytes = self.active_inflight_bytes.saturating_add(ev_bytes);
            } else {
                let entry = TrackedInflight {
                    first_seq: ev.seq,
                    versions: vec![ev.clone()],
                    approx_bytes: ev_bytes,
                };
                self.active_inflight_bytes = self.active_inflight_bytes.saturating_add(ev_bytes);
                self.active_inflight.insert(req_id.clone(), entry);
            }
            while self.active_inflight.len() > max_entries || self.active_inflight_bytes > max_bytes
            {
                if let Some((dropped_id, dropped)) = self.active_inflight.shift_remove_index(0) {
                    self.active_inflight_bytes = self
                        .active_inflight_bytes
                        .saturating_sub(dropped.approx_bytes);
                    self.mark_evicted_active(dropped_id, dropped.first_seq, max_tombstones);
                } else {
                    break;
                }
            }
        } else if self.evicted_active_inflight.shift_remove(req_id).is_some() {
            // Cursors `< ev.seq` cannot prove whether they saw this evicted in-flight row; `>= ev.seq` are clean.
            self.inflight_incomplete_until_seq = self.inflight_incomplete_until_seq.max(ev.seq);
        } else if let Some(tracked) = self.active_inflight.shift_remove(req_id) {
            self.active_inflight_bytes = self
                .active_inflight_bytes
                .saturating_sub(tracked.approx_bytes);
            let fin = FinishedInflight {
                finish_seq: ev.seq,
                start_seq: tracked.first_seq,
                versions: tracked.versions,
                approx_bytes: tracked.approx_bytes,
            };
            self.finished_inflight_bytes = self
                .finished_inflight_bytes
                .saturating_add(fin.approx_bytes);
            self.finished_inflight.push_back(fin);
            while self.finished_inflight.len() > max_entries
                || self.finished_inflight_bytes > max_bytes
            {
                if let Some(dropped) = self.finished_inflight.pop_front() {
                    self.finished_inflight_bytes = self
                        .finished_inflight_bytes
                        .saturating_sub(dropped.approx_bytes);
                    self.inflight_incomplete_until_seq =
                        self.inflight_incomplete_until_seq.max(dropped.finish_seq);
                } else {
                    break;
                }
            }
        }
    }

    fn prune(&mut self, now_ms: i64, cfg: &UsageLogStreamConfig) {
        while self.buffer.len() > cfg.ring_capacity {
            if let Some(ev) = self.buffer.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(ev.event.approx_bytes);
            }
        }
        while self.total_bytes > cfg.ring_max_bytes {
            if let Some(ev) = self.buffer.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(ev.event.approx_bytes);
            } else {
                break;
            }
        }
        if cfg.ring_max_age_ms > 0 {
            while let Some(front) = self.buffer.front() {
                if now_ms.saturating_sub(front.published_at_ms) > cfg.ring_max_age_ms {
                    if let Some(ev) = self.buffer.pop_front() {
                        self.total_bytes = self.total_bytes.saturating_sub(ev.event.approx_bytes);
                    }
                } else {
                    break;
                }
            }
        }
        if let Some(oldest) = self.buffer.front().map(|e| e.seq) {
            while let Some(front) = self.finished_inflight.front() {
                if front.finish_seq < oldest {
                    if let Some(ev) = self.finished_inflight.pop_front() {
                        self.finished_inflight_bytes =
                            self.finished_inflight_bytes.saturating_sub(ev.approx_bytes);
                    }
                } else {
                    break;
                }
            }
            if self.inflight_incomplete_until_seq > 0 && self.inflight_incomplete_until_seq < oldest
            {
                self.inflight_incomplete_until_seq = 0;
            }
        } else {
            self.finished_inflight.clear();
            self.finished_inflight_bytes = 0;
            if self.inflight_incomplete_until_seq <= self.latest_seq {
                self.inflight_incomplete_until_seq = 0;
            }
        }
    }

    fn prior_inflight_at(&self, seq: u64) -> Vec<PublishedLogEvent> {
        let mut out: Vec<PublishedLogEvent> = Vec::new();
        for t in self.active_inflight.values() {
            if t.first_seq <= seq {
                for v in &t.versions {
                    if v.seq <= seq {
                        out.push(v.clone());
                    }
                }
            }
        }
        for f in &self.finished_inflight {
            if f.start_seq <= seq && f.finish_seq > seq {
                for v in &f.versions {
                    if v.seq <= seq {
                        out.push(v.clone());
                    }
                }
            }
        }
        out
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum LogRowLocator {
    RequestId(String),
    RowId(String),
}

impl LogRowLocator {
    fn key_len(&self) -> usize {
        match self {
            Self::RequestId(s) | Self::RowId(s) => s.len(),
        }
    }

    fn as_str(&self) -> &str {
        match self {
            Self::RequestId(s) | Self::RowId(s) => s.as_str(),
        }
    }
}

enum IngestMsg {
    CommittedLocators {
        request_ids: Vec<String>,
        row_ids: Vec<String>,
        from_remote: bool,
        live_recent_fallbacks: HashMap<String, Value>,
    },
    Inflight {
        request_id: String,
        raw_entry: Value,
        now_ms: i64,
    },
    LiveRecent {
        request_id: String,
        raw_entry: Value,
        now_ms: i64,
    },
    FlushNow(tokio::sync::oneshot::Sender<()>),
}

fn is_explicit_live_recent_only(val: &Value) -> bool {
    val.get("_live_recent_only") == Some(&Value::Bool(true))
}

fn approx_value_bytes(val: &Value) -> usize {
    match val {
        Value::Null | Value::Bool(_) | Value::Number(_) => 16,
        Value::String(s) => s.len() + 24,
        Value::Array(arr) => 24 + arr.iter().map(approx_value_bytes).sum::<usize>(),
        Value::Object(map) => {
            32 + map
                .iter()
                .map(|(k, v)| k.len() + 16 + approx_value_bytes(v))
                .sum::<usize>()
        }
    }
}

struct PendingRecheck {
    attempts: u8,
    due_at: Instant,
    live_recent: Option<Value>,
    approx_bytes: usize,
}

pub struct UsageLogStreamHub {
    cfg: UsageLogStreamConfig,
    ring: Mutex<RingState>,
    dedup: Mutex<DedupState>,
    tx: broadcast::Sender<BroadcastItem>,
    auth_rev_tx: watch::Sender<u64>,
    metrics: Arc<UsageLogStreamMetrics>,
    last_subscriber_seen_ms: Arc<AtomicI64>,
    idle_gap_hint: AtomicBool,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    ingest_tx: mpsc::Sender<IngestMsg>,
    shutdown_tx: watch::Sender<bool>,
    worker_started: AtomicBool,
    worker_rx: Mutex<Option<mpsc::Receiver<IngestMsg>>>,
    worker_handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Drop for UsageLogStreamHub {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(handle) = self.worker_handle.get_mut().take() {
            handle.abort();
        }
    }
}

impl UsageLogStreamHub {
    pub fn new(store: Store, live: Arc<LiveLogs>, cfg: UsageLogStreamConfig) -> Arc<Self> {
        let clock_store = store.clone();
        let clock: Arc<dyn Fn() -> i64 + Send + Sync> = Arc::new(move || clock_store.now_ms());
        let (tx, _) = broadcast::channel(cfg.broadcast_capacity.max(16));
        let (auth_rev_tx, _) = watch::channel(0u64);
        let (ingest_tx, ingest_rx) = mpsc::channel(cfg.ingest_queue_capacity.max(32));
        let (shutdown_tx, _) = watch::channel(false);
        let hub = Arc::new(Self {
            ring: Mutex::new(RingState::new(generate_epoch(), cfg.ring_capacity.max(1))),
            dedup: Mutex::new(DedupState::default()),
            tx,
            auth_rev_tx,
            metrics: Arc::new(UsageLogStreamMetrics::default()),
            last_subscriber_seen_ms: Arc::new(AtomicI64::new(0)),
            idle_gap_hint: AtomicBool::new(false),
            clock,
            ingest_tx,
            shutdown_tx,
            worker_started: AtomicBool::new(false),
            worker_rx: Mutex::new(Some(ingest_rx)),
            worker_handle: Mutex::new(None),
            cfg,
        });
        hub.ensure_worker_started(store, live);
        hub
    }

    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(handle) = self.worker_handle.lock().take() {
            handle.abort();
        }
    }

    pub fn ensure_worker_started(self: &Arc<Self>, store: Store, live: Arc<LiveLogs>) {
        if self.worker_started.load(Ordering::Acquire) {
            return;
        }
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let Some(rx) = self.worker_rx.lock().take() else {
            return;
        };
        if self
            .worker_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let weak_hub = Arc::downgrade(self);
        let shutdown_rx = self.shutdown_tx.subscribe();
        let handle = tokio::spawn(async move {
            Self::run_worker(weak_hub, store, live, rx, shutdown_rx).await;
        });
        *self.worker_handle.lock() = Some(handle);
    }

    pub fn config(&self) -> &UsageLogStreamConfig {
        &self.cfg
    }

    pub fn send_timeout(&self) -> Duration {
        self.cfg.send_timeout
    }

    pub fn auth_recheck_interval(&self) -> Duration {
        self.cfg.auth_recheck_interval
    }

    pub fn metrics(&self) -> &Arc<UsageLogStreamMetrics> {
        &self.metrics
    }

    pub fn metrics_snapshot(&self) -> Value {
        self.metrics.snapshot()
    }

    pub fn current_epoch(&self) -> String {
        self.ring.lock().epoch.clone()
    }

    pub fn subscriber_count(&self) -> usize {
        self.metrics.active_subscribers.load(Ordering::Acquire)
    }

    pub fn now_ms(&self) -> i64 {
        (self.clock)()
    }

    pub fn bump_auth_revision(&self) {
        self.auth_rev_tx.send_modify(|v| *v = v.wrapping_add(1));
    }

    pub fn notify_key_ownership_changed(&self) {
        let mut g = self.ring.lock();
        g.last_key_mutation_seq = g.last_key_mutation_seq.max(g.latest_seq);
    }

    pub fn last_key_mutation_seq(&self) -> u64 {
        self.ring.lock().last_key_mutation_seq
    }

    pub fn needs_key_owner_recheck(&self, ev_epoch: &str, ev_seq: u64) -> bool {
        let g = self.ring.lock();
        if g.epoch != ev_epoch {
            true
        } else {
            ev_seq <= g.last_key_mutation_seq
        }
    }

    fn reset_epoch_inner(&self, reason: &str, coalesce: bool) -> String {
        let rotated = {
            let mut g = self.ring.lock();
            if coalesce && g.reset_coalesce_active && !g.evicted_active_overflowed {
                return g.epoch.clone();
            }
            let next_epoch = generate_epoch();
            g.reset_for_new_epoch(next_epoch.clone(), true);
            self.idle_gap_hint.store(false, Ordering::Release);
            self.metrics.ring_len.store(0, Ordering::Relaxed);
            self.metrics.ring_bytes.store(0, Ordering::Relaxed);
            self.metrics.epoch_resets.fetch_add(1, Ordering::Relaxed);
            let _ = self.tx.send(BroadcastItem::SnapshotRequired);
            next_epoch
        };
        self.dedup.lock().clear();
        tracing::info!(reason, new_epoch = %rotated, "usage-logs SSE hub epoch reset");
        rotated
    }

    pub fn reset_epoch(&self, reason: &str) -> String {
        self.reset_epoch_inner(reason, false)
    }

    pub fn reset_epoch_coalesced(&self, reason: &str) -> String {
        self.reset_epoch_inner(reason, true)
    }

    pub fn on_redis_reconnect(&self, gap_uncovered: bool) {
        self.metrics
            .redis_reconnects
            .fetch_add(1, Ordering::Relaxed);
        if gap_uncovered {
            self.reset_epoch("redis_reconnect_gap");
        }
    }

    async fn drain_live_phase(
        &self,
        store: &Store,
        pending: &mut IndexMap<String, (Value, i64, usize)>,
        pending_bytes: &mut usize,
        in_flight: bool,
    ) {
        let take = pending.len().min(self.cfg.batch_max_ids);
        if take == 0 {
            return;
        }
        let mut batch: Vec<(String, bool, Value, i64)> = Vec::with_capacity(take);
        for _ in 0..take {
            if let Some((id, (raw, ts, b))) = pending.shift_remove_index(0) {
                *pending_bytes = pending_bytes.saturating_sub(b);
                batch.push((id, in_flight, raw, ts));
            }
        }
        let now_ms = (self.clock)();
        if !self.has_recent_subscribers(now_ms) {
            self.mark_idle_gap();
            return;
        }
        self.hydrate_and_publish_live_batch(store, &batch).await;
    }

    async fn hydrate_and_publish_live_batch(
        &self,
        store: &Store,
        batch: &[(String, bool, Value, i64)],
    ) {
        if batch.is_empty() {
            return;
        }
        let mut ids = logview::NameIds::default();
        let push_uniq = |list: &mut Vec<String>, val: Option<String>| {
            if let Some(s) = val.filter(|s| !s.is_empty()) {
                if !list.contains(&s) {
                    list.push(s);
                }
            }
        };
        for (_, _, raw_entry, _) in batch {
            let live_obj = raw_entry.get("_live");
            let pick = |a: &str, b: &[&str]| -> Option<String> {
                live_obj
                    .and_then(|l| l.get(a))
                    .filter(|v| truthy(v))
                    .or_else(|| {
                        b.iter()
                            .find_map(|k| raw_entry.get(*k).filter(|v| truthy(v)))
                    })
                    .map(to_js_string)
            };
            push_uniq(
                &mut ids.user_ids,
                raw_entry
                    .get("user_id")
                    .filter(|v| truthy(v))
                    .map(to_js_string),
            );
            push_uniq(
                &mut ids.key_ids,
                raw_entry
                    .get("api_key_id")
                    .filter(|v| truthy(v))
                    .map(to_js_string),
            );
            push_uniq(&mut ids.vm_ids, pick("vm_id", &["vm_id"]));
            push_uniq(
                &mut ids.account_ids,
                pick("account_id", &["final_account_id", "account_id"]),
            );
        }
        let view = store.usage_logs_view(None);
        let (names, key_owners) = match tokio::time::timeout(Duration::from_millis(250), async {
            tokio::join!(
                logview::lookup_names(store, &ids),
                view.lookup_api_key_owners(&ids.key_ids)
            )
        })
        .await
        {
            Ok((names_res, owners_res)) => {
                let owners = match owners_res {
                    Ok(map) => map,
                    Err(e) => {
                        if !ids.key_ids.is_empty() {
                            tracing::warn!(
                                error = %e,
                                keys = ids.key_ids.len(),
                                "usage-logs SSE live batch key-owner lookup failed; failing closed"
                            );
                        }
                        HashMap::new()
                    }
                };
                (names_res.unwrap_or_default(), owners)
            }
            Err(_) => {
                if !ids.key_ids.is_empty() {
                    tracing::warn!(
                        keys = ids.key_ids.len(),
                        "usage-logs SSE live batch key-owner lookup timed out; failing closed"
                    );
                }
                (logview::Names::default(), HashMap::new())
            }
        };

        for (request_id, in_flight, raw_entry, now_ms) in batch {
            let normalized = normalize_live_raw_entry(raw_entry, *now_ms);
            let projected = live_entry_to_row(raw_entry, &names, *now_ms, &normalized);
            let created_at_ms = normalized
                .get("created_at")
                .and_then(|v| parse_date_ms(&to_js_string(v)))
                .unwrap_or(*now_ms);
            let row_id = normalized
                .get("id")
                .filter(|v| truthy(v))
                .map(to_js_string)
                .unwrap_or_else(|| format!("live_{request_id}"));
            let api_key_owner = normalized
                .get("api_key_id")
                .filter(|v| truthy(v))
                .map(to_js_string)
                .and_then(|kid| key_owners.get(&kid).cloned());

            self.publish_event(
                request_id.clone(),
                *in_flight,
                created_at_ms,
                row_id,
                normalized,
                api_key_owner,
                &projected,
                *now_ms,
                if *in_flight {
                    PublishSource::Inflight
                } else {
                    PublishSource::LiveRecentOnly
                },
            );
        }
    }

    async fn drain_committed_batch(
        &self,
        store: &Store,
        live: &LiveLogs,
        pending_ids: &mut IndexMap<LogRowLocator, (bool, Option<Value>, usize)>,
        pending_ids_bytes: &mut usize,
        rechecks: &mut HashMap<LogRowLocator, PendingRecheck>,
        rechecks_bytes: &mut usize,
    ) {
        let take = pending_ids.len().min(self.cfg.batch_max_ids);
        if take == 0 {
            return;
        }
        let mut batch: Vec<(LogRowLocator, bool, Option<Value>)> = Vec::with_capacity(take);
        for _ in 0..take {
            if let Some((loc, (from_remote, fb, b))) = pending_ids.shift_remove_index(0) {
                *pending_ids_bytes = pending_ids_bytes.saturating_sub(b);
                batch.push((loc, from_remote, fb));
            }
        }
        let now_ms = (self.clock)();
        if !self.has_recent_subscribers(now_ms) {
            self.mark_idle_gap();
            return;
        }
        let locs: Vec<LogRowLocator> = batch.iter().map(|(loc, _, _)| loc.clone()).collect();
        match self
            .hydrate_and_publish_pg_locators(store, live, &locs, now_ms)
            .await
        {
            Ok(found_locs) => {
                let mut overflowed = false;
                for (loc, from_remote, fb) in batch {
                    if found_locs.contains(&loc) {
                        if let Some(old) = rechecks.remove(&loc) {
                            *rechecks_bytes = rechecks_bytes.saturating_sub(old.approx_bytes);
                        }
                        continue;
                    }
                    let explicit_fb = fb.filter(is_explicit_live_recent_only);
                    if !from_remote {
                        if let Some(raw) = explicit_fb {
                            self.hydrate_and_publish_live_entry(
                                store,
                                loc.as_str(),
                                &raw,
                                false,
                                now_ms,
                            )
                            .await;
                            continue;
                        }
                    }
                    if !self.enqueue_recheck(rechecks, rechecks_bytes, loc, explicit_fb) {
                        overflowed = true;
                    }
                }
                if overflowed {
                    rechecks.clear();
                    *rechecks_bytes = 0;
                    self.reset_epoch("pg_recheck_queue_overflow");
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, count = locs.len(), "usage-logs SSE PG batch fetch failed; re-enqueuing with bounded backoff");
                let mut overflowed = false;
                for (loc, _from_remote, fb) in batch {
                    let explicit_fb = fb.filter(is_explicit_live_recent_only);
                    if !self.enqueue_recheck(rechecks, rechecks_bytes, loc, explicit_fb) {
                        overflowed = true;
                    }
                }
                if overflowed {
                    rechecks.clear();
                    *rechecks_bytes = 0;
                    self.reset_epoch("pg_recheck_queue_overflow");
                }
            }
        }
    }

    fn enqueue_recheck(
        &self,
        rechecks: &mut HashMap<LogRowLocator, PendingRecheck>,
        rechecks_bytes: &mut usize,
        loc: LogRowLocator,
        live_recent: Option<Value>,
    ) -> bool {
        if rechecks.contains_key(&loc) {
            return true;
        }
        let approx_bytes = loc.key_len() + live_recent.as_ref().map_or(0, approx_value_bytes) + 64;
        if rechecks.len() >= self.cfg.recheck_max_entries
            || rechecks_bytes.saturating_add(approx_bytes) > self.cfg.recheck_max_bytes
        {
            self.metrics.missed_events.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        self.metrics
            .pg_recheck_enqueued
            .fetch_add(1, Ordering::Relaxed);
        *rechecks_bytes = rechecks_bytes.saturating_add(approx_bytes);
        rechecks.insert(
            loc,
            PendingRecheck {
                attempts: 1,
                due_at: Instant::now() + self.cfg.recheck_base_delay,
                live_recent,
                approx_bytes,
            },
        );
        true
    }

    fn recheck_backoff(&self, attempts: u8) -> Duration {
        let shift = u32::from(attempts.min(5));
        let max_delay =
            Duration::from_millis(DEFAULT_RECHECK_MAX_DELAY_MS).max(self.cfg.recheck_base_delay);
        self.cfg
            .recheck_base_delay
            .saturating_mul(1 << shift)
            .min(max_delay)
    }

    async fn process_rechecks(
        &self,
        store: &Store,
        live: &LiveLogs,
        due_locs: &[LogRowLocator],
        rechecks: &mut HashMap<LogRowLocator, PendingRecheck>,
        rechecks_bytes: &mut usize,
    ) {
        let now_ms = (self.clock)();
        if !self.has_recent_subscribers(now_ms) {
            rechecks.clear();
            *rechecks_bytes = 0;
            self.mark_idle_gap();
            return;
        }
        match self
            .hydrate_and_publish_pg_locators(store, live, due_locs, now_ms)
            .await
        {
            Ok(found) => {
                let mut need_reset = false;
                for loc in due_locs {
                    if found.contains(loc) {
                        if let Some(old) = rechecks.remove(loc) {
                            *rechecks_bytes = rechecks_bytes.saturating_sub(old.approx_bytes);
                        }
                        self.metrics
                            .pg_recheck_resolved
                            .fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    let Some(entry) = rechecks.get_mut(loc) else {
                        continue;
                    };
                    if entry.attempts >= self.cfg.recheck_max_attempts {
                        let expired = rechecks.remove(loc);
                        if let Some(ref e) = expired {
                            *rechecks_bytes = rechecks_bytes.saturating_sub(e.approx_bytes);
                        }
                        self.metrics
                            .pg_recheck_expired
                            .fetch_add(1, Ordering::Relaxed);
                        if let Some(raw) = expired
                            .and_then(|e| e.live_recent)
                            .filter(is_explicit_live_recent_only)
                        {
                            self.hydrate_and_publish_live_entry(
                                store,
                                loc.as_str(),
                                &raw,
                                false,
                                now_ms,
                            )
                            .await;
                        } else {
                            // Never emit a fake terminal frame for normal PG-bound rows.
                            self.metrics.missed_events.fetch_add(1, Ordering::Relaxed);
                            need_reset = true;
                        }
                    } else {
                        let backoff = self.recheck_backoff(entry.attempts);
                        entry.attempts += 1;
                        entry.due_at = Instant::now() + backoff;
                    }
                }
                if need_reset {
                    self.reset_epoch("pg_recheck_exhausted");
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, count = due_locs.len(), "usage-logs SSE PG recheck failed; backing off");
                let mut need_reset = false;
                for loc in due_locs {
                    let Some(entry) = rechecks.get_mut(loc) else {
                        continue;
                    };
                    if entry.attempts >= self.cfg.recheck_max_attempts {
                        if let Some(old) = rechecks.remove(loc) {
                            *rechecks_bytes = rechecks_bytes.saturating_sub(old.approx_bytes);
                        }
                        self.metrics
                            .pg_recheck_expired
                            .fetch_add(1, Ordering::Relaxed);
                        self.metrics.missed_events.fetch_add(1, Ordering::Relaxed);
                        need_reset = true;
                    } else {
                        let backoff = self.recheck_backoff(entry.attempts);
                        entry.attempts += 1;
                        entry.due_at = Instant::now() + backoff;
                    }
                }
                if need_reset {
                    self.reset_epoch("pg_read_retries_exhausted");
                }
            }
        }
    }

    #[cfg(test)]
    pub async fn hydrate_and_publish_pg_ids(
        &self,
        store: &Store,
        live: &LiveLogs,
        request_ids: &[String],
        now_ms: i64,
    ) -> vm2_store::Result<HashSet<String>> {
        let locs: Vec<LogRowLocator> = request_ids
            .iter()
            .cloned()
            .map(LogRowLocator::RequestId)
            .collect();
        let found = self
            .hydrate_and_publish_pg_locators(store, live, &locs, now_ms)
            .await?;
        Ok(found
            .into_iter()
            .filter_map(|l| match l {
                LogRowLocator::RequestId(id) => Some(id),
                LogRowLocator::RowId(_) => None,
            })
            .collect())
    }

    async fn hydrate_and_publish_pg_locators(
        &self,
        store: &Store,
        live: &LiveLogs,
        locators: &[LogRowLocator],
        now_ms: i64,
    ) -> vm2_store::Result<HashSet<LogRowLocator>> {
        let mut req_ids: Vec<String> = Vec::new();
        let mut row_ids: Vec<String> = Vec::new();
        for loc in locators {
            match loc {
                LogRowLocator::RequestId(id) => req_ids.push(id.clone()),
                LogRowLocator::RowId(id) => row_ids.push(id.clone()),
            }
        }
        self.metrics
            .pg_batch_queries
            .fetch_add(1, Ordering::Relaxed);
        let view = store.usage_logs_view(None);
        let batch = view.fetch_by_locators(&req_ids, &row_ids).await?;
        if batch.rows.is_empty() {
            return Ok(HashSet::new());
        }
        self.metrics
            .pg_batch_rows
            .fetch_add(batch.rows.len() as u64, Ordering::Relaxed);

        let name_ids = logview::page_name_ids(&batch.rows, &batch.attempts);
        let (names, continuations) = tokio::join!(
            logview::lookup_names(store, &name_ids),
            logview::load_tool_continuations(store, &batch.rows)
        );
        let names = names?;
        let mut hydrated =
            logview::hydrate_with_names(&batch.rows, &batch.attempts, &names, &continuations);
        for row in &mut hydrated {
            if let Some(o) = row.as_object_mut() {
                o.insert("in_flight".into(), Value::Bool(false));
                o.insert("inFlight".into(), Value::Bool(false));
            }
        }

        let mut found = HashSet::with_capacity(batch.rows.len() * 2);
        for (raw_row, projected) in batch.rows.into_iter().zip(hydrated.into_iter()) {
            let req_id = raw_row
                .get("request_id")
                .filter(|v| truthy(v))
                .map(to_js_string)
                .unwrap_or_default();
            let row_id = raw_row
                .get("id")
                .filter(|v| truthy(v))
                .map(to_js_string)
                .unwrap_or_else(|| req_id.clone());
            if req_id.is_empty() && row_id.is_empty() {
                continue;
            }
            if !req_id.is_empty() {
                found.insert(LogRowLocator::RequestId(req_id.clone()));
                if let Some(m) = raw_row.as_object() {
                    live.finish(&req_id, Some(m), now_ms);
                }
            }
            if !row_id.is_empty() {
                found.insert(LogRowLocator::RowId(row_id.clone()));
            }
            let created_at_ms = raw_row
                .get("created_at")
                .and_then(|v| parse_date_ms(&to_js_string(v)))
                .unwrap_or(now_ms);
            let api_key_owner = raw_row
                .get("api_key_id")
                .filter(|v| truthy(v))
                .map(to_js_string)
                .and_then(|kid| batch.api_key_owners.get(&kid).cloned());

            self.publish_event(
                req_id,
                false,
                created_at_ms,
                row_id,
                raw_row,
                api_key_owner,
                &projected,
                now_ms,
                PublishSource::Committed,
            );
        }
        Ok(found)
    }

    async fn hydrate_and_publish_live_entry(
        &self,
        store: &Store,
        request_id: &str,
        raw_entry: &Value,
        in_flight: bool,
        now_ms: i64,
    ) {
        let normalized = normalize_live_raw_entry(raw_entry, now_ms);
        let mut ids = logview::NameIds::default();
        let live_obj = raw_entry.get("_live");
        let pick = |a: &str, b: &[&str]| -> Option<String> {
            live_obj
                .and_then(|l| l.get(a))
                .filter(|v| truthy(v))
                .or_else(|| {
                    b.iter()
                        .find_map(|k| raw_entry.get(*k).filter(|v| truthy(v)))
                })
                .map(to_js_string)
        };
        if let Some(u) = raw_entry
            .get("user_id")
            .filter(|v| truthy(v))
            .map(to_js_string)
        {
            ids.user_ids.push(u);
        }
        if let Some(k) = raw_entry
            .get("api_key_id")
            .filter(|v| truthy(v))
            .map(to_js_string)
        {
            ids.key_ids.push(k);
        }
        if let Some(v) = pick("vm_id", &["vm_id"]) {
            ids.vm_ids.push(v);
        }
        if let Some(a) = pick("account_id", &["final_account_id", "account_id"]) {
            ids.account_ids.push(a);
        }
        let view = store.usage_logs_view(None);
        let (names_res, key_owners_res) = tokio::join!(
            logview::lookup_names(store, &ids),
            view.lookup_api_key_owners(&ids.key_ids)
        );
        let names = names_res.unwrap_or_default();
        let key_owners = match key_owners_res {
            Ok(map) => map,
            Err(e) => {
                if !ids.key_ids.is_empty() {
                    tracing::warn!(
                        error = %e,
                        keys = ids.key_ids.len(),
                        "usage-logs SSE live entry key-owner lookup failed; failing closed"
                    );
                }
                HashMap::new()
            }
        };
        let projected = live_entry_to_row(raw_entry, &names, now_ms, &normalized);
        let created_at_ms = normalized
            .get("created_at")
            .and_then(|v| parse_date_ms(&to_js_string(v)))
            .unwrap_or(now_ms);
        let row_id = normalized
            .get("id")
            .filter(|v| truthy(v))
            .map(to_js_string)
            .unwrap_or_else(|| format!("live_{request_id}"));
        let api_key_owner = normalized
            .get("api_key_id")
            .filter(|v| truthy(v))
            .map(to_js_string)
            .and_then(|kid| key_owners.get(&kid).cloned());

        self.publish_event(
            request_id.to_owned(),
            in_flight,
            created_at_ms,
            row_id,
            normalized,
            api_key_owner,
            &projected,
            now_ms,
            if in_flight {
                PublishSource::Inflight
            } else {
                PublishSource::LiveRecentOnly
            },
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishSource {
    Inflight,
    Committed,
    LiveRecentOnly,
}
