//! Real-time usage-logs SSE hub (`GET /api/panel/usage-logs/stream`).
//!
//! Architecture (audit §4):
//! - Single publisher task batches incoming committed `request_id`s by **50 ms or 64 IDs** and
//!   hydrates each batch ONCE from PostgreSQL (`usage_logs` + `request_attempts` + `api_keys`
//!   owners + `logview::lookup_names` + `logview::load_tool_continuations`), sharing both PG
//!   queries and pre-serialized single-row JSON across all subscribers.
//! - Bounded per-process event ring (default 2,000 events + 120 s age cap + 16 MiB byte cap)
//!   with opaque `<epoch>:<seq>` cursors (`?after=` taking precedence over `Last-Event-ID`).
//! - Pre-header invalid/stale/evicted/ahead cursors return HTTP 409 `{"ok":false,"code":"snapshot_required",...}`.
//! - Mid-stream lag or epoch reset emits `event: snapshot_required` (`data: {"code":"snapshot_required"}`,
//!   no `id:`) and closes the stream.
//! - In-flight requests (`mark_inflight`) emit `event: log` with `inFlight: true` (projected via
//!   `live_logs::live_entry_to_row`); PG commits emit `event: log` with `inFlight: false`
//!   (projected via `logview::hydrate_with_names`, identical field-for-field to `GET /api/panel/usage-logs`).
//! - Content-fingerprint deduplication suppresses duplicate hints/ZSET rescans while allowing
//!   legitimate upserts (in-flight -> completed, late attempts, tool-continuation merges).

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
/// Default safety cap on lightweight evicted-active tombstones (`request_id -> first_seq`)
/// before triggering a coalesced epoch reset.
pub const DEFAULT_EVICTED_ACTIVE_MAX_TOMBSTONES: usize = 65_536;
/// Default per-SSE-connection cap on distinct learned `(alias, scope)` session pairs.
/// Normal sessions correlate 1-to-1 or 1-to-few; 1,024 leaves generous headroom while keeping
/// long-lived SSE memory strictly bounded.
pub const DEFAULT_SESSION_ALIAS_MAX_ENTRIES: usize = 1_024;
/// Default per-SSE-connection byte cap on learned session aliases (`clients` + `outbound`).
pub const DEFAULT_SESSION_ALIAS_MAX_BYTES: usize = 256 * 1024;

/// Tuning parameters for [`UsageLogStreamHub`].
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

/// Metrics counters exposed via [`UsageLogStreamHub::metrics_snapshot`] and
/// `GET /api/panel/database/metrics`.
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

/// One hydrated log row ready for SSE delivery and replay.
#[derive(Clone, Debug)]
pub struct UsageLogStreamEvent {
    pub request_id: String,
    pub version: u64,
    pub in_flight: bool,
    pub created_at_ms: i64,
    pub row_id: String,
    /// Enriched raw row (exact shape produced by `ec::enrich_log_row` or `normalize_live_raw_entry`),
    /// used to evaluate any subscriber's filter predicates without re-querying PG.
    pub raw_row: Arc<Value>,
    /// Authoritative `api_keys.user_id` owner at publish time (for tenant ownership checks).
    pub api_key_owner: Option<String>,
    /// Display `keyName` embedded in `projected_json` at publish time (enables zero-parse replay
    /// fast path when key display name is unchanged).
    pub published_key_name: Option<String>,
    /// Pre-serialized single-row JSON matching `GET /api/panel/usage-logs` `logs[]` item.
    pub projected_json: Arc<String>,
    /// Approximate memory footprint in bytes for bounded ring accounting.
    pub approx_bytes: usize,
}

impl UsageLogStreamEvent {
    pub fn api_key_id(&self) -> Option<String> {
        self.raw_row
            .get("api_key_id")
            .filter(|v| truthy(v))
            .map(to_js_string)
    }
}

/// Sequenced item inside the event ring.
#[derive(Clone, Debug)]
pub struct PublishedLogEvent {
    pub cursor: String,
    pub epoch: String,
    pub seq: u64,
    pub published_at_ms: i64,
    pub event: Arc<UsageLogStreamEvent>,
}

impl PublishedLogEvent {
    pub fn to_sse_frame(&self) -> SseFrame {
        SseFrame::Event {
            id: Some(self.cursor.clone()),
            event: Some("log".to_owned()),
            data: (*self.event.projected_json).clone(),
        }
    }

    /// Emit an SSE `log` frame for replay, re-projecting `keyName` against current `api_keys`
    /// state so renamed or deleted keys match `GET /api/panel/usage-logs` field-for-field.
    /// Zero JSON parsing when `key_names` is absent or the key's display name is unchanged.
    pub fn to_sse_frame_with_key_names(
        &self,
        key_names: Option<&HashMap<String, String>>,
    ) -> SseFrame {
        let Some(names) = key_names else {
            return self.to_sse_frame();
        };
        let Some(kid) = self.event.api_key_id() else {
            return self.to_sse_frame();
        };
        let current_name = names.get(&kid);
        if current_name == self.event.published_key_name.as_ref() {
            return self.to_sse_frame();
        }
        if let Ok(Value::Object(mut obj)) =
            serde_json::from_str::<Value>(&self.event.projected_json)
        {
            obj.insert(
                "keyName".into(),
                current_name
                    .map(|s| Value::String(s.clone()))
                    .unwrap_or(Value::Null),
            );
            return SseFrame::Event {
                id: Some(self.cursor.clone()),
                event: Some("log".to_owned()),
                data: Value::Object(obj).to_string(),
            };
        }
        self.to_sse_frame()
    }
}

/// Broadcast channel payload delivered to live subscribers.
#[derive(Clone, Debug)]
pub enum BroadcastItem {
    Event(PublishedLogEvent),
    SnapshotRequired,
}

/// Exact HTTP 409 body for pre-header `snapshot_required` rejections (strictly two fields).
pub fn snapshot_required_409_body(_err: &SnapshotRequired) -> Value {
    json!({
        "ok": false,
        "code": "snapshot_required",
    })
}

/// Exact mid-stream SSE frame when a subscriber lags or the server resets the epoch (no `id:`).
pub fn snapshot_required_sse_frame() -> SseFrame {
    SseFrame::Event {
        id: None,
        event: Some("snapshot_required".to_owned()),
        data: r#"{"code":"snapshot_required"}"#.to_owned(),
    }
}

/// Exact mid-stream SSE frame emitted when a previously-delivered in-flight row finishes into a
/// terminal state that is muted or no longer matches the subscriber's filter.
pub fn log_remove_sse_frame(cursor: &str, request_id: &str) -> SseFrame {
    SseFrame::Event {
        id: Some(cursor.to_owned()),
        event: Some("log_remove".to_owned()),
        data: json!({
            "requestId": request_id,
            "request_id": request_id,
        })
        .to_string(),
    }
}

/// Parse `?after=` (taking precedence when non-empty) else `Last-Event-ID`, matching
/// `P/streams.rs::scheduler_events_params`.
pub fn usage_logs_stream_after(search: &str, last_event_id: &str) -> Option<String> {
    let q = search.strip_prefix('?').unwrap_or(search);
    let raw_after = url::form_urlencoded::parse(q.as_bytes())
        .find(|(k, _)| k == "after")
        .map(|(_, v)| v.into_owned())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| last_event_id.to_owned());
    let trimmed = js_trim(&raw_after);
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

// ------------------------------------------------------------------------------ compiled filter

/// Compiled stream filter delegating directly to `vm2_store::usage_logs_view::Built` so SSE
/// filtering shares one single source of truth with `GET /api/panel/usage-logs` SQL + `keep()`.
pub struct CompiledStreamFilter {
    pub owner_user_id: Option<String>,
    built: Built,
    session_alias_max_entries: usize,
    session_alias_max_bytes: usize,
}

/// How [`CompiledStreamFilter::matches`] evaluates `api_key_id` tenant ownership.
///
/// Never uses `Option` so callers cannot accidentally fall back to publish-time ownership when a
/// PG lookup errors (fail-closed tenant isolation).
#[derive(Clone, Copy, Debug)]
pub enum KeyOwnerCheck<'a> {
    /// Authoritative current owners from PG (`SELECT id, user_id FROM api_keys WHERE deleted_at IS NULL`).
    /// NEVER falls back to publish-time `ev.api_key_owner`.
    Authoritative(&'a HashMap<String, String>),
    /// Trust `ev.api_key_owner` populated by the publisher from PG (which itself fails closed to
    /// `None` whenever owner lookup fails or times out).
    PublishTime,
    /// Fail-closed: deny all rows that rely solely on `api_key_id` ownership.
    FailClosed,
}

impl CompiledStreamFilter {
    /// Compile `filters` (from `usage_log_filters`) with `default_muted` via `build_filter`.
    /// Explicitly ignores `limit`, `cursor_created_at`, and `cursor_id`.
    pub fn compile(fl: &Map<String, Value>, default_muted: &[String]) -> Self {
        let sessions = SessionFilter::from_filters(fl);
        Self::compile_with_sessions(fl, default_muted, &sessions)
    }

    /// Compile `filters` with a pre-resolved tenant-scoped [`SessionFilter`] (matching
    /// `handlers/logs.rs::session_context` so SSE and `GET /api/panel/usage-logs` share identical
    /// dual-side session correlation) using default SSE alias caps.
    pub fn compile_with_sessions(
        fl: &Map<String, Value>,
        default_muted: &[String],
        sessions: &SessionFilter,
    ) -> Self {
        Self::compile_with_sessions_and_limits(
            fl,
            default_muted,
            sessions,
            DEFAULT_SESSION_ALIAS_MAX_ENTRIES,
            DEFAULT_SESSION_ALIAS_MAX_BYTES,
        )
    }

    /// Compile `filters` with a pre-resolved [`SessionFilter`] and explicit per-connection
    /// session alias entry/byte caps.
    pub fn compile_with_sessions_and_limits(
        fl: &Map<String, Value>,
        default_muted: &[String],
        sessions: &SessionFilter,
        session_alias_max_entries: usize,
        session_alias_max_bytes: usize,
    ) -> Self {
        let built = build_filter(fl, default_muted, false, sessions);
        let owner_user_id = built.owner_user_id().map(str::to_owned);
        Self {
            owner_user_id,
            built,
            session_alias_max_entries,
            session_alias_max_bytes,
        }
    }

    /// Whether this filter has an active dual-side session predicate.
    pub fn session_filter_active(&self) -> bool {
        self.built.session_filter_active()
    }

    /// Current learned `(alias_entries, alias_approx_bytes)` on this stream filter.
    pub fn session_alias_stats(&self) -> (usize, usize) {
        self.built.session_alias_stats()
    }

    /// Configured `(max_entries, max_bytes)` for learned session aliases on this stream filter.
    pub fn session_alias_limits(&self) -> (usize, usize) {
        (self.session_alias_max_entries, self.session_alias_max_bytes)
    }

    /// Returns `true` when `ev` belongs directly to `self.owner_user_id` via `user_id` or
    /// `vm_owner_user_id` (without needing an `api_keys` ownership lookup).
    pub fn is_directly_owned(&self, ev: &UsageLogStreamEvent) -> bool {
        self.built
            .is_directly_owned(ev.raw_row.as_ref(), ev.in_flight)
    }

    /// Learn a tenant-scoped `(session_id, outbound_session_id)` alias pair when `ev` belongs to
    /// the subscriber's owner scope, strictly respecting per-connection entry and byte caps.
    /// Returns `false` (without mutating the alias maps) if adding a new pair would exceed limits
    /// so the caller can fail closed via `snapshot_required` without dropping or leaking rows.
    #[must_use]
    pub fn learn_session_if_owned(
        &mut self,
        ev: &UsageLogStreamEvent,
        key_owners: KeyOwnerCheck<'_>,
    ) -> bool {
        if !self.built.session_filter_active() {
            return true;
        }
        let owner = self.owner_user_id.as_deref();
        let owned = self
            .built
            .matches_owner(ev.raw_row.as_ref(), ev.in_flight, |kid| {
                let Some(want_owner) = owner else {
                    return true;
                };
                match key_owners {
                    KeyOwnerCheck::Authoritative(map) => {
                        map.get(kid).is_some_and(|u| u == want_owner)
                    }
                    KeyOwnerCheck::PublishTime => ev.api_key_owner.as_deref() == Some(want_owner),
                    KeyOwnerCheck::FailClosed => false,
                }
            });
        if !owned {
            return true;
        }
        self.built.learn_session_bounded(
            ev.raw_row.as_ref(),
            self.session_alias_max_entries,
            self.session_alias_max_bytes,
        )
    }

    /// Evaluate whether `ev` is visible and matches all filters using `Built::matches_row`.
    pub fn matches(&self, ev: &UsageLogStreamEvent, key_owners: KeyOwnerCheck<'_>) -> bool {
        let owner = self.owner_user_id.as_deref();
        self.built
            .matches_row(ev.raw_row.as_ref(), ev.in_flight, |kid| {
                let Some(want_owner) = owner else {
                    return true;
                };
                match key_owners {
                    KeyOwnerCheck::Authoritative(map) => {
                        map.get(kid).is_some_and(|u| u == want_owner)
                    }
                    KeyOwnerCheck::PublishTime => ev.api_key_owner.as_deref() == Some(want_owner),
                    KeyOwnerCheck::FailClosed => false,
                }
            })
    }
}

// ------------------------------------------------------------------------------ bounded ring & dedup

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
    /// Returns `Some(next_version)` if the event should be published, or `None` if it is a
    /// duplicate or stale regression (e.g., late in-flight event after a committed row).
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

/// Maximum distinct in-flight versions retained per active request before falling back to an
/// evicted tombstone (prevents unbounded per-request memory growth while keeping exact
/// intermediate filter-match reconstruction for normal requests).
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
    /// Separate from `buffer` so long-running in-flight requests whose start frames were evicted
    /// from the bounded event ring can still trigger `log_remove` on cursor resume.
    active_inflight: IndexMap<String, TrackedInflight>,
    active_inflight_bytes: usize,
    /// Transitions from in-flight -> terminal whose `finish_seq` is still inside the replayable
    /// ring window (pruned once `finish_seq < oldest_ring_seq`).
    finished_inflight: VecDeque<FinishedInflight>,
    finished_inflight_bytes: usize,
    /// Lightweight tombstones (`request_id -> first_seq`) for in-flight requests evicted from
    /// `active_inflight` due to capacity or per-request version limit. Removed as soon as each
    /// request finishes (`in_flight == false`), advancing `inflight_incomplete_until_seq` so
    /// subsequent cursors recover cleanly instead of returning HTTP 409 forever.
    evicted_active_inflight: IndexMap<String, u64>,
    /// True only if `evicted_active_inflight` itself exceeded `MAX_EVICTED_ACTIVE_TOMBSTONES`.
    evicted_active_overflowed: bool,
    /// Highest `finish_seq` of an evicted/untracked in-flight request whose completion is still
    /// inside the replayable ring window; any cursor with `seq < inflight_incomplete_until_seq`
    /// fails closed with HTTP 409, while cursors `>= inflight_incomplete_until_seq` succeed.
    inflight_incomplete_until_seq: u64,
    /// Per-epoch key mutation watermark; zeroed on every epoch reset so new-epoch events do not
    /// trigger spurious `api_keys` owner SELECTs.
    last_key_mutation_seq: u64,
    /// True after an epoch reset until either a new subscriber connects or a new event publishes;
    /// coalesces burst queue-overflow resets into a single epoch rotation.
    reset_coalesce_active: bool,
    /// Set when the worker skipped PG hydration while idle (no subscribers past ring window);
    /// forces an epoch rotation before serving any subsequent cursor resume.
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
                // Already tombstoned as evicted; wait for terminal `!in_flight` to reclaim.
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
            // The previously evicted in-flight request has now completed: cursors `< ev.seq`
            // cannot prove whether they saw it in-flight, while cursors `>= ev.seq` are clean.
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
        // Any finished in-flight transition whose `finish_seq` fell behind `oldest_ring_seq`
        // can never be replayed by a valid cursor (cursors before `oldest - 1` return 409).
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

// ------------------------------------------------------------------------------ ingest worker

/// Typed row locator separating `usage_logs.request_id` from primary-key `usage_logs.id`
/// (used when a committed row has `request_id IS NULL`).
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
    /// `Some` ONLY for entries explicitly marked `_live_recent_only: true`.
    live_recent: Option<Value>,
    approx_bytes: usize,
}

/// Active subscription guard; keeps `active_subscribers` accurate on drop.
pub struct SubscriberGuard {
    metrics: Arc<UsageLogStreamMetrics>,
    last_seen: Arc<AtomicI64>,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl Drop for SubscriberGuard {
    fn drop(&mut self) {
        self.metrics
            .active_subscribers
            .fetch_sub(1, Ordering::AcqRel);
        self.last_seen.store((self.clock)(), Ordering::Release);
    }
}

/// Result of [`UsageLogStreamHub::subscribe`].
pub struct UsageLogSubscription {
    pub replay: Vec<PublishedLogEvent>,
    /// In-flight events published at or before the resumed `?after=` cursor that had not yet
    /// transitioned to a terminal event at `<= after_seq`, so the subscriber can initialize its
    /// `sent_inflight_ids` set without cross-tenant leaks.
    pub prior_inflight: Vec<PublishedLogEvent>,
    pub rx: broadcast::Receiver<BroadcastItem>,
    pub auth_rev_rx: watch::Receiver<u64>,
    pub guard: SubscriberGuard,
}

/// Shared per-process usage-logs SSE hub.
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

    /// Explicitly cancel the background batching/hydration worker.
    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(handle) = self.worker_handle.lock().take() {
            handle.abort();
        }
    }

    /// Spawn the single background batching/hydration worker if a Tokio runtime is active and it
    /// has not been started yet.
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

    /// Wake active session streams to re-verify session/role validity immediately (e.g. after
    /// `POST /api/panel/logout` or `/api/panel/users*` mutations).
    pub fn bump_auth_revision(&self) {
        self.auth_rev_tx.send_modify(|v| *v = v.wrapping_add(1));
    }

    /// Record that an `api_keys` mutation occurred at the current ring sequence (scoped to the
    /// current epoch) so any live tenant subscriber delivering an event published at or before
    /// that seq re-verifies current key ownership against PG (fail-closed on error).
    pub fn notify_key_ownership_changed(&self) {
        let mut g = self.ring.lock();
        g.last_key_mutation_seq = g.last_key_mutation_seq.max(g.latest_seq);
    }

    pub fn last_key_mutation_seq(&self) -> u64 {
        self.ring.lock().last_key_mutation_seq
    }

    /// Returns `true` when `(ev_epoch, ev_seq)` must re-verify `api_keys` ownership against PG.
    /// Scoped per epoch so an epoch reset clears stale mutation watermarks from prior epochs.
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

    /// Rotate the hub epoch, clear the ring, zero per-epoch key mutation seq, and push
    /// `snapshot_required` to every currently connected subscriber so clients re-fetch the
    /// first page snapshot.
    pub fn reset_epoch(&self, reason: &str) -> String {
        self.reset_epoch_inner(reason, false)
    }

    /// Coalesced epoch reset for burst queue-overflow paths: executes at most once until a new
    /// event is published or a new subscriber connects, avoiding reset storms under backpressure.
    pub fn reset_epoch_coalesced(&self, reason: &str) -> String {
        self.reset_epoch_inner(reason, true)
    }

    /// Notify that Redis Pub/Sub reconnected; if cross-process continuity could not be proven
    /// (`gap_uncovered`), rotate epoch so clients resync cleanly.
    pub fn on_redis_reconnect(&self, gap_uncovered: bool) {
        self.metrics
            .redis_reconnects
            .fetch_add(1, Ordering::Relaxed);
        if gap_uncovered {
            self.reset_epoch("redis_reconnect_gap");
        }
    }

    /// Validate `after` cursor and atomically snapshot `(replay, live rx)` under the ring lock.
    pub fn subscribe(
        &self,
        after: Option<&str>,
        now_ms: i64,
    ) -> Result<UsageLogSubscription, SnapshotRequired> {
        let mut g = self.ring.lock();
        if g.idle_gap {
            g.reset_for_new_epoch(generate_epoch(), false);
            self.idle_gap_hint.store(false, Ordering::Release);
            self.metrics.ring_len.store(0, Ordering::Relaxed);
            self.metrics.ring_bytes.store(0, Ordering::Relaxed);
            self.metrics.epoch_resets.fetch_add(1, Ordering::Relaxed);
        }
        g.prune(now_ms, &self.cfg);
        self.metrics
            .ring_len
            .store(g.buffer.len(), Ordering::Relaxed);
        self.metrics
            .ring_bytes
            .store(g.total_bytes, Ordering::Relaxed);

        let oldest = g.buffer.front().map_or(0, |e| e.seq);
        let latest = g.latest_seq;
        let err = |message: String| {
            self.metrics.conflict_409.fetch_add(1, Ordering::Relaxed);
            SnapshotRequired {
                message,
                current_epoch: g.epoch.clone(),
                oldest_seq: oldest,
                latest_seq: latest,
            }
        };

        let (replay, prior_inflight) = match after.map(js_trim).filter(|s| !s.is_empty()) {
            None => {
                let prior = g
                    .active_inflight
                    .values()
                    .flat_map(|t| t.versions.iter().cloned())
                    .collect();
                (Vec::new(), prior)
            }
            Some(cursor) => {
                self.metrics.reconnects.fetch_add(1, Ordering::Relaxed);
                let Some((epoch, seq_str)) = cursor.rsplit_once(':') else {
                    return Err(err(format!(
                        "invalid cursor '{cursor}', expected '<epoch>:<seq>'"
                    )));
                };
                let Ok(seq) = seq_str.parse::<u64>() else {
                    return Err(err(format!("invalid sequence in cursor '{cursor}'")));
                };
                if epoch != g.epoch {
                    return Err(err(format!(
                        "cursor epoch '{epoch}' does not match current epoch '{}'",
                        g.epoch
                    )));
                }
                if seq > latest {
                    return Err(err(format!(
                        "cursor seq {seq} is ahead of latest seq {latest}"
                    )));
                }
                if latest > seq && (oldest == 0 || oldest > seq.saturating_add(1)) {
                    return Err(err(format!(
                        "cursor seq {seq} evicted from bounded ring (oldest={oldest}, latest={latest})"
                    )));
                }
                let has_evicted_active_at_or_before_seq = g.evicted_active_overflowed
                    || g.evicted_active_inflight
                        .values()
                        .any(|&first_seq| first_seq <= seq);
                if has_evicted_active_at_or_before_seq || seq < g.inflight_incomplete_until_seq {
                    return Err(err(format!(
                        "in-flight tracking state incomplete for cursor seq {seq}; snapshot required"
                    )));
                }
                let prior = g.prior_inflight_at(seq);
                let replay = g.buffer.iter().filter(|e| e.seq > seq).cloned().collect();
                (replay, prior)
            }
        };

        g.reset_coalesce_active = false;
        g.idle_gap = false;
        self.idle_gap_hint.store(false, Ordering::Release);
        let rx = self.tx.subscribe();
        self.metrics
            .active_subscribers
            .fetch_add(1, Ordering::SeqCst);
        self.last_subscriber_seen_ms.store(now_ms, Ordering::SeqCst);
        drop(g);
        // Pair with `has_recent_subscribers_or_mark_idle`'s `SeqCst` fence so any concurrent
        // producer write + interest check is linearly ordered with this subscribe + snapshot.
        std::sync::atomic::fence(Ordering::SeqCst);
        let guard = SubscriberGuard {
            metrics: Arc::clone(&self.metrics),
            last_seen: Arc::clone(&self.last_subscriber_seen_ms),
            clock: Arc::clone(&self.clock),
        };
        Ok(UsageLogSubscription {
            replay,
            prior_inflight,
            rx,
            auth_rev_rx: self.auth_rev_tx.subscribe(),
            guard,
        })
    }

    /// Non-blocking publish of one pre-hydrated event into the ring and broadcast channel.
    /// Returns `Some(PublishedLogEvent)` if published, or `None` if suppressed by deduplication.
    #[allow(clippy::too_many_arguments)]
    pub fn publish_event(
        &self,
        request_id: String,
        in_flight: bool,
        created_at_ms: i64,
        row_id: String,
        raw_row: Value,
        api_key_owner: Option<String>,
        projected_row: &Value,
        now_ms: i64,
        source_kind: PublishSource,
    ) -> Option<PublishedLogEvent> {
        let projected_json = projected_row.to_string();
        let dedup_key = if !request_id.is_empty() {
            format!("req:{request_id}")
        } else {
            format!("row:{row_id}")
        };
        let version = match self
            .dedup
            .lock()
            .accept(&dedup_key, in_flight, &projected_json)
        {
            Some(v) => v,
            None => {
                self.metrics.deduped_events.fetch_add(1, Ordering::Relaxed);
                return None;
            }
        };
        let approx_bytes =
            projected_json.len().saturating_mul(2) + request_id.len() + row_id.len() + 256;
        if approx_bytes > self.cfg.ring_max_bytes {
            self.metrics.missed_events.fetch_add(1, Ordering::Relaxed);
            self.reset_epoch("ring_oversized_frame");
            return None;
        }
        let published_key_name = projected_row
            .get("keyName")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let event = Arc::new(UsageLogStreamEvent {
            request_id,
            version,
            in_flight,
            created_at_ms,
            row_id,
            raw_row: Arc::new(raw_row),
            api_key_owner,
            published_key_name,
            projected_json: Arc::new(projected_json),
            approx_bytes,
        });

        let (published, tombstone_overflowed) = {
            let mut g = self.ring.lock();
            if g.evicted_active_overflowed {
                (None, true)
            } else {
                g.reset_coalesce_active = false;
                g.latest_seq = g.latest_seq.saturating_add(1);
                let seq = g.latest_seq;
                let cursor = format!("{}:{seq}", g.epoch);
                let ev = PublishedLogEvent {
                    cursor,
                    epoch: g.epoch.clone(),
                    seq,
                    published_at_ms: now_ms,
                    event,
                };
                g.record_inflight_transition(&ev, &self.cfg);
                if g.evicted_active_overflowed {
                    (None, true)
                } else {
                    g.total_bytes = g.total_bytes.saturating_add(ev.event.approx_bytes);
                    g.buffer.push_back(ev.clone());
                    g.prune(now_ms, &self.cfg);
                    self.metrics
                        .ring_len
                        .store(g.buffer.len(), Ordering::Relaxed);
                    self.metrics
                        .ring_bytes
                        .store(g.total_bytes, Ordering::Relaxed);
                    // Send while holding `ring` lock so no `subscribe()` can observe a boundary gap or dup.
                    let _ = self.tx.send(BroadcastItem::Event(ev.clone()));
                    (Some(ev), false)
                }
            }
        };
        if tombstone_overflowed {
            self.reset_epoch_coalesced("inflight_tombstone_overflow");
            return None;
        }
        let published = published?;

        self.metrics
            .published_events
            .fetch_add(1, Ordering::Relaxed);
        match source_kind {
            PublishSource::Inflight => {
                self.metrics
                    .published_inflight
                    .fetch_add(1, Ordering::Relaxed);
            }
            PublishSource::Committed => {
                self.metrics
                    .published_committed
                    .fetch_add(1, Ordering::Relaxed);
            }
            PublishSource::LiveRecentOnly => {
                self.metrics
                    .published_live_recent
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
        Some(published)
    }

    #[cfg(test)]
    /// Non-blocking enqueue of committed request IDs (from local PG commit callback or remote
    /// Redis Pub/Sub hint / journal backfill). NEVER blocks PG flush.
    pub fn notify_committed_ids(
        &self,
        ids: Vec<String>,
        from_remote: bool,
        live_recent_fallbacks: HashMap<String, Value>,
    ) {
        self.notify_committed_locators(ids, Vec::new(), from_remote, live_recent_fallbacks);
    }

    /// Non-blocking enqueue of committed `request_id` and primary-key `row_id` locators (for rows
    /// written with `request_id IS NULL`). NEVER blocks PG flush.
    pub fn notify_committed_locators(
        &self,
        request_ids: Vec<String>,
        row_ids: Vec<String>,
        from_remote: bool,
        live_recent_fallbacks: HashMap<String, Value>,
    ) {
        let n = request_ids.len() + row_ids.len();
        if n == 0 {
            return;
        }
        self.metrics
            .backlog_pending_ids
            .fetch_add(n, Ordering::Relaxed);
        if self
            .ingest_tx
            .try_send(IngestMsg::CommittedLocators {
                request_ids,
                row_ids,
                from_remote,
                live_recent_fallbacks,
            })
            .is_err()
        {
            self.metrics
                .backlog_pending_ids
                .fetch_sub(n, Ordering::Relaxed);
            self.metrics
                .missed_events
                .fetch_add(n as u64, Ordering::Relaxed);
            self.reset_epoch_coalesced("ingest_queue_overflow");
        }
    }

    /// Non-blocking enqueue of an in-flight request update (from local `mark_inflight`).
    pub fn notify_inflight(&self, request_id: String, raw_entry: Value, now_ms: i64) {
        if request_id.is_empty() {
            return;
        }
        if self
            .ingest_tx
            .try_send(IngestMsg::Inflight {
                request_id,
                raw_entry,
                now_ms,
            })
            .is_err()
        {
            self.metrics.missed_events.fetch_add(1, Ordering::Relaxed);
            self.reset_epoch_coalesced("ingest_inflight_queue_overflow");
        }
    }

    /// Non-blocking enqueue of a non-persisted terminal `record_live_recent` summary.
    pub fn notify_live_recent(&self, request_id: String, raw_entry: Value, now_ms: i64) {
        if request_id.is_empty() {
            return;
        }
        if self
            .ingest_tx
            .try_send(IngestMsg::LiveRecent {
                request_id,
                raw_entry,
                now_ms,
            })
            .is_err()
        {
            self.metrics.missed_events.fetch_add(1, Ordering::Relaxed);
            self.reset_epoch_coalesced("ingest_live_recent_queue_overflow");
        }
    }

    /// Flush any pending batched IDs in the background worker (primarily for deterministic tests).
    pub async fn flush_pending(&self) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if self.ingest_tx.send(IngestMsg::FlushNow(tx)).await.is_ok() {
            let _ = rx.await;
        }
    }

    /// Returns `true` when at least one SSE subscriber is currently connected OR one disconnected
    /// within `ring_max_age_ms` (so its `?after=` cursor can still resume without a gap).
    pub fn has_recent_subscribers(&self, now_ms: i64) -> bool {
        if self.subscriber_count() > 0 {
            return true;
        }
        let last = self.last_subscriber_seen_ms.load(Ordering::Acquire);
        last > 0 && now_ms.saturating_sub(last) <= self.cfg.ring_max_age_ms
    }

    /// Synchronized check-or-mark-idle paired with [`Self::subscribe`]:
    /// - Executes a `SeqCst` fence before reading subscriber state so prior producer writes
    ///   (e.g. `GatewayLogSink.inflight.insert`) are globally visible first.
    /// - Returns `true` when a subscriber is active or within `ring_max_age_ms`.
    /// - On the transition to idle, acquires `ring.lock()` and re-checks `has_recent_subscribers`
    ///   so a concurrent `subscribe()` can never have its cleared `idle_gap` clobbered back to
    ///   `true`. Subsequent idle checks stay lock-free via `idle_gap_hint`.
    pub fn has_recent_subscribers_or_mark_idle(&self) -> bool {
        self.has_recent_subscribers_or_mark_idle_at((self.clock)())
    }

    pub fn has_recent_subscribers_or_mark_idle_at(&self, now_ms: i64) -> bool {
        std::sync::atomic::fence(Ordering::SeqCst);
        if self.has_recent_subscribers(now_ms) {
            return true;
        }
        if self.idle_gap_hint.load(Ordering::Acquire) {
            return false;
        }
        let mut g = self.ring.lock();
        if self.has_recent_subscribers(now_ms) {
            return true;
        }
        g.idle_gap = true;
        self.idle_gap_hint.store(true, Ordering::Release);
        false
    }

    /// Record that events were skipped while no recent subscribers existed so the next
    /// `subscribe()` rotates the epoch before serving any resumed cursor.
    /// Serializes with `subscribe()` under `ring.lock()` and stays lock-free once marked.
    pub fn mark_idle_gap(&self) {
        let _ = self.has_recent_subscribers_or_mark_idle();
    }

    async fn run_worker(
        weak_hub: Weak<Self>,
        store: Store,
        live: Arc<LiveLogs>,
        mut rx: mpsc::Receiver<IngestMsg>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) {
        let mut pending_ids: IndexMap<LogRowLocator, (bool, Option<Value>, usize)> =
            IndexMap::new();
        let mut pending_ids_bytes: usize = 0;
        let mut pending_inflight: IndexMap<String, (Value, i64, usize)> = IndexMap::new();
        let mut pending_inflight_bytes: usize = 0;
        let mut pending_recent: IndexMap<String, (Value, i64, usize)> = IndexMap::new();
        let mut pending_recent_bytes: usize = 0;
        let mut rechecks: HashMap<LogRowLocator, PendingRecheck> = HashMap::new();
        let mut rechecks_bytes: usize = 0;
        let mut batch_deadline: Option<tokio::time::Instant> = None;

        let has_pending = |ids: &IndexMap<LogRowLocator, (bool, Option<Value>, usize)>,
                           inf: &IndexMap<String, (Value, i64, usize)>,
                           rec: &IndexMap<String, (Value, i64, usize)>| {
            !ids.is_empty() || !inf.is_empty() || !rec.is_empty()
        };

        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            let next_recheck_deadline = rechecks
                .values()
                .map(|r| tokio::time::Instant::from_std(r.due_at))
                .min();
            let sleep_until = match (batch_deadline, next_recheck_deadline) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };

            let maybe_msg = match sleep_until {
                Some(deadline) => {
                    tokio::select! {
                        biased;
                        res = shutdown_rx.changed() => {
                            if res.is_err() || *shutdown_rx.borrow() {
                                break;
                            }
                            continue;
                        }
                        msg = rx.recv() => Some(msg),
                        _ = tokio::time::sleep_until(deadline) => None,
                    }
                }
                None => {
                    tokio::select! {
                        biased;
                        res = shutdown_rx.changed() => {
                            if res.is_err() || *shutdown_rx.borrow() {
                                break;
                            }
                            continue;
                        }
                        msg = rx.recv() => Some(msg),
                    }
                }
            };

            let Some(hub) = weak_hub.upgrade() else {
                break;
            };
            let this = hub.as_ref();

            match maybe_msg {
                Some(None) => break, // channel closed
                Some(Some(msg)) => match msg {
                    IngestMsg::CommittedLocators {
                        request_ids,
                        row_ids,
                        from_remote,
                        mut live_recent_fallbacks,
                    } => {
                        let n = request_ids.len() + row_ids.len();
                        this.metrics
                            .backlog_pending_ids
                            .fetch_sub(n, Ordering::Relaxed);
                        if !has_pending(&pending_ids, &pending_inflight, &pending_recent) && n > 0 {
                            batch_deadline =
                                Some(tokio::time::Instant::now() + this.cfg.batch_window);
                        }
                        let mut overflowed = false;
                        let locators = request_ids
                            .into_iter()
                            .filter_map(|id| {
                                let t = js_trim(&id).to_owned();
                                (!t.is_empty()).then_some(LogRowLocator::RequestId(t))
                            })
                            .chain(row_ids.into_iter().filter_map(|id| {
                                let t = js_trim(&id).to_owned();
                                (!t.is_empty()).then_some(LogRowLocator::RowId(t))
                            }));
                        for loc in locators {
                            // Only accept fallbacks explicitly marked `_live_recent_only: true`.
                            let fallback = live_recent_fallbacks
                                .remove(loc.as_str())
                                .filter(is_explicit_live_recent_only);
                            let entry_bytes = loc.key_len()
                                + fallback.as_ref().map_or(0, approx_value_bytes)
                                + 64;
                            if let Some((rem, fb, prev_bytes)) = pending_ids.get_mut(&loc) {
                                *rem = *rem || from_remote;
                                if fb.is_none() && fallback.is_some() {
                                    let added = fallback.as_ref().map_or(0, approx_value_bytes);
                                    *fb = fallback;
                                    *prev_bytes = prev_bytes.saturating_add(added);
                                    pending_ids_bytes = pending_ids_bytes.saturating_add(added);
                                }
                            } else {
                                if pending_ids.len() >= this.cfg.pending_max_entries
                                    || pending_ids_bytes.saturating_add(entry_bytes)
                                        > this.cfg.pending_max_bytes
                                {
                                    overflowed = true;
                                    break;
                                }
                                pending_ids_bytes = pending_ids_bytes.saturating_add(entry_bytes);
                                pending_ids.insert(loc, (from_remote, fallback, entry_bytes));
                            }
                        }
                        if overflowed {
                            let dropped = pending_ids.len().max(1);
                            pending_ids.clear();
                            pending_ids_bytes = 0;
                            this.metrics
                                .missed_events
                                .fetch_add(dropped as u64, Ordering::Relaxed);
                            this.reset_epoch_coalesced("pending_ids_queue_overflow");
                            batch_deadline =
                                has_pending(&pending_ids, &pending_inflight, &pending_recent)
                                    .then(|| tokio::time::Instant::now() + this.cfg.batch_window);
                            continue;
                        }
                        if pending_ids.len() >= this.cfg.batch_max_ids {
                            if !pending_inflight.is_empty() {
                                this.drain_live_phase(
                                    &store,
                                    &mut pending_inflight,
                                    &mut pending_inflight_bytes,
                                    true,
                                )
                                .await;
                            }
                            if !pending_recent.is_empty() {
                                this.drain_live_phase(
                                    &store,
                                    &mut pending_recent,
                                    &mut pending_recent_bytes,
                                    false,
                                )
                                .await;
                            }
                            this.drain_committed_batch(
                                &store,
                                &live,
                                &mut pending_ids,
                                &mut pending_ids_bytes,
                                &mut rechecks,
                                &mut rechecks_bytes,
                            )
                            .await;
                            batch_deadline =
                                has_pending(&pending_ids, &pending_inflight, &pending_recent)
                                    .then(|| tokio::time::Instant::now() + this.cfg.batch_window);
                        }
                    }
                    IngestMsg::Inflight {
                        request_id,
                        raw_entry,
                        now_ms,
                    } => {
                        if pending_recent.contains_key(&request_id) {
                            continue;
                        }
                        if !has_pending(&pending_ids, &pending_inflight, &pending_recent) {
                            batch_deadline =
                                Some(tokio::time::Instant::now() + this.cfg.batch_window);
                        }
                        let entry_bytes = request_id.len() + approx_value_bytes(&raw_entry) + 64;
                        if let Some((_, _, old_bytes)) = pending_inflight.get(&request_id) {
                            pending_inflight_bytes =
                                pending_inflight_bytes.saturating_sub(*old_bytes);
                        }
                        if (!pending_inflight.contains_key(&request_id)
                            && pending_inflight.len() >= this.cfg.pending_max_entries)
                            || pending_inflight_bytes.saturating_add(entry_bytes)
                                > this.cfg.pending_max_bytes
                        {
                            let dropped = pending_inflight.len().max(1);
                            pending_inflight.clear();
                            pending_inflight_bytes = 0;
                            this.metrics
                                .missed_events
                                .fetch_add(dropped as u64, Ordering::Relaxed);
                            this.reset_epoch_coalesced("pending_inflight_queue_overflow");
                        } else {
                            pending_inflight_bytes =
                                pending_inflight_bytes.saturating_add(entry_bytes);
                            pending_inflight.insert(request_id, (raw_entry, now_ms, entry_bytes));
                        }
                        if pending_inflight.len() >= this.cfg.batch_max_ids {
                            this.drain_live_phase(
                                &store,
                                &mut pending_inflight,
                                &mut pending_inflight_bytes,
                                true,
                            )
                            .await;
                            batch_deadline =
                                has_pending(&pending_ids, &pending_inflight, &pending_recent)
                                    .then(|| tokio::time::Instant::now() + this.cfg.batch_window);
                        }
                    }
                    IngestMsg::LiveRecent {
                        request_id,
                        raw_entry,
                        now_ms,
                    } => {
                        if !has_pending(&pending_ids, &pending_inflight, &pending_recent) {
                            batch_deadline =
                                Some(tokio::time::Instant::now() + this.cfg.batch_window);
                        }
                        let entry_bytes = request_id.len() + approx_value_bytes(&raw_entry) + 64;
                        if let Some((_, _, old_bytes)) = pending_recent.get(&request_id) {
                            pending_recent_bytes = pending_recent_bytes.saturating_sub(*old_bytes);
                        }
                        if (!pending_recent.contains_key(&request_id)
                            && pending_recent.len() >= this.cfg.pending_max_entries)
                            || pending_recent_bytes.saturating_add(entry_bytes)
                                > this.cfg.pending_max_bytes
                        {
                            let dropped = pending_recent.len().max(1);
                            pending_recent.clear();
                            pending_recent_bytes = 0;
                            this.metrics
                                .missed_events
                                .fetch_add(dropped as u64, Ordering::Relaxed);
                            this.reset_epoch_coalesced("pending_recent_queue_overflow");
                        } else {
                            pending_recent_bytes = pending_recent_bytes.saturating_add(entry_bytes);
                            pending_recent.insert(request_id, (raw_entry, now_ms, entry_bytes));
                        }
                        if pending_recent.len() >= this.cfg.batch_max_ids {
                            if !pending_inflight.is_empty() {
                                this.drain_live_phase(
                                    &store,
                                    &mut pending_inflight,
                                    &mut pending_inflight_bytes,
                                    true,
                                )
                                .await;
                            }
                            this.drain_live_phase(
                                &store,
                                &mut pending_recent,
                                &mut pending_recent_bytes,
                                false,
                            )
                            .await;
                            batch_deadline =
                                has_pending(&pending_ids, &pending_inflight, &pending_recent)
                                    .then(|| tokio::time::Instant::now() + this.cfg.batch_window);
                        }
                    }
                    IngestMsg::FlushNow(done) => {
                        while !pending_inflight.is_empty() {
                            this.drain_live_phase(
                                &store,
                                &mut pending_inflight,
                                &mut pending_inflight_bytes,
                                true,
                            )
                            .await;
                        }
                        while !pending_recent.is_empty() {
                            this.drain_live_phase(
                                &store,
                                &mut pending_recent,
                                &mut pending_recent_bytes,
                                false,
                            )
                            .await;
                        }
                        while !pending_ids.is_empty() {
                            this.drain_committed_batch(
                                &store,
                                &live,
                                &mut pending_ids,
                                &mut pending_ids_bytes,
                                &mut rechecks,
                                &mut rechecks_bytes,
                            )
                            .await;
                        }
                        batch_deadline = None;
                        let _ = done.send(());
                    }
                },
                None => {
                    // Deadline fired: flush in two-phase order (inflight -> recent -> committed),
                    // then process any due PG rechecks.
                    let now_inst = Instant::now();
                    if batch_deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
                        if !pending_inflight.is_empty() {
                            this.drain_live_phase(
                                &store,
                                &mut pending_inflight,
                                &mut pending_inflight_bytes,
                                true,
                            )
                            .await;
                        }
                        if !pending_recent.is_empty() {
                            this.drain_live_phase(
                                &store,
                                &mut pending_recent,
                                &mut pending_recent_bytes,
                                false,
                            )
                            .await;
                        }
                        if !pending_ids.is_empty() {
                            this.drain_committed_batch(
                                &store,
                                &live,
                                &mut pending_ids,
                                &mut pending_ids_bytes,
                                &mut rechecks,
                                &mut rechecks_bytes,
                            )
                            .await;
                        }
                        batch_deadline =
                            has_pending(&pending_ids, &pending_inflight, &pending_recent)
                                .then(|| tokio::time::Instant::now() + this.cfg.batch_window);
                    }
                    let due_ids: Vec<LogRowLocator> = rechecks
                        .iter()
                        .filter(|(_, r)| r.due_at <= now_inst)
                        .map(|(k, _)| k.clone())
                        .take(this.cfg.batch_max_ids)
                        .collect();
                    if !due_ids.is_empty() {
                        this.process_rechecks(
                            &store,
                            &live,
                            &due_ids,
                            &mut rechecks,
                            &mut rechecks_bytes,
                        )
                        .await;
                    }
                }
            }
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
                            // Never emit a fake terminal frame for normal PG-bound rows!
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
    /// Hydrate `request_ids` from PG using the EXACT same projection pipeline as
    /// `GET /api/panel/usage-logs` (`P/handlers/logs.rs::list_batch`) and publish each row.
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

/// Event provenance for metrics accounting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishSource {
    Inflight,
    Committed,
    LiveRecentOnly,
}
