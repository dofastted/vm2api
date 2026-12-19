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
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, watch};
use vm2_core::errors::class as ec;
use vm2_store::Store;
use vm2_store::jscompat_local::{
    js_trim, parse_date_ms, to_js_string, to_number, truthy, utf16_prefix,
};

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
const DEFAULT_RECHECK_MAX_ENTRIES: usize = 2_048;
const UPSTREAM_RISK_STATUSES: [f64; 4] = [400.0, 401.0, 403.0, 422.0];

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
}

/// Broadcast channel payload delivered to live subscribers.
#[derive(Clone, Debug)]
pub enum BroadcastItem {
    Event(PublishedLogEvent),
    SnapshotRequired,
}

/// Exact HTTP 409 body for pre-header `snapshot_required` rejections.
pub fn snapshot_required_409_body(err: &SnapshotRequired) -> Value {
    json!({
        "ok": false,
        "code": "snapshot_required",
        "error": {
            "code": "snapshot_required",
            "message": err.message,
            "current_epoch": err.current_epoch,
            "oldest_seq": err.oldest_seq,
            "latest_seq": err.latest_seq,
        }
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

/// Compiled in-memory representation of `usage_log_filters` (`P/usage.rs:258` +
/// `S/usage_logs_view.rs:371`), ignoring pagination parameters (`limit`, `cursor_created_at`,
/// `cursor_id`).
#[derive(Clone, Debug)]
pub struct CompiledStreamFilter {
    pub owner_user_id: Option<String>,
    user_id: Option<String>,
    key_id: Option<String>,
    vm_id: Option<String>,
    account_id: Option<String>,
    session_ids: Option<Vec<String>>,
    endpoint: Option<String>,
    protocol: Option<String>,
    via: Option<String>,
    final_state: Option<String>,
    request_id: Option<String>,
    model: Option<String>,
    status_code: Option<f64>,
    exclude_status_200: bool,
    upstream_risk_errors: bool,
    upstream_400: bool,
    model_mismatch: bool,
    min_attempt_count: Option<f64>,
    debug_only: bool,
    errors_only: bool,
    failed_only: bool,
    start_time_ms: Option<i64>,
    end_time_ms: Option<i64>,
    q_needle: Option<String>,
    error_class: Option<String>,
    blocked_classes: Vec<String>,
}

fn fstr(fl: &Map<String, Value>, k: &str) -> Option<String> {
    fl.get(k)
        .filter(|v| truthy(v))
        .map(to_js_string)
        .filter(|s| !s.is_empty())
}

fn clamp_filter_int(fl: &Map<String, Value>, k: &str, max: i64) -> Option<i64> {
    let v = fl
        .get(k)
        .filter(|v| !v.is_null() && v.as_str() != Some(""))?;
    let n = to_number(v).trunc();
    n.is_finite().then(|| (n as i64).clamp(0, max))
}

fn muted_classes_for(fl: &Map<String, Value>, defaults: &[String]) -> Vec<String> {
    if fl.get("error_class").is_some_and(truthy) || fl.get("include_muted").is_some_and(truthy) {
        return Vec::new();
    }
    let raw = fstr(fl, "exclude_error_class").unwrap_or_default();
    let mut explicit = Vec::new();
    for p in raw.split(',').map(|s| js_trim(s).to_owned()) {
        if !p.is_empty() && !explicit.contains(&p) {
            explicit.push(p);
        }
    }
    if explicit.is_empty() {
        defaults.to_vec()
    } else {
        explicit
    }
}

impl CompiledStreamFilter {
    /// Compile `filters` (from `usage_log_filters`) with `default_muted`.
    /// Explicitly ignores `limit`, `cursor_created_at`, and `cursor_id`.
    pub fn compile(fl: &Map<String, Value>, default_muted: &[String]) -> Self {
        let owner_user_id = fstr(fl, "owner_user_id")
            .map(|s| js_trim(&s).to_owned())
            .filter(|s| !s.is_empty());
        let key_id = fl
            .get("key_id")
            .filter(|v| !v.is_null())
            .or_else(|| fl.get("api_key_id"))
            .filter(|v| truthy(v))
            .map(to_js_string)
            .filter(|s| !s.is_empty());
        let session_ids = fl
            .get("session_id")
            .filter(|v| !v.is_null())
            .or_else(|| fl.get("session_key"))
            .filter(|v| truthy(v))
            .map(|v| {
                let raw = to_js_string(v);
                let mut ids = vec![raw.clone()];
                ids.extend(raw.split(',').map(|x| js_trim(x).to_owned()));
                ids.retain(|x| !x.is_empty());
                ids.sort();
                ids.dedup();
                ids
            })
            .filter(|v| !v.is_empty());
        let status_code = clamp_filter_int(fl, "status_code", 999).map(|n| n as f64);
        let exclude_status_200 =
            status_code.is_none() && fl.get("exclude_status_200").is_some_and(truthy);
        let iso_ms = |k: &str| {
            fl.get(k)
                .filter(|v| truthy(v))
                .and_then(|v| parse_date_ms(&to_js_string(v)))
        };
        let q_needle = fstr(fl, "q").map(|q| utf16_prefix(&q, 100).to_lowercase());
        let error_class = fstr(fl, "error_class");
        let blocked_classes = muted_classes_for(fl, default_muted);

        Self {
            owner_user_id,
            user_id: fstr(fl, "user_id"),
            key_id,
            vm_id: fstr(fl, "vm_id"),
            account_id: fstr(fl, "account_id"),
            session_ids,
            endpoint: fstr(fl, "endpoint"),
            protocol: fstr(fl, "protocol"),
            via: fstr(fl, "via"),
            final_state: fstr(fl, "final_state"),
            request_id: fstr(fl, "request_id"),
            model: fstr(fl, "model"),
            status_code,
            exclude_status_200,
            upstream_risk_errors: fl.get("upstream_risk_errors").is_some_and(truthy),
            upstream_400: fl.get("upstream_400").is_some_and(truthy),
            model_mismatch: fl.get("model_mismatch").is_some_and(truthy),
            min_attempt_count: clamp_filter_int(fl, "min_attempt_count", 1000).map(|n| n as f64),
            debug_only: fl.get("debug_only").is_some_and(truthy),
            errors_only: fl.get("errors_only").is_some_and(truthy),
            failed_only: fl.get("failed_only").is_some_and(truthy),
            start_time_ms: iso_ms("start_time"),
            end_time_ms: iso_ms("end_time"),
            q_needle,
            error_class,
            blocked_classes,
        }
    }

    /// Evaluate whether `ev` is visible and matches all filters.
    ///
    /// When `override_api_key_owners` is `Some`, authoritative key ownership is resolved from that
    /// map (used during replay so key transfers/deletions take effect immediately).
    pub fn matches(
        &self,
        ev: &UsageLogStreamEvent,
        override_api_key_owners: Option<&HashMap<String, String>>,
    ) -> bool {
        let row = ev.raw_row.as_ref();
        let in_flight = ev.in_flight;

        // 1. Tenant ownership isolation (`user_id = owner OR vm_owner_user_id = owner OR api_key owned by owner`).
        if let Some(ref owner) = self.owner_user_id {
            let field_matches = |k: &str| {
                row.get(k)
                    .filter(|v| !v.is_null())
                    .is_some_and(|v| to_js_string(v) == *owner)
            };
            let direct = field_matches("user_id")
                || field_matches("vm_owner_user_id")
                || (in_flight && field_matches("owner_user_id"));
            if !direct {
                let key_owned = match row.get("api_key_id").filter(|v| truthy(v)) {
                    Some(kid) => {
                        let kid_s = to_js_string(kid);
                        match override_api_key_owners {
                            Some(map) => map.get(&kid_s).is_some_and(|u| u == owner),
                            None => ev.api_key_owner.as_deref() == Some(owner.as_str()),
                        }
                    }
                    None => false,
                };
                if !key_owned {
                    return false;
                }
            }
        }

        let s_of = |k: &str| -> String {
            row.get(k)
                .filter(|v| truthy(v))
                .map(to_js_string)
                .unwrap_or_default()
        };
        let eq = |want: &Option<String>, col: &str| want.as_ref().is_none_or(|w| s_of(col) == *w);

        if !eq(&self.user_id, "user_id")
            || !eq(&self.key_id, "api_key_id")
            || !eq(&self.vm_id, "vm_id")
            || !eq(&self.endpoint, "path")
            || !eq(&self.protocol, "protocol")
            || !eq(&self.via, "via")
            || !eq(&self.request_id, "request_id")
        {
            return false;
        }
        if let Some(ref a) = self.account_id {
            if s_of("account_id") != *a && s_of("final_account_id") != *a {
                return false;
            }
        }
        if let Some(ref ids) = self.session_ids {
            let cands = [
                row.get("outbound_session_id"),
                row.get("session_id"),
                row.get("session_key"),
            ];
            let hit = cands.iter().any(|c| {
                c.filter(|v| truthy(v))
                    .map(to_js_string)
                    .is_some_and(|s| ids.iter().any(|want| want == &s))
            });
            if !hit {
                return false;
            }
        }
        if let Some(ref m) = self.model {
            if s_of("model") != *m && s_of("requested_model") != *m {
                return false;
            }
        }
        if let Some(ref fs) = self.final_state {
            if in_flight || s_of("final_state") != *fs {
                return false;
            }
        }

        let status_n = row.get("status").filter(|v| !v.is_null()).map(to_number);
        if let Some(code) = self.status_code {
            if in_flight || status_n != Some(code) {
                return false;
            }
        } else if self.exclude_status_200 {
            if in_flight {
                return false;
            }
            if status_n.is_some_and(|s| (200.0..300.0).contains(&s)) {
                return false;
            }
        }

        let up = row
            .get("upstream_status")
            .filter(|v| !v.is_null())
            .map(to_number)
            .unwrap_or(f64::NAN);
        if self.upstream_risk_errors {
            if in_flight || !UPSTREAM_RISK_STATUSES.contains(&up) {
                return false;
            }
        } else if self.upstream_400 && (in_flight || up != 400.0) {
            return false;
        }

        if self.model_mismatch && (in_flight || logview::effective_model_mismatch(row) != json!(1))
        {
            return false;
        }
        if let Some(min) = self.min_attempt_count {
            let a = row
                .get("attempt_count")
                .map(to_number)
                .filter(|n| n.is_finite())
                .unwrap_or(0.0);
            if a < min {
                return false;
            }
        }
        if self.debug_only && row.get("log_mode").and_then(Value::as_str) != Some("debug") {
            return false;
        }
        if self.errors_only && (in_flight || !ec::is_error_row(Some(row))) {
            return false;
        }
        if self.failed_only {
            if in_flight {
                return false;
            }
            let non2xx = status_n.is_none_or(|s| !(200.0..300.0).contains(&s));
            let fs = s_of("final_state");
            let bad_final = !fs.is_empty() && !ec::is_ok_final_state(&fs);
            if !non2xx && !bad_final && !ec::is_error_row(Some(row)) {
                return false;
            }
        }

        if self.start_time_ms.is_some() || self.end_time_ms.is_some() {
            let Some(ms) = row
                .get("created_at")
                .and_then(|v| parse_date_ms(&to_js_string(v)))
            else {
                return false;
            };
            if self.start_time_ms.is_some_and(|s| ms < s)
                || self.end_time_ms.is_some_and(|e| ms >= e)
            {
                return false;
            }
        }

        if let Some(ref needle) = self.q_needle {
            let hay = [
                "path",
                "error_code",
                "error_message",
                "request_id",
                "upstream_type",
            ];
            let hit = hay.iter().any(|k| {
                row.get(*k)
                    .filter(|v| !v.is_null() && v.as_str() != Some(""))
                    .is_some_and(|v| to_js_string(v).to_lowercase().contains(needle))
            });
            if !hit {
                return false;
            }
        }

        let class = row
            .get("error_class")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if let Some(ref ecf) = self.error_class {
            if in_flight || class != Some(ecf.as_str()) {
                return false;
            }
        } else if !in_flight && class.is_some_and(|c| self.blocked_classes.iter().any(|b| b == c)) {
            return false;
        }

        true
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

struct RingState {
    epoch: String,
    latest_seq: u64,
    total_bytes: usize,
    buffer: VecDeque<PublishedLogEvent>,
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
            idle_gap: false,
        }
    }

    fn prune(&mut self, now_ms: i64, cfg: &UsageLogStreamConfig) {
        while self.buffer.len() > cfg.ring_capacity {
            if let Some(ev) = self.buffer.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(ev.event.approx_bytes);
            }
        }
        while self.total_bytes > cfg.ring_max_bytes && self.buffer.len() > 1 {
            if let Some(ev) = self.buffer.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(ev.event.approx_bytes);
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
    }
}

// ------------------------------------------------------------------------------ ingest worker

enum IngestMsg {
    CommittedIds {
        ids: Vec<String>,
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

struct PendingRecheck {
    attempts: u8,
    due_at: Instant,
    live_recent: Option<Value>,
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
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    ingest_tx: mpsc::Sender<IngestMsg>,
    worker_started: AtomicBool,
    worker_rx: Mutex<Option<mpsc::Receiver<IngestMsg>>>,
}

impl UsageLogStreamHub {
    pub fn new(store: Store, live: Arc<LiveLogs>, cfg: UsageLogStreamConfig) -> Arc<Self> {
        let clock_store = store.clone();
        let clock: Arc<dyn Fn() -> i64 + Send + Sync> = Arc::new(move || clock_store.now_ms());
        let (tx, _) = broadcast::channel(cfg.broadcast_capacity.max(16));
        let (auth_rev_tx, _) = watch::channel(0u64);
        let (ingest_tx, ingest_rx) = mpsc::channel(cfg.ingest_queue_capacity.max(32));
        let hub = Arc::new(Self {
            ring: Mutex::new(RingState::new(generate_epoch(), cfg.ring_capacity.max(1))),
            dedup: Mutex::new(DedupState::default()),
            tx,
            auth_rev_tx,
            metrics: Arc::new(UsageLogStreamMetrics::default()),
            last_subscriber_seen_ms: Arc::new(AtomicI64::new(0)),
            clock,
            ingest_tx,
            worker_started: AtomicBool::new(false),
            worker_rx: Mutex::new(Some(ingest_rx)),
            cfg,
        });
        hub.ensure_worker_started(store, live);
        hub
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
        let hub = Arc::clone(self);
        tokio::spawn(async move {
            hub.run_worker(store, live, rx).await;
        });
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

    /// Wake active session streams to re-verify session/role validity immediately (e.g. after
    /// `POST /api/panel/logout` or `/api/panel/users*` mutations).
    pub fn bump_auth_revision(&self) {
        self.auth_rev_tx.send_modify(|v| *v = v.wrapping_add(1));
    }

    /// Rotate the hub epoch, clear the ring, and push `snapshot_required` to every currently
    /// connected subscriber so clients re-fetch the first page snapshot.
    pub fn reset_epoch(&self, reason: &str) -> String {
        let next_epoch = generate_epoch();
        {
            let mut g = self.ring.lock();
            g.epoch = next_epoch.clone();
            g.latest_seq = 0;
            g.total_bytes = 0;
            g.buffer.clear();
            g.idle_gap = false;
            self.metrics.ring_len.store(0, Ordering::Relaxed);
            self.metrics.ring_bytes.store(0, Ordering::Relaxed);
            self.metrics.epoch_resets.fetch_add(1, Ordering::Relaxed);
            let _ = self.tx.send(BroadcastItem::SnapshotRequired);
        }
        self.dedup.lock().clear();
        tracing::info!(reason, new_epoch = %next_epoch, "usage-logs SSE hub epoch reset");
        next_epoch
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
            g.epoch = generate_epoch();
            g.latest_seq = 0;
            g.total_bytes = 0;
            g.buffer.clear();
            g.idle_gap = false;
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

        let replay = match after.map(js_trim).filter(|s| !s.is_empty()) {
            None => Vec::new(),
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
                g.buffer.iter().filter(|e| e.seq > seq).cloned().collect()
            }
        };

        let rx = self.tx.subscribe();
        self.metrics
            .active_subscribers
            .fetch_add(1, Ordering::AcqRel);
        self.last_subscriber_seen_ms
            .store(now_ms, Ordering::Release);
        let guard = SubscriberGuard {
            metrics: Arc::clone(&self.metrics),
            last_seen: Arc::clone(&self.last_subscriber_seen_ms),
            clock: Arc::clone(&self.clock),
        };
        Ok(UsageLogSubscription {
            replay,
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
        let version = match self
            .dedup
            .lock()
            .accept(&request_id, in_flight, &projected_json)
        {
            Some(v) => v,
            None => {
                self.metrics.deduped_events.fetch_add(1, Ordering::Relaxed);
                return None;
            }
        };
        let approx_bytes =
            projected_json.len().saturating_mul(2) + request_id.len() + row_id.len() + 256;
        let event = Arc::new(UsageLogStreamEvent {
            request_id,
            version,
            in_flight,
            created_at_ms,
            row_id,
            raw_row: Arc::new(raw_row),
            api_key_owner,
            projected_json: Arc::new(projected_json),
            approx_bytes,
        });

        let published = {
            let mut g = self.ring.lock();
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
            ev
        };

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

    /// Non-blocking enqueue of committed request IDs (from local PG commit callback or remote
    /// Redis Pub/Sub hint / ZSET backfill). NEVER blocks PG flush.
    pub fn notify_committed_ids(
        &self,
        ids: Vec<String>,
        from_remote: bool,
        live_recent_fallbacks: HashMap<String, Value>,
    ) {
        if ids.is_empty() {
            return;
        }
        let n = ids.len();
        self.metrics
            .backlog_pending_ids
            .fetch_add(n, Ordering::Relaxed);
        if self
            .ingest_tx
            .try_send(IngestMsg::CommittedIds {
                ids,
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
            self.reset_epoch("ingest_queue_overflow");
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
        }
    }

    /// Flush any pending batched IDs in the background worker (primarily for deterministic tests).
    pub async fn flush_pending(&self) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if self.ingest_tx.send(IngestMsg::FlushNow(tx)).await.is_ok() {
            let _ = rx.await;
        }
    }

    fn has_recent_subscribers(&self, now_ms: i64) -> bool {
        if self.subscriber_count() > 0 {
            return true;
        }
        let last = self.last_subscriber_seen_ms.load(Ordering::Acquire);
        last > 0 && now_ms.saturating_sub(last) <= self.cfg.ring_max_age_ms
    }

    async fn run_worker(
        self: Arc<Self>,
        store: Store,
        live: Arc<LiveLogs>,
        mut rx: mpsc::Receiver<IngestMsg>,
    ) {
        let mut pending_ids: IndexMap<String, (bool, Option<Value>)> = IndexMap::new();
        let mut pending_live: IndexMap<String, (bool, Value, i64)> = IndexMap::new();
        let mut rechecks: HashMap<String, PendingRecheck> = HashMap::new();
        let mut batch_deadline: Option<tokio::time::Instant> = None;

        loop {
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
                        msg = rx.recv() => Some(msg),
                        _ = tokio::time::sleep_until(deadline) => None,
                    }
                }
                None => Some(rx.recv().await),
            };

            match maybe_msg {
                Some(None) => break, // channel closed
                Some(Some(msg)) => match msg {
                    IngestMsg::CommittedIds {
                        ids,
                        from_remote,
                        mut live_recent_fallbacks,
                    } => {
                        let n = ids.len();
                        self.metrics
                            .backlog_pending_ids
                            .fetch_sub(n, Ordering::Relaxed);
                        if pending_ids.is_empty() && pending_live.is_empty() && !ids.is_empty() {
                            batch_deadline =
                                Some(tokio::time::Instant::now() + self.cfg.batch_window);
                        }
                        for id in ids {
                            let trimmed = js_trim(&id).to_owned();
                            if trimmed.is_empty() {
                                continue;
                            }
                            let fallback = live_recent_fallbacks.remove(&trimmed);
                            pending_ids
                                .entry(trimmed)
                                .and_modify(|(rem, fb)| {
                                    *rem = *rem || from_remote;
                                    if fb.is_none() {
                                        *fb = fallback.clone();
                                    }
                                })
                                .or_insert((from_remote, fallback));
                        }
                        if pending_ids.len() >= self.cfg.batch_max_ids {
                            if !pending_live.is_empty() {
                                self.drain_live_batch(&store, &mut pending_live).await;
                            }
                            self.drain_committed_batch(
                                &store,
                                &live,
                                &mut pending_ids,
                                &mut rechecks,
                            )
                            .await;
                            batch_deadline = if pending_ids.is_empty() && pending_live.is_empty() {
                                None
                            } else {
                                Some(tokio::time::Instant::now() + self.cfg.batch_window)
                            };
                        }
                    }
                    IngestMsg::Inflight {
                        request_id,
                        raw_entry,
                        now_ms,
                    } => {
                        if pending_ids.is_empty() && pending_live.is_empty() {
                            batch_deadline =
                                Some(tokio::time::Instant::now() + self.cfg.batch_window);
                        }
                        pending_live.insert(request_id, (true, raw_entry, now_ms));
                        if pending_live.len() >= self.cfg.batch_max_ids {
                            self.drain_live_batch(&store, &mut pending_live).await;
                            batch_deadline = if pending_ids.is_empty() && pending_live.is_empty() {
                                None
                            } else {
                                Some(tokio::time::Instant::now() + self.cfg.batch_window)
                            };
                        }
                    }
                    IngestMsg::LiveRecent {
                        request_id,
                        raw_entry,
                        now_ms,
                    } => {
                        if pending_ids.is_empty() && pending_live.is_empty() {
                            batch_deadline =
                                Some(tokio::time::Instant::now() + self.cfg.batch_window);
                        }
                        pending_live.insert(request_id, (false, raw_entry, now_ms));
                        if pending_live.len() >= self.cfg.batch_max_ids {
                            self.drain_live_batch(&store, &mut pending_live).await;
                            batch_deadline = if pending_ids.is_empty() && pending_live.is_empty() {
                                None
                            } else {
                                Some(tokio::time::Instant::now() + self.cfg.batch_window)
                            };
                        }
                    }
                    IngestMsg::FlushNow(done) => {
                        while !pending_live.is_empty() {
                            self.drain_live_batch(&store, &mut pending_live).await;
                        }
                        while !pending_ids.is_empty() {
                            self.drain_committed_batch(
                                &store,
                                &live,
                                &mut pending_ids,
                                &mut rechecks,
                            )
                            .await;
                        }
                        batch_deadline = None;
                        let _ = done.send(());
                    }
                },
                None => {
                    // Deadline fired: flush pending live + committed batches and/or due rechecks.
                    let now_inst = Instant::now();
                    if batch_deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
                        if !pending_live.is_empty() {
                            self.drain_live_batch(&store, &mut pending_live).await;
                        }
                        if !pending_ids.is_empty() {
                            self.drain_committed_batch(
                                &store,
                                &live,
                                &mut pending_ids,
                                &mut rechecks,
                            )
                            .await;
                        }
                        batch_deadline = if pending_ids.is_empty() && pending_live.is_empty() {
                            None
                        } else {
                            Some(tokio::time::Instant::now() + self.cfg.batch_window)
                        };
                    }
                    let due_ids: Vec<String> = rechecks
                        .iter()
                        .filter(|(_, r)| r.due_at <= now_inst)
                        .map(|(k, _)| k.clone())
                        .take(self.cfg.batch_max_ids)
                        .collect();
                    if !due_ids.is_empty() {
                        self.process_rechecks(&store, &live, &due_ids, &mut rechecks)
                            .await;
                    }
                }
            }
        }
    }

    async fn drain_live_batch(
        &self,
        store: &Store,
        pending_live: &mut IndexMap<String, (bool, Value, i64)>,
    ) {
        let take = pending_live.len().min(self.cfg.batch_max_ids);
        if take == 0 {
            return;
        }
        let mut batch: Vec<(String, bool, Value, i64)> = Vec::with_capacity(take);
        for _ in 0..take {
            if let Some((id, (in_flight, raw, ts))) = pending_live.shift_remove_index(0) {
                batch.push((id, in_flight, raw, ts));
            }
        }
        let now_ms = (self.clock)();
        if !self.has_recent_subscribers(now_ms) {
            self.ring.lock().idle_gap = true;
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
            Ok((names_res, owners_res)) => (
                names_res.unwrap_or_default(),
                owners_res.unwrap_or_default(),
            ),
            Err(_) => (logview::Names::default(), HashMap::new()),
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
        pending_ids: &mut IndexMap<String, (bool, Option<Value>)>,
        rechecks: &mut HashMap<String, PendingRecheck>,
    ) {
        let take = pending_ids.len().min(self.cfg.batch_max_ids);
        if take == 0 {
            return;
        }
        let mut batch: Vec<(String, bool, Option<Value>)> = Vec::with_capacity(take);
        for _ in 0..take {
            if let Some((id, (from_remote, fb))) = pending_ids.shift_remove_index(0) {
                batch.push((id, from_remote, fb));
            }
        }
        let now_ms = (self.clock)();
        if !self.has_recent_subscribers(now_ms) {
            self.ring.lock().idle_gap = true;
            return;
        }
        let ids: Vec<String> = batch.iter().map(|(id, _, _)| id.clone()).collect();
        match self
            .hydrate_and_publish_pg_ids(store, live, &ids, now_ms)
            .await
        {
            Ok(found_ids) => {
                for (id, from_remote, fb) in batch {
                    if found_ids.contains(&id) {
                        rechecks.remove(&id);
                        continue;
                    }
                    if from_remote {
                        self.enqueue_recheck(rechecks, id, fb);
                    } else if let Some(raw) = fb {
                        self.hydrate_and_publish_live_entry(store, &id, &raw, false, now_ms)
                            .await;
                    }
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, count = ids.len(), "usage-logs SSE PG batch fetch failed");
                self.metrics
                    .missed_events
                    .fetch_add(ids.len() as u64, Ordering::Relaxed);
            }
        }
    }

    fn enqueue_recheck(
        &self,
        rechecks: &mut HashMap<String, PendingRecheck>,
        id: String,
        live_recent: Option<Value>,
    ) {
        if rechecks.contains_key(&id) || rechecks.len() >= self.cfg.recheck_max_entries {
            if rechecks.len() >= self.cfg.recheck_max_entries {
                self.metrics.missed_events.fetch_add(1, Ordering::Relaxed);
            }
            return;
        }
        self.metrics
            .pg_recheck_enqueued
            .fetch_add(1, Ordering::Relaxed);
        rechecks.insert(
            id,
            PendingRecheck {
                attempts: 1,
                due_at: Instant::now() + self.cfg.recheck_base_delay,
                live_recent,
            },
        );
    }

    async fn process_rechecks(
        &self,
        store: &Store,
        live: &LiveLogs,
        due_ids: &[String],
        rechecks: &mut HashMap<String, PendingRecheck>,
    ) {
        let now_ms = (self.clock)();
        if !self.has_recent_subscribers(now_ms) {
            rechecks.clear();
            self.ring.lock().idle_gap = true;
            return;
        }
        let Ok(found) = self
            .hydrate_and_publish_pg_ids(store, live, due_ids, now_ms)
            .await
        else {
            self.metrics
                .missed_events
                .fetch_add(due_ids.len() as u64, Ordering::Relaxed);
            return;
        };
        for id in due_ids {
            if found.contains(id) {
                rechecks.remove(id);
                self.metrics
                    .pg_recheck_resolved
                    .fetch_add(1, Ordering::Relaxed);
                continue;
            }
            let Some(entry) = rechecks.get_mut(id) else {
                continue;
            };
            if entry.attempts >= self.cfg.recheck_max_attempts {
                let expired = rechecks.remove(id);
                self.metrics
                    .pg_recheck_expired
                    .fetch_add(1, Ordering::Relaxed);
                if let Some(raw) = expired.and_then(|e| e.live_recent) {
                    self.hydrate_and_publish_live_entry(store, id, &raw, false, now_ms)
                        .await;
                }
            } else {
                let shift = u32::from(entry.attempts.min(4));
                entry.attempts += 1;
                entry.due_at =
                    Instant::now() + self.cfg.recheck_base_delay.saturating_mul(1 << shift);
            }
        }
    }

    /// Hydrate `request_ids` from PG using the EXACT same projection pipeline as
    /// `GET /api/panel/usage-logs` (`P/handlers/logs.rs::list_batch`) and publish each row.
    pub async fn hydrate_and_publish_pg_ids(
        &self,
        store: &Store,
        live: &LiveLogs,
        request_ids: &[String],
        now_ms: i64,
    ) -> vm2_store::Result<HashSet<String>> {
        self.metrics
            .pg_batch_queries
            .fetch_add(1, Ordering::Relaxed);
        let view = store.usage_logs_view(None);
        let batch = view.fetch_by_request_ids(request_ids).await?;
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

        let mut found = HashSet::with_capacity(batch.rows.len());
        for (raw_row, projected) in batch.rows.into_iter().zip(hydrated.into_iter()) {
            let req_id = raw_row
                .get("request_id")
                .filter(|v| truthy(v))
                .map(to_js_string)
                .unwrap_or_default();
            if req_id.is_empty() {
                continue;
            }
            found.insert(req_id.clone());
            if let Some(m) = raw_row.as_object() {
                live.finish(&req_id, Some(m), now_ms);
            }
            let created_at_ms = raw_row
                .get("created_at")
                .and_then(|v| parse_date_ms(&to_js_string(v)))
                .unwrap_or(now_ms);
            let row_id = raw_row
                .get("id")
                .filter(|v| truthy(v))
                .map(to_js_string)
                .unwrap_or_else(|| req_id.clone());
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
        let key_owners = key_owners_res.unwrap_or_default();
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
