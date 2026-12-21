//! In-flight / just-finished requests for the log page: the in-process path of Node's
//! `LiveLogCache` (`src/lib/cache/live-log-cache.mjs`; no Redis in vm2d, a single process sees every
//! request) — `startRequest` / `updatePhase` / `finishRequest` (local maps), `listLiveAndRecent`,
//! `getInflightCount`, `getActiveSessionCounts`, `clearLocal` — plus the readers in
//! usage-logs-view.mjs that merge them into the page: `normalizeLiveRawEntry`,
//! `matchAndNormalizeLiveEntry`, `entryBelongsToOwner`, `liveEntryToUsageLogRow`,
//! `_mergePageWithLive` and the live overlay of
//! `activeSessionsAsync` / `overviewAsync` (:2694-2840, :2990-3038).
//!
//! The data plane publishes into [`LiveLogs`] (`start` / `update_phase` / `finish`); the panel only
//! reads. Everything is O(entries) under a short mutex, never awaited while held.

use crate::logview::{self, Names, nullable_num, num};
use crate::usage::UsageDeps;
use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use vm2_core::errors::class as ec;
use vm2_store::jscompat_local::{
    iso_from_ms, js_trim, parse_date_ms, to_js_string, to_number, truthy, utf16_prefix,
};
use vm2_store::usage_logs_view::{Cursor, Filters, INFLIGHT_CURSOR};

const REQ_TTL_MS: i64 = 300_000;
const RECENT_TTL_MS: i64 = 15_000;
const RECENT_MAX: usize = 2_000;
const MAX_INFLIGHT: usize = 15_000;
const MAX_RECENT_JEV_STATE_CHARS: usize = 4_096;

const RECENT_ENTRY_WHITELIST: &[&str] = &[
    "id",
    "created_at",
    "ts",
    "started_at",
    "completed_at",
    "log_mode",
    "user_id",
    "owner_user_id",
    "vm_owner_user_id",
    "api_key_id",
    "api_key_kind",
    "api_key_presented",
    "group_id",
    "session_id",
    "outbound_session_id",
    "session_key",
    "inbound_device_id",
    "vm_id",
    "account_id",
    "final_account_id",
    "usage_account_id",
    "workspace",
    "via",
    "final_state",
    "attempt_count",
    "method",
    "path",
    "endpoint",
    "protocol",
    "model",
    "requested_model",
    "upstream_model",
    "model_mismatch",
    "stream",
    "has_tools",
    "service_tier",
    "upstream_service_tier",
    "speed",
    "long_context",
    "reasoning_effort",
    "status",
    "upstream_status",
    "upstream_400_message",
    "duration_ms",
    "first_token_ms",
    "ttft_ms",
    "first_byte_ms",
    "generation_ms",
    "stop_reason",
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_creation_tokens",
    "cache_creation_5m_tokens",
    "cache_creation_1h_tokens",
    "web_search_requests",
    "input_cost",
    "output_cost",
    "cache_read_cost",
    "cache_creation_cost",
    "web_search_cost",
    "image_cost",
    "total_cost",
    "actual_cost",
    "rate_multiplier",
    "pricing_model",
    "price_source",
    "price_version",
    "error_code",
    "error_message",
    "upstream_type",
    "error_details",
    "error_class",
    "error_owner",
    "error_label",
    "intercept",
    "user_agent",
    "ip_address",
    "ip",
    "client_ip",
    "actual_input_tokens",
];

#[derive(Default)]
struct Inner {
    inflight: IndexMap<String, Map<String, Value>>,
    recent: VecDeque<(Map<String, Value>, i64)>,
    recent_counts: HashMap<String, usize>,
    session_conc: HashMap<String, i64>,
    #[cfg(test)]
    recent_lookup_steps: usize,
}

/// Live in-flight and recently finished requests.
#[derive(Default)]
pub struct LiveLogs {
    inner: Mutex<Inner>,
    inflight_len: AtomicUsize,
    /// The gateway's RAII guards own these entries until completion, even on long streams.
    pub gateway_inflight: std::sync::OnceLock<Box<dyn Fn() -> Vec<Value> + Send + Sync>>,
}

fn n_or(v: Option<&Value>) -> Option<f64> {
    v.map(to_number).filter(|n| n.is_finite() && *n != 0.0)
}

/// `resolveSessionKey(entry)`.
fn resolve_session_key(e: &Map<String, Value>) -> Option<String> {
    for k in [
        "sessionKey",
        "session_key",
        "session_id",
        "outbound_session_id",
    ] {
        if let Some(v) = e.get(k).filter(|v| truthy(v)) {
            let s = js_trim(&to_js_string(v)).to_owned();
            return (!s.is_empty()).then_some(s);
        }
    }
    None
}

/// `buildLivePayload(entry)`.
fn build_live(e: &Map<String, Value>, now: i64) -> Map<String, Value> {
    let live = e
        .get("_live")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let started = n_or(e.get("started_at"))
        .or_else(|| n_or(live.get("started_at")))
        .unwrap_or(now as f64);
    let pick = |k: &str, alt: &[&str]| -> Value {
        if let Some(v) = live.get(k) {
            return v.clone();
        }
        for a in alt {
            if let Some(v) = e.get(*a).filter(|v| !v.is_null()) {
                return v.clone();
            }
        }
        Value::Null
    };
    let attempt = n_or(live.get("attempt_count").or(e.get("attempt_count"))).unwrap_or(0.0);
    let ttft = pick("ttft_ms", &["ttft_ms", "first_token_ms"]);
    let s = |v: Value| {
        if v.is_null() {
            v
        } else {
            json!(to_js_string(&v))
        }
    };
    let phase = live
        .get("phase")
        .filter(|v| truthy(v))
        .or_else(|| e.get("phase").filter(|v| truthy(v)))
        .map(to_js_string)
        .unwrap_or_else(|| "routing".into());
    let mut m = Map::new();
    m.insert("phase".into(), json!(phase));
    m.insert(
        "attempt_count".into(),
        vm2_store::jscompat_local::number_value(attempt),
    );
    m.insert(
        "started_at".into(),
        vm2_store::jscompat_local::number_value(started),
    );
    m.insert(
        "ttft_ms".into(),
        if ttft.is_null() {
            Value::Null
        } else {
            vm2_store::jscompat_local::number_value(to_number(&ttft))
        },
    );
    m.insert("vm_id".into(), s(pick("vm_id", &["vm_id"])));
    m.insert("account_id".into(), s(pick("account_id", &["account_id"])));
    m.insert(
        "active_provider".into(),
        s(pick("active_provider", &["active_provider"])),
    );
    m
}

impl LiveLogs {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    fn sync_inflight_len(&self, g: &Inner) {
        self.inflight_len.store(g.inflight.len(), Ordering::Release);
    }

    /// Lock-free check for whether `LiveLogs`'s local `inflight` map currently holds any entries.
    pub fn has_local_inflight(&self) -> bool {
        self.inflight_len.load(Ordering::Acquire) > 0
    }

    /// `startRequest(requestId, entry)`.
    pub fn start(&self, request_id: &str, entry: Map<String, Value>, now: i64) {
        if request_id.is_empty() {
            return;
        }
        let (stored, session_key) = build_start_entry(request_id, entry, now);
        let mut g = self.inner.lock();
        apply_start_locked(&mut g, request_id, stored, session_key, now);
        self.sync_inflight_len(&g);
    }

    /// `updatePhase(requestId, patch)`.
    pub fn update_phase(&self, request_id: &str, patch: &Map<String, Value>) {
        self.update_phase_at(request_id, patch, vm2_store::time::system_now_ms());
    }

    pub(crate) fn update_phase_at(&self, request_id: &str, patch: &Map<String, Value>, now: i64) {
        let mut g = self.inner.lock();
        // finish removes the entry under this same lock. A late update cannot
        // recreate it, so no separate history of finished IDs is needed.
        apply_update_phase_locked(&mut g, request_id, patch, now);
    }

    /// `finishRequest(requestId, completedSummary)`.
    pub fn finish(&self, request_id: &str, summary: Option<&Map<String, Value>>, now: i64) {
        if summary.is_none() && self.inflight_len.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut g = self.inner.lock();
        let prev = g.inflight.swap_remove(request_id);
        if let Some(k) = prev
            .as_ref()
            .and_then(|p| p.get("_sessionKey"))
            .and_then(Value::as_str)
        {
            decr(&mut g.session_conc, k);
        }
        self.sync_inflight_len(&g);
        let Some(summary) = summary else { return };
        let completed = n_or(summary.get("completed_at")).unwrap_or(now as f64);
        let mut merged = prev.clone().unwrap_or_default();
        for (k, v) in summary {
            merged.insert(k.clone(), v.clone());
        }
        merged.insert("request_id".into(), json!(request_id));
        for k in ["user_id", "owner_user_id", "vm_owner_user_id", "api_key_id"] {
            let v = summary
                .get(k)
                .filter(|v| !v.is_null())
                .or_else(|| {
                    prev.as_ref()
                        .and_then(|p| p.get(k))
                        .filter(|v| !v.is_null())
                })
                .cloned()
                .unwrap_or(Value::Null);
            merged.insert(k.into(), v);
        }
        let started = prev
            .as_ref()
            .and_then(|p| p.get("started_at"))
            .filter(|v| !v.is_null())
            .or_else(|| summary.get("started_at").filter(|v| !v.is_null()))
            .cloned()
            .unwrap_or(json!(completed));
        merged.insert("started_at".into(), started);
        merged.insert("completed_at".into(), json!(completed));
        let created = summary
            .get("created_at")
            .filter(|v| truthy(v))
            .cloned()
            .unwrap_or_else(|| json!(iso_from_ms(completed as i64)));
        merged.insert("created_at".into(), created);
        let entry = format_recent(&merged);
        push_recent(&mut g, entry, completed as i64);
        prune_recent(&mut g, completed as i64);
    }

    /// `clearLocal()`.
    pub fn clear(&self) {
        let mut g = self.inner.lock();
        *g = Inner::default();
        self.inflight_len.store(0, Ordering::Release);
    }

    /// Number of entries currently retained in the bounded `recent` ring.
    pub fn recent_len(&self) -> usize {
        self.inner.lock().recent.len()
    }

    #[cfg(test)]
    fn take_recent_lookup_steps(&self) -> usize {
        std::mem::take(&mut self.inner.lock().recent_lookup_steps)
    }

    #[cfg(test)]
    fn recent_distinct_count(&self) -> usize {
        self.inner.lock().recent_counts.len()
    }

    #[cfg(test)]
    fn recent_refcount(&self, request_id: &str) -> usize {
        self.inner
            .lock()
            .recent_counts
            .get(request_id)
            .copied()
            .unwrap_or(0)
    }

    /// Upsert an in-flight request from gateway `mark_inflight`: starts it if new, updates phase
    /// if already in-flight, and ignores late updates for an already-finished request.
    /// Returns the formatted in-flight raw entry when applied (ready for SSE projection).
    pub fn upsert_inflight(
        &self,
        request_id: &str,
        entry: Map<String, Value>,
        now: i64,
    ) -> Option<Value> {
        if request_id.is_empty() {
            return None;
        }
        let snapshot = {
            let mut g = self.inner.lock();
            prune_recent(&mut g, now);
            if recent_contains(&mut g, request_id) {
                return None;
            }
            if g.inflight.contains_key(request_id) {
                apply_update_phase_locked(&mut g, request_id, &entry, now);
            } else {
                let (stored, session_key) = build_start_entry(request_id, entry, now);
                apply_start_locked(&mut g, request_id, stored, session_key, now);
                self.sync_inflight_len(&g);
            }
            g.inflight.get(request_id).cloned()
        };
        snapshot.map(|e| Value::Object(format_inflight_owned(e, now)))
    }

    /// Check in O(1) that `request_id` is not already in `recent`, and if not, return the
    /// formatted in-flight entry for SSE projection WITHOUT duplicating the entry into
    /// `LiveLogs.inflight` (used when `gateway_inflight` is already the single authoritative
    /// in-flight source).
    pub fn format_inflight_if_not_recent(
        &self,
        request_id: &str,
        entry: Map<String, Value>,
        now: i64,
    ) -> Option<Value> {
        if request_id.is_empty() {
            return None;
        }
        {
            let mut g = self.inner.lock();
            prune_recent(&mut g, now);
            if recent_contains(&mut g, request_id) {
                return None;
            }
        }
        let (stored, _) = build_start_entry(request_id, entry, now);
        Some(Value::Object(format_inflight_owned(stored, now)))
    }

    /// Snapshot all currently active in-flight raw entries (merging `gateway_inflight` and local
    /// `LiveLogs.inflight`, excluding already-finished `recent` entries, with no limit truncation).
    pub fn snapshot_inflight(&self, now: i64) -> Vec<Value> {
        let gateway_entries = self
            .gateway_inflight
            .get()
            .map(|snapshot| snapshot())
            .unwrap_or_default();
        let mut by_id: IndexMap<String, Value> = IndexMap::new();
        let mut g = self.inner.lock();
        prune_inflight(&mut g, REQ_TTL_MS, now);
        self.sync_inflight_len(&g);
        prune_recent(&mut g, now);
        merge_inflight_sources(&mut by_id, gateway_entries, &g, now);
        drop(g);
        by_id.into_values().collect()
    }

    /// `GET /api-keys`'s `liveInflightByKey` (panel-routes.mjs:3655): the first 500 live rows
    /// (`listLiveAndRecent({ limit: 500, includeRecent: false })`), counted per `api_key_id`.
    pub fn inflight_by_key(&self, now: i64) -> std::collections::HashMap<String, u64> {
        let mut out = std::collections::HashMap::new();
        for item in self.list_live_and_recent(500, false, now) {
            if !item.get("in_flight").is_some_and(truthy) {
                continue;
            }
            let Some(kid) = item.get("api_key_id").filter(|v| truthy(v)) else {
                continue;
            };
            *out.entry(to_js_string(kid)).or_insert(0) += 1;
        }
        out
    }

    /// `listLiveAndRecent({ limit, includeRecent, now })` (unscoped, as every panel caller asks).
    pub fn list_live_and_recent(&self, limit: usize, include_recent: bool, now: i64) -> Vec<Value> {
        let cap = limit.max(1);
        let gateway_entries = self
            .gateway_inflight
            .get()
            .map(|snapshot| snapshot())
            .unwrap_or_default();
        let mut by_id: IndexMap<String, Value> = IndexMap::new();
        let mut g = self.inner.lock();
        prune_inflight(&mut g, REQ_TTL_MS, now);
        self.sync_inflight_len(&g);
        prune_recent(&mut g, now);
        merge_inflight_sources(&mut by_id, gateway_entries, &g, now);
        if include_recent {
            for (entry, at) in &g.recent {
                if now - at <= RECENT_TTL_MS {
                    let id = entry
                        .get("request_id")
                        .map(to_js_string)
                        .unwrap_or_default();
                    by_id.insert(id, Value::Object(entry.clone()));
                }
            }
        }
        drop(g);
        let mut merged: Vec<Value> = by_id.into_values().collect();
        let ts = |v: &Value| -> f64 {
            n_or(v.get("completed_at"))
                .or_else(|| n_or(v.get("started_at")))
                .or_else(|| {
                    v.get("created_at")
                        .and_then(Value::as_str)
                        .and_then(parse_date_ms)
                        .map(|m| m as f64)
                        .filter(|m| *m != 0.0)
                })
                .unwrap_or(0.0)
        };
        merged.sort_by(|a, b| {
            ts(b)
                .partial_cmp(&ts(a))
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    let id_a = a.get("request_id").and_then(Value::as_str).unwrap_or("");
                    let id_b = b.get("request_id").and_then(Value::as_str).unwrap_or("");
                    id_b.cmp(id_a)
                })
        });
        merged.truncate(cap);
        merged
    }

    /// `getInflightCount({ now })`.
    pub fn inflight_count(&self, now: i64) -> usize {
        let gateway_entries = self
            .gateway_inflight
            .get()
            .map(|snapshot| snapshot())
            .unwrap_or_default();
        let mut g = self.inner.lock();
        prune_inflight(&mut g, REQ_TTL_MS, now);
        self.sync_inflight_len(&g);
        prune_recent(&mut g, now);
        let mut seen: HashSet<&str> = HashSet::new();
        let gw_extra = gateway_entries
            .iter()
            .filter_map(|e| e.get("request_id").and_then(Value::as_str))
            .filter(|id| {
                !g.recent_counts.contains_key(*id)
                    && !g.inflight.contains_key(*id)
                    && seen.insert(*id)
            })
            .count();
        g.inflight.len() + gw_extra
    }

    /// `getActiveSessionCounts(keys)`.
    pub fn session_counts(&self, keys: &[String]) -> HashMap<String, i64> {
        let gateway_entries = self
            .gateway_inflight
            .get()
            .map(|snapshot| snapshot())
            .unwrap_or_default();
        let now = vm2_store::time::system_now_ms();
        let mut g = self.inner.lock();
        prune_recent(&mut g, now);
        let mut out: HashMap<String, i64> = keys
            .iter()
            .map(|k| {
                (
                    k.clone(),
                    g.session_conc.get(k).copied().unwrap_or(0).max(0),
                )
            })
            .collect();
        let mut seen: HashSet<&str> = HashSet::new();
        for entry in &gateway_entries {
            let Some(obj) = entry.as_object() else {
                continue;
            };
            let Some(id) = obj.get("request_id").and_then(Value::as_str) else {
                continue;
            };
            if g.recent_counts.contains_key(id) || g.inflight.contains_key(id) || !seen.insert(id) {
                continue;
            }
            if let Some(sk) = resolve_session_key(obj) {
                if let Some(slot) = out.get_mut(&sk) {
                    *slot += 1;
                }
            }
        }
        out
    }
}

fn entry_freshness_ms(v: &Value) -> f64 {
    n_or(v.get("updated_at"))
        .or_else(|| n_or(v.get("started_at")))
        .unwrap_or(0.0)
}

fn merge_inflight_sources(
    by_id: &mut IndexMap<String, Value>,
    gateway_entries: Vec<Value>,
    g: &Inner,
    now: i64,
) {
    for entry in gateway_entries {
        if let Some(id) = entry.get("request_id").and_then(Value::as_str) {
            if !g.recent_counts.contains_key(id) {
                by_id.insert(id.to_owned(), entry);
            }
        }
    }
    for e in g.inflight.values() {
        let f = format_inflight(e, now);
        let id = f.get("request_id").map(to_js_string).unwrap_or_default();
        let local_val = Value::Object(f);
        let should_insert = match by_id.get(&id) {
            Some(existing) => entry_freshness_ms(&local_val) > entry_freshness_ms(existing),
            None => true,
        };
        if should_insert {
            by_id.insert(id, local_val);
        }
    }
}

fn build_start_entry(
    request_id: &str,
    entry: Map<String, Value>,
    now: i64,
) -> (Map<String, Value>, Option<String>) {
    let started = n_or(entry.get("started_at"))
        .or_else(|| n_or(entry.get("t0")))
        .unwrap_or(now as f64);
    let session_key = resolve_session_key(&entry);
    let mut seed = entry.clone();
    seed.insert("started_at".into(), json!(started));
    if !seed.get("phase").is_some_and(truthy) {
        seed.insert("phase".into(), json!("routing"));
    }
    if seed.get("attempt_count").is_none_or(Value::is_null) {
        seed.insert("attempt_count".into(), json!(0));
    }
    let live = build_live(&seed, now);
    let mut stored = entry;
    stored.insert("request_id".into(), json!(request_id));
    for k in ["user_id", "owner_user_id", "vm_owner_user_id", "api_key_id"] {
        let v = stored.get(k).cloned().unwrap_or(Value::Null);
        stored.insert(k.into(), v);
    }
    stored.insert("started_at".into(), json!(started));
    let updated = n_or(stored.get("updated_at"))
        .unwrap_or(started)
        .min(now as f64);
    stored.insert("updated_at".into(), json!(updated));
    if !stored.get("created_at").is_some_and(truthy) {
        stored.insert("created_at".into(), json!(iso_from_ms(started as i64)));
    }
    for (k, lk) in [
        ("vm_id", "vm_id"),
        ("account_id", "account_id"),
        ("attempt_count", "attempt_count"),
        ("ttft_ms", "ttft_ms"),
        ("active_provider", "active_provider"),
        ("phase", "phase"),
    ] {
        stored.insert(k.into(), live.get(lk).cloned().unwrap_or(Value::Null));
    }
    stored.insert("in_flight".into(), json!(true));
    stored.insert("_live".into(), Value::Object(live));
    stored.insert(
        "_sessionKey".into(),
        session_key
            .clone()
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    (stored, session_key)
}

fn apply_start_locked(
    g: &mut Inner,
    request_id: &str,
    stored: Map<String, Value>,
    session_key: Option<String>,
    now: i64,
) {
    if let Some(previous) = g.inflight.insert(request_id.to_owned(), stored) {
        if let Some(k) = previous.get("_sessionKey").and_then(Value::as_str) {
            decr(&mut g.session_conc, k);
        }
    }
    if let Some(k) = session_key {
        *g.session_conc.entry(k).or_default() += 1;
    }
    prune_inflight(g, REQ_TTL_MS, now);
}

fn apply_update_phase_locked(
    g: &mut Inner,
    request_id: &str,
    patch: &Map<String, Value>,
    now: i64,
) {
    let Some(existing) = g.inflight.get_mut(request_id) else {
        return;
    };
    let mut live = existing
        .get("_live")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let s = |v: &Value| {
        if v.is_null() {
            Value::Null
        } else {
            json!(to_js_string(v))
        }
    };
    if let Some(p) = patch.get("phase") {
        live.insert("phase".into(), json!(to_js_string(p)));
    }
    if let Some(a) = patch.get("attempt_count") {
        let n = to_number(a);
        live.insert(
            "attempt_count".into(),
            json!(if n.is_finite() { n } else { 0.0 }),
        );
    }
    if let Some(t) = patch.get("ttft_ms").or(patch.get("first_token_ms")) {
        live.insert(
            "ttft_ms".into(),
            if t.is_null() {
                Value::Null
            } else {
                json!(to_number(t))
            },
        );
    }
    for k in ["vm_id", "account_id", "active_provider"] {
        if let Some(v) = patch.get(k) {
            live.insert(k.into(), s(v));
        }
    }
    let orig_started = existing.get("started_at").cloned().unwrap_or(Value::Null);
    let orig_session_key = existing.get("_sessionKey").cloned().unwrap_or(Value::Null);
    for (k, v) in patch {
        existing.insert(k.clone(), v.clone());
    }
    existing.insert("request_id".into(), json!(request_id));
    existing.insert("updated_at".into(), json!(now));
    existing.insert("started_at".into(), orig_started);
    for k in [
        "vm_id",
        "account_id",
        "attempt_count",
        "ttft_ms",
        "active_provider",
        "phase",
    ] {
        existing.insert(k.into(), live.get(k).cloned().unwrap_or(Value::Null));
    }
    existing.insert("in_flight".into(), json!(true));
    existing.insert("_live".into(), Value::Object(live));
    existing.insert("_sessionKey".into(), orig_session_key);
}

fn decr(map: &mut HashMap<String, i64>, k: &str) {
    let next = map.get(k).copied().unwrap_or(0) - 1;
    if next <= 0 {
        map.remove(k);
    } else {
        map.insert(k.to_owned(), next);
    }
}

fn prune_inflight(g: &mut Inner, max_age: i64, now: i64) {
    let cutoff = (now - max_age) as f64;
    let expired: Vec<String> = g
        .inflight
        .iter()
        .filter(|(_, e)| e.get("updated_at").map(to_number).unwrap_or(0.0) < cutoff)
        .map(|(k, _)| k.clone())
        .collect();
    for id in expired {
        if let Some(e) = g.inflight.swap_remove(&id) {
            if let Some(k) = e.get("_sessionKey").and_then(Value::as_str) {
                decr(&mut g.session_conc, k);
            }
        }
    }
    while g.inflight.len() > MAX_INFLIGHT {
        if let Some((_, e)) = g.inflight.shift_remove_index(0) {
            if let Some(k) = e.get("_sessionKey").and_then(Value::as_str) {
                decr(&mut g.session_conc, k);
            }
        }
    }
}

fn push_recent(g: &mut Inner, entry: Map<String, Value>, completed: i64) {
    if let Some(id) = entry.get("request_id").and_then(Value::as_str) {
        *g.recent_counts.entry(id.to_owned()).or_insert(0) += 1;
    }
    g.recent.push_back((entry, completed));
}

fn pop_recent_front(g: &mut Inner) {
    if let Some((entry, _)) = g.recent.pop_front() {
        if let Some(id) = entry.get("request_id").and_then(Value::as_str) {
            if let Some(count) = g.recent_counts.get_mut(id) {
                if *count <= 1 {
                    g.recent_counts.remove(id);
                } else {
                    *count -= 1;
                }
            }
        }
    }
}

fn recent_contains(g: &mut Inner, request_id: &str) -> bool {
    #[cfg(test)]
    {
        g.recent_lookup_steps = g.recent_lookup_steps.saturating_add(1);
    }
    g.recent_counts.contains_key(request_id)
}

fn prune_recent(g: &mut Inner, now: i64) {
    let cutoff = now - RECENT_TTL_MS;
    while g.recent.len() > RECENT_MAX || g.recent.front().is_some_and(|(_, at)| *at < cutoff) {
        pop_recent_front(g);
    }
}

/// `formatInflightEntry(raw, now)`.
fn format_inflight(raw: &Map<String, Value>, now: i64) -> Map<String, Value> {
    format_inflight_owned(raw.clone(), now)
}

fn format_inflight_owned(mut out: Map<String, Value>, now: i64) -> Map<String, Value> {
    let live = build_live(&out, now);
    let started = live.get("started_at").map(to_number).unwrap_or(now as f64);
    let req_id = out.get("request_id").map(to_js_string).unwrap_or_default();
    let has_created_at = out.get("created_at").is_some_and(truthy);
    out.insert("request_id".into(), json!(req_id));
    out.insert("started_at".into(), json!(started));
    if !has_created_at {
        out.insert("created_at".into(), json!(iso_from_ms(started as i64)));
    }
    out.insert(
        "vm_id".into(),
        live.get("vm_id").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "account_id".into(),
        live.get("account_id").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "attempt_count".into(),
        live.get("attempt_count").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "first_token_ms".into(),
        live.get("ttft_ms").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "duration_ms".into(),
        json!(((now as f64) - started).max(0.0)),
    );
    out.insert("status".into(), Value::Null);
    out.insert("in_flight".into(), json!(true));
    out.insert("_live".into(), Value::Object(live));
    out.shift_remove("_sessionKey");
    out
}

/// `formatRecentEntry(raw)`.
fn format_recent(raw: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert(
        "request_id".into(),
        json!(raw.get("request_id").map(to_js_string).unwrap_or_default()),
    );
    out.insert("in_flight".into(), json!(false));
    for k in RECENT_ENTRY_WHITELIST {
        if let Some(v) = raw.get(*k) {
            out.insert((*k).into(), v.clone());
        }
    }
    if let Some(j) = raw
        .get("jev_state")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let v = if vm2_store::jscompat_local::utf16_len(j) > MAX_RECENT_JEV_STATE_CHARS {
            format!(
                "{}…[truncated]",
                utf16_prefix(j, MAX_RECENT_JEV_STATE_CHARS)
            )
        } else {
            j.to_owned()
        };
        out.insert("jev_state".into(), json!(v));
    }
    out
}

// ------------------------------------------------------------------------------ readers

/// `entryBelongsToOwner(entry, owner, keys)`.
pub fn entry_belongs_to_owner(e: &Value, owner: Option<&str>, keys: &HashSet<String>) -> bool {
    let Some(owner) = owner.map(js_trim).filter(|o| !o.is_empty()) else {
        return true;
    };
    if let Some(scoped) = vm2_store::usage_logs_view::owner_key_scope(owner) {
        return match e.get("api_key_id") {
            Some(v) if !v.is_null() && v.as_str() != Some("") => {
                let kid = to_js_string(v);
                scoped.iter().any(|k| k == &kid)
            }
            _ => false,
        };
    }
    let is = |k: &str| {
        e.get(k)
            .filter(|v| !v.is_null())
            .is_some_and(|v| to_js_string(v) == owner)
    };
    if is("user_id") || is("owner_user_id") || is("vm_owner_user_id") {
        return true;
    }
    match e.get("api_key_id") {
        Some(v) if !v.is_null() && v.as_str() != Some("") => keys.contains(&to_js_string(v)),
        _ => false,
    }
}

/// `normalizeLiveRawEntry(entry, now)`.
pub fn normalize_live_raw_entry(e: &Value, now: i64) -> Value {
    let live = e.get("_live").and_then(Value::as_object);
    let in_flight = e.get("in_flight") == Some(&Value::Bool(true));
    let created_ms = e
        .get("created_at")
        .filter(|v| truthy(v))
        .and_then(|v| parse_date_ms(&to_js_string(v)));
    let started = n_or(
        live.and_then(|l| l.get("started_at"))
            .or(e.get("started_at")),
    )
    .or(created_ms.map(|m| m as f64))
    .unwrap_or(now as f64);
    let created = e
        .get("created_at")
        .filter(|v| truthy(v))
        .or_else(|| e.get("ts").filter(|v| truthy(v)))
        .cloned()
        .unwrap_or_else(|| {
            if in_flight {
                json!(iso_from_ms(started as i64))
            } else {
                let c = n_or(e.get("completed_at")).unwrap_or(now as f64);
                json!(iso_from_ms(c as i64))
            }
        });
    let lv = |k: &str| live.and_then(|l| l.get(k)).cloned();
    let nn = |v: Option<&Value>| v.filter(|v| !v.is_null()).cloned();
    let vm_id = lv("vm_id")
        .or_else(|| nn(e.get("vm_id")))
        .unwrap_or(Value::Null);
    let account_id = lv("account_id")
        .or_else(|| nn(e.get("account_id")))
        .unwrap_or(Value::Null);
    let attempt = lv("attempt_count")
        .or_else(|| nn(e.get("attempt_count")))
        .unwrap_or(Value::Null);
    let ttft = lv("ttft_ms")
        .or_else(|| nn(e.get("first_token_ms")))
        .or_else(|| nn(e.get("ttft_ms")))
        .unwrap_or(Value::Null);
    let path = nn(e.get("path"))
        .or_else(|| nn(e.get("endpoint")))
        .unwrap_or(Value::Null);
    let ip = nn(e.get("ip_address"))
        .or_else(|| nn(e.get("ip")))
        .or_else(|| nn(e.get("client_ip")))
        .unwrap_or(Value::Null);
    let session = json!(vm2_store::usage_logs_view::client_id(e));
    let mut base = e.as_object().cloned().unwrap_or_default();
    let id = e
        .get("id")
        .filter(|v| truthy(v))
        .cloned()
        .unwrap_or_else(|| {
            json!(format!(
                "live_{}",
                e.get("request_id")
                    .filter(|v| truthy(v))
                    .map(to_js_string)
                    .unwrap_or_default()
            ))
        });
    base.insert("id".into(), id);
    base.insert(
        "request_id".into(),
        e.get("request_id")
            .filter(|v| !v.is_null())
            .map(|v| json!(to_js_string(v)))
            .unwrap_or(Value::Null),
    );
    base.insert("created_at".into(), created);
    base.insert("path".into(), path);
    base.insert("ip_address".into(), ip);
    base.insert("vm_id".into(), vm_id);
    base.insert(
        "final_account_id".into(),
        nn(e.get("final_account_id")).unwrap_or_else(|| account_id.clone()),
    );
    base.insert("account_id".into(), account_id);
    base.insert("attempt_count".into(), attempt);
    base.insert("first_token_ms".into(), ttft);
    base.insert("session_id".into(), session);
    base.insert(
        "outbound_session_id".into(),
        nn(e.get("outbound_session_id")).unwrap_or(Value::Null),
    );
    base.insert(
        "duration_ms".into(),
        if in_flight {
            json!(((now as f64) - started).max(0.0))
        } else {
            nn(e.get("duration_ms")).unwrap_or(Value::Null)
        },
    );
    base.insert(
        "status".into(),
        if in_flight {
            Value::Null
        } else {
            nn(e.get("status")).unwrap_or(Value::Null)
        },
    );
    if in_flight {
        base.insert("error_class".into(), Value::Null);
        base.insert("error_owner".into(), Value::Null);
        base.insert("error_label".into(), Value::Null);
        Value::Object(base)
    } else {
        ec::enrich_log_row(&Value::Object(base))
    }
}

/// `matchAndNormalizeLiveEntry(rawEntry, filters, defaultMuted, { now, getOwnerKeyIds })`.
///
/// Reuses `vm2_store::usage_logs_view::build_filter_with(...).matches_row(...)` so first-page
/// live/in-flight merging shares one single source of truth with list SQL (including PostgreSQL
/// `LIKE` wildcards/escapes for `q`, `risk_events`, `errors_only`, `failed_only`, and muted
/// classes) and SSE filtering.
pub fn match_and_normalize(
    raw: &Value,
    fl: &Map<String, Value>,
    muted_default: &[String],
    now: i64,
    owner_keys: &HashSet<String>,
) -> Option<Value> {
    match_with_sessions(
        raw,
        fl,
        muted_default,
        now,
        owner_keys,
        &vm2_store::usage_logs_view::SessionFilter::from_filters(fl),
    )
}

pub(crate) fn match_with_sessions(
    raw: &Value,
    fl: &Map<String, Value>,
    muted_default: &[String],
    now: i64,
    owner_keys: &HashSet<String>,
    sessions: &vm2_store::usage_logs_view::SessionFilter,
) -> Option<Value> {
    if !raw.get("request_id").is_some_and(truthy) {
        return None;
    }
    let in_flight = raw.get("in_flight") == Some(&Value::Bool(true));
    let row = normalize_live_raw_entry(raw, now);
    let built = vm2_store::usage_logs_view::build_filter(fl, muted_default, false, sessions);
    built
        .matches_row(&row, in_flight, |kid| owner_keys.contains(kid))
        .then_some(row)
}

const GENERIC_LIVE_PROVIDERS: [&str; 5] = ["claude", "anthropic", "openai", "codex", "gemini"];

/// `liveEntryToUsageLogRow(rawEntry, names, now, normalizedRow)`.
pub fn live_entry_to_row(raw: &Value, names: &Names, now: i64, row: &Value) -> Value {
    let in_flight = raw.get("in_flight") == Some(&Value::Bool(true));
    let mut view = logview::to_usage_log_row(row, names, Vec::new(), &[], &[]);
    let Some(o) = view.as_object_mut() else {
        return view;
    };
    if !in_flight {
        o.insert("in_flight".into(), json!(false));
        o.insert("inFlight".into(), json!(false));
        return view;
    }
    let empty = Map::new();
    let live = raw
        .get("_live")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let created_ms = o
        .get("createdAt")
        .and_then(Value::as_str)
        .and_then(parse_date_ms);
    let started = n_or(live.get("started_at").or(raw.get("started_at")))
        .or(created_ms.map(|m| m as f64))
        .unwrap_or(now as f64);
    let nn = |v: Option<&Value>| v.filter(|v| !v.is_null()).cloned();
    let vm_id = nn(live.get("vm_id"))
        .or_else(|| nn(o.get("vmId")))
        .unwrap_or(Value::Null);
    let account_id = nn(live.get("account_id"))
        .or_else(|| nn(o.get("accountId")))
        .unwrap_or(Value::Null);
    let sv = logview::resolve_log_slot_view(Some(&vm_id), Some(&account_id), names);
    let vm_name_hit = vm_id
        .as_str()
        .filter(|s| !s.is_empty())
        .and_then(|v| names.vms.get(v))
        .filter(|n| !n.is_empty())
        .cloned();
    let resolved = vm_name_hit
        .or_else(|| {
            sv.vm_name
                .as_str()
                .filter(|n| !n.is_empty() && Some(*n) != sv.vm_code.as_str())
                .map(str::to_owned)
        })
        .or_else(|| {
            sv.vm_email
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| {
            sv.vm_code
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| {
            account_id
                .as_str()
                .filter(|s| !s.is_empty())
                .and_then(|a| names.accounts.get(a))
                .filter(|n| !n.is_empty())
                .cloned()
        });
    let raw_ap = live
        .get("active_provider")
        .filter(|v| !v.is_null())
        .map(|v| js_trim(&to_js_string(v)).to_owned())
        .unwrap_or_default();
    let generic = !raw_ap.is_empty()
        && (GENERIC_LIVE_PROVIDERS.contains(&raw_ap.to_lowercase().as_str())
            || logview::is_gemini_raw_id(&raw_ap)
            || sv.vm_code.as_str() == Some(raw_ap.as_str()));
    let active = if !raw_ap.is_empty() && !generic {
        Some(raw_ap.clone())
    } else {
        resolved.or_else(|| (!raw_ap.is_empty()).then(|| raw_ap.clone()))
    };
    let attempt = num(nn(live.get("attempt_count"))
        .or_else(|| nn(o.get("attemptCount")))
        .as_ref()
        .or(Some(&json!(0))));
    let ttft = nullable_num(
        nn(live.get("ttft_ms"))
            .or_else(|| nn(o.get("ttftMs")))
            .as_ref(),
    );
    let phase = live
        .get("phase")
        .filter(|v| truthy(v))
        .or_else(|| raw.get("phase").filter(|v| truthy(v)))
        .map(to_js_string)
        .unwrap_or_else(|| "routing".into());
    o.insert("statusCode".into(), Value::Null);
    o.insert(
        "durationMs".into(),
        vm2_store::jscompat_local::number_value(((now as f64) - started).max(0.0)),
    );
    o.insert(
        "attemptCount".into(),
        vm2_store::jscompat_local::number_value(attempt),
    );
    o.insert("ttftMs".into(), ttft.clone());
    o.insert("vmId".into(), vm_id.clone());
    o.insert("vmName".into(), sv.vm_name);
    o.insert("vmCode".into(), sv.vm_code);
    o.insert("vmEmail".into(), sv.vm_email);
    o.insert("vmDisplayName".into(), sv.vm_display_name);
    o.insert("accountId".into(), account_id.clone());
    o.insert("providerName".into(), sv.provider_name);
    o.insert("in_flight".into(), json!(true));
    o.insert("inFlight".into(), json!(true));
    o.insert(
        "_live".into(),
        json!({
            "phase": phase,
            "attempt_count": vm2_store::jscompat_local::number_value(attempt),
            "started_at": vm2_store::jscompat_local::number_value(started),
            "ttft_ms": ttft,
            "vm_id": vm_id,
            "account_id": account_id,
            "active_provider": active,
        }),
    );
    view
}

/// Keep only sort keys in the cursor snapshot. Recheck visibility and fetch current
/// data on every page, including rows whose DB id and completion time have changed.
pub(crate) type PageKeys = std::collections::BTreeMap<String, (String, bool, String)>;
const SNAPSHOT_TTL: std::time::Duration = std::time::Duration::from_secs(900);

pub(crate) fn cursor_expired() -> vm2_store::StoreError {
    vm2_store::StoreError::Rejected {
        code: "cursor_expired",
        message: "日志游标已过期，请刷新列表".into(),
    }
}

pub(crate) fn resume_page(
    d: &UsageDeps,
    filters: &mut Filters,
) -> vm2_store::Result<Option<PageKeys>> {
    let Some((token, id)) = filters
        .get("cursor_id")
        .and_then(Value::as_str)
        .and_then(|id| id.strip_prefix("~page:"))
        .and_then(|id| id.split_once(':'))
    else {
        return Ok(None);
    };
    let keys = d
        .store
        .cache()
        .gateway()
        .get_l1(&format!("log-page:{token}"))
        .ok_or_else(cursor_expired)?;
    filters.insert("cursor_id".into(), json!(id));
    Ok(Some(keys))
}

pub(crate) fn page_key<'a>(row: &'a Value, keys: &'a PageKeys) -> (&'a str, bool, &'a str) {
    if let Some((at, live, id)) = row
        .get("request_id")
        .or_else(|| row.get("requestId"))
        .and_then(Value::as_str)
        .and_then(|req| keys.get(req))
    {
        return (at, *live, id);
    }
    let at = row
        .get("created_at")
        .or_else(|| row.get("createdAt"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let id = row.get("id").and_then(Value::as_str).unwrap_or_default();
    (at, row.get("in_flight").is_some_and(truthy), id)
}

pub(crate) fn in_page(
    key: (&str, bool, &str),
    filters: &Filters,
    scanned: Option<&Cursor>,
) -> bool {
    if let (Some(at), Some(id)) = (
        filters.get("cursor_created_at").and_then(Value::as_str),
        filters.get("cursor_id").and_then(Value::as_str),
    ) {
        let live = id.strip_prefix(INFLIGHT_CURSOR);
        if !at.is_empty() && !id.is_empty() && key >= (at, live.is_some(), live.unwrap_or(id)) {
            return false;
        }
    }
    // Never advance past unscanned history when read-time filtering hits SCAN_CAP.
    scanned.is_none_or(|c| {
        key >= (
            c.created_at.as_str().unwrap_or_default(),
            false,
            c.id.as_str().unwrap_or_default(),
        )
    })
}

pub(crate) fn merge_page(
    d: &UsageDeps,
    mut logs: Vec<Value>,
    keys: &PageKeys,
    limit: usize,
    mut next_cursor: Value,
    mut has_more: bool,
) -> vm2_store::Result<Value> {
    use sha2::{Digest, Sha256};
    logs.sort_by(|a, b| page_key(b, keys).cmp(&page_key(a, keys)));
    if logs.len() > limit {
        logs.truncate(limit);
        has_more = true;
        if let Some(last) = logs.last() {
            let (at, flight, id) = page_key(last, keys);
            let id = if flight {
                format!("{INFLIGHT_CURSOR}{id}")
            } else {
                id.to_owned()
            };
            next_cursor = json!({"createdAt": at, "id": id});
        }
    }
    if let (Some(at), Some(id)) = (
        next_cursor["createdAt"].as_str(),
        next_cursor["id"].as_str(),
    ) {
        // Once history is strictly older than every pinned start, the normal keyset suffices.
        if keys.values().any(|key| key.0.as_str() <= at) {
            let token = hex::encode(Sha256::digest(serde_json::to_vec(keys)?));
            d.store
                .cache()
                .gateway()
                .set_l1(format!("log-page:{token}"), keys, SNAPSHOT_TTL);
            next_cursor["id"] = json!(format!("~page:{token}:{id}"));
        }
    }
    Ok(json!({ "logs": logs, "nextCursor": next_cursor, "hasMore": has_more }))
}

/// `conversationKeyOf(entry)`.
fn conversation_key_of(e: &Value) -> Option<String> {
    if let Value::String(s) = logview::client_session_id_of(e.get("session_id")) {
        return Some(s);
    }
    let out = e
        .get("outbound_session_id")
        .filter(|v| !v.is_null())
        .map(|v| js_trim(&to_js_string(v)).to_owned())
        .unwrap_or_default();
    if !out.is_empty() {
        return Some(out);
    }
    logview::client_session_id_of(e.get("session_key"))
        .as_str()
        .map(str::to_owned)
}

/// Live overlay of `activeSessionsAsync` on the cached base.
pub async fn overlay_active_sessions(
    d: &UsageDeps,
    base: &Value,
    mins: i64,
    n: i64,
    owner: Option<&str>,
    now: i64,
) -> Value {
    let sessions: Vec<Value> = base
        .get("sessions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let owner = owner.map(js_trim).filter(|o| !o.is_empty());
    let keys: Vec<String> = {
        let mut v = Vec::new();
        for s in &sessions {
            for k in ["sessionId", "clientSessionId"] {
                if let Some(x) = s.get(k).filter(|x| truthy(x)).map(to_js_string) {
                    if !v.contains(&x) {
                        v.push(x);
                    }
                }
            }
        }
        v
    };
    let conc = if owner.is_none() && !keys.is_empty() {
        d.live.session_counts(&keys)
    } else {
        HashMap::new()
    };
    let raw_live = d
        .live
        .list_live_and_recent((n * 4).clamp(200, 500) as usize, false, now);
    let owner_keys: HashSet<String> = match owner {
        Some(o) if !raw_live.is_empty() => crate::handlers::usage_logs::owner_key_ids(d, o)
            .await
            .into_iter()
            .collect(),
        _ => HashSet::new(),
    };
    let cutoff = now - mins * 60_000;
    let started_of = |e: &Value| -> i64 {
        n_or(
            e.get("_live")
                .and_then(|l| l.get("started_at"))
                .or(e.get("started_at")),
        )
        .map(|v| v as i64)
        .or_else(|| {
            e.get("created_at")
                .and_then(Value::as_str)
                .and_then(parse_date_ms)
                .filter(|m| *m != 0)
        })
        .unwrap_or(now)
    };
    let mut by_session: IndexMap<String, Vec<Value>> = IndexMap::new();
    for e in raw_live {
        if e.get("in_flight") != Some(&Value::Bool(true))
            || !entry_belongs_to_owner(&e, owner, &owner_keys)
        {
            continue;
        }
        let Some(sid) = conversation_key_of(&e) else {
            continue;
        };
        if started_of(&e) < cutoff {
            continue;
        }
        by_session.entry(sid).or_default().push(e);
    }
    let mut existing: HashSet<String> = HashSet::new();
    let mut overlaid: Vec<Value> = Vec::new();
    for s in sessions {
        let sid = s.get("sessionId").map(to_js_string).unwrap_or_default();
        let csid = s
            .get("clientSessionId")
            .filter(|v| truthy(v))
            .map(to_js_string);
        existing.insert(sid.clone());
        if let Some(c) = &csid {
            existing.insert(c.clone());
        }
        let group = by_session
            .get(&sid)
            .or_else(|| csid.as_ref().and_then(|c| by_session.get(c)))
            .cloned()
            .unwrap_or_default();
        let live_count = if owner.is_some() {
            group.len() as i64
        } else {
            let a = conc.get(&sid).copied().unwrap_or(0);
            let b = csid
                .as_ref()
                .and_then(|c| conc.get(c))
                .copied()
                .unwrap_or(0);
            a.max(b).max(group.len() as i64)
        };
        let mut last = s.get("lastAt").cloned().unwrap_or(Value::Null);
        for e in &group {
            let ms = started_of(e);
            if ms > 0 {
                let iso = iso_from_ms(ms);
                let newer = match last.as_str() {
                    Some(l) if !l.is_empty() => iso.as_str() > l,
                    _ => true,
                };
                if newer {
                    last = json!(iso);
                }
            }
        }
        let mut o = s.as_object().cloned().unwrap_or_default();
        o.insert("lastAt".into(), last);
        o.insert("in_progress".into(), json!(live_count > 0));
        o.insert("inProgress".into(), json!(live_count > 0));
        o.insert("inflight_count".into(), json!(live_count));
        o.insert("inflightCount".into(), json!(live_count));
        overlaid.push(Value::Object(o));
    }
    let live_only: Vec<(String, Vec<Value>)> = by_session
        .into_iter()
        .filter(|(sid, _)| !existing.contains(sid))
        .collect();
    let mut added = 0;
    if !live_only.is_empty() {
        let flat: Vec<&Value> = live_only.iter().flat_map(|(_, g)| g.iter()).collect();
        let pick = |e: &Value, a: &str, b: &str| -> Option<Value> {
            e.get("_live")
                .and_then(|l| l.get(a))
                .filter(|v| !v.is_null())
                .cloned()
                .or_else(|| e.get(b).filter(|v| !v.is_null()).cloned())
        };
        let ids = logview::NameIds {
            user_ids: logview::uniq_ids(flat.iter().map(|e| e.get("user_id"))),
            key_ids: logview::uniq_ids(flat.iter().map(|e| e.get("api_key_id"))),
            vm_ids: logview::uniq_ids(
                flat.iter()
                    .map(|e| pick(e, "vm_id", "vm_id"))
                    .collect::<Vec<_>>()
                    .iter()
                    .map(|v| v.as_ref()),
            ),
            account_ids: logview::uniq_ids(
                flat.iter()
                    .map(|e| {
                        pick(e, "account_id", "final_account_id")
                            .or_else(|| e.get("account_id").cloned())
                    })
                    .collect::<Vec<_>>()
                    .iter()
                    .map(|v| v.as_ref()),
            ),
        };
        let names = logview::lookup_names(&d.store, &ids)
            .await
            .unwrap_or_default();
        for (sid, group) in live_only {
            let (mut earliest, mut latest) = (i64::MAX, 0i64);
            let mut newest = &group[0];
            for e in &group {
                let ms = started_of(e);
                earliest = earliest.min(ms);
                if ms >= latest {
                    latest = ms;
                    newest = e;
                }
            }
            let vm_id = pick(newest, "vm_id", "vm_id").unwrap_or(Value::Null);
            let acc = pick(newest, "account_id", "final_account_id")
                .or_else(|| newest.get("account_id").filter(|v| !v.is_null()).cloned())
                .unwrap_or(Value::Null);
            let sv = logview::resolve_log_slot_view(Some(&vm_id), Some(&acc), &names);
            let name_of = |k: &str, m: &HashMap<String, String>| {
                newest
                    .get(k)
                    .filter(|v| truthy(v))
                    .and_then(|v| m.get(&to_js_string(v)))
                    .map(|s| json!(s))
                    .unwrap_or(Value::Null)
            };
            let count = group.len();
            let last_ms = if latest > 0 { latest } else { now };
            added += 1;
            overlaid.push(json!({
                "sessionId": sid,
                "oneOff": false,
                "clientSessionId": logview::client_session_id_of(newest.get("session_id")),
                "userName": name_of("user_id", &names.users),
                "keyName": name_of("api_key_id", &names.keys),
                "providerName": sv.provider_name,
                "vmId": vm_id,
                "vmName": sv.vm_name,
                "vmCode": sv.vm_code,
                "vmEmail": sv.vm_email,
                "vmDisplayName": sv.vm_display_name,
                "model": newest.get("model").filter(|v| !v.is_null()).or(newest.get("requested_model")).cloned().unwrap_or(Value::Null),
                "firstAt": iso_from_ms(if earliest == i64::MAX { now } else { earliest }),
                "lastAt": iso_from_ms(last_ms),
                "requests": count,
                "lastStatus": null,
                "lastDurationMs": (now - last_ms).max(0),
                "totalTokens": 0,
                "totalCost": 0,
                "in_progress": true,
                "inProgress": true,
                "inflight_count": count,
                "inflightCount": count,
            }));
        }
    }
    overlaid.sort_by(|a, b| {
        let p = |v: &Value| v.get("in_progress").is_some_and(truthy) as u8;
        p(b).cmp(&p(a)).then_with(|| {
            let l = |v: &Value| v.get("lastAt").map(to_js_string).unwrap_or_default();
            crate::handlers::usage_logs::locale_compare(&l(b), &l(a))
        })
    });
    overlaid.truncate(n.max(0) as usize);
    json!({
        "minutes": base.get("minutes").cloned().unwrap_or(json!(mins)),
        "total": vm2_store::jscompat_local::number_value(num(base.get("total")) + added as f64),
        "oneOffTotal": vm2_store::jscompat_local::number_value(num(base.get("oneOffTotal"))),
        "sessions": overlaid,
    })
}

/// `loadInflight()` of `overviewAsync`.
pub async fn inflight_count(d: &UsageDeps, owner: Option<&str>, now: i64) -> usize {
    let owner = owner.map(js_trim).filter(|o| !o.is_empty());
    let Some(owner) = owner else {
        return d.live.inflight_count(now);
    };
    let entries = d.live.list_live_and_recent(500, false, now);
    if entries.is_empty() {
        return 0;
    }
    let keys: HashSet<String> = crate::handlers::usage_logs::owner_key_ids(d, owner)
        .await
        .into_iter()
        .collect();
    entries
        .iter()
        .filter(|e| {
            e.get("in_flight") == Some(&Value::Bool(true))
                && entry_belongs_to_owner(e, Some(owner), &keys)
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_only_filter_ignores_verified_and_legacy_short_circuits() {
        let mut fl = Map::new();
        fl.insert("failed_only".into(), Value::Bool(true));
        let owner_keys = HashSet::new();
        let now = 1_700_000_000_000i64;

        for ok_state in ec::OK_FINAL_STATES {
            let entry = json!({
                "request_id": format!("req-{ok_state}"),
                "status": 200,
                "final_state": ok_state,
                "created_at": now,
            });
            assert!(
                match_and_normalize(&entry, &fl, &[], now, &owner_keys).is_none(),
                "200 row with final_state={ok_state} must not match failed_only"
            );
        }

        for fail_state in ["rejected", "incomplete", "exhausted"] {
            let entry = json!({
                "request_id": format!("req-{fail_state}"),
                "status": 200,
                "final_state": fail_state,
                "created_at": now,
            });
            assert!(
                match_and_normalize(&entry, &fl, &[], now, &owner_keys).is_some(),
                "200 row with final_state={fail_state} must match failed_only"
            );
        }
    }

    #[test]
    fn p2_1_live_inflight_q_wildcard_matches_sql_like_semantics() {
        let owner_keys = HashSet::new();
        let now = 1_700_000_000_000i64;
        let entry_a = json!({
            "request_id": "req-live-like-1",
            "in_flight": true,
            "path": "/v1/messages",
            "created_at": now,
        });
        let entry_b = json!({
            "request_id": "req-live-like-2",
            "in_flight": true,
            "path": "/v1/axb/messages",
            "created_at": now,
        });

        // q=% is a PostgreSQL LIKE wildcard (`%%%`) matching all non-empty paths/request_ids,
        // matching both PG SQL and SSE Built::matches_row.
        let mut fl_pct = Map::new();
        fl_pct.insert("q".into(), json!("%"));
        assert!(
            match_and_normalize(&entry_a, &fl_pct, &[], now, &owner_keys).is_some(),
            "in-flight entry_a must match q=% via PG LIKE semantics"
        );
        assert!(
            match_and_normalize(&entry_b, &fl_pct, &[], now, &owner_keys).is_some(),
            "in-flight entry_b must match q=% via PG LIKE semantics"
        );

        // q=a_b matches /v1/axb/messages via LIKE `_` single-char wildcard, not /v1/messages.
        let mut fl_under = Map::new();
        fl_under.insert("q".into(), json!("a_b"));
        assert!(
            match_and_normalize(&entry_a, &fl_under, &[], now, &owner_keys).is_none(),
            "entry_a must not match q=a_b"
        );
        assert!(
            match_and_normalize(&entry_b, &fl_under, &[], now, &owner_keys).is_some(),
            "entry_b must match q=a_b via PG LIKE `_` wildcard"
        );

        // Escaped `\%` matches literal `%` only.
        let mut fl_esc = Map::new();
        fl_esc.insert("q".into(), json!(r"\%"));
        assert!(
            match_and_normalize(&entry_a, &fl_esc, &[], now, &owner_keys).is_none(),
            "escaped \\% must NOT match path without literal %"
        );
    }

    #[test]
    fn gateway_inflight_counts_sessions_dedups_and_suppresses_recent() {
        let live = LiveLogs::new();
        let now = vm2_store::time::system_now_ms();
        let gw_rows = std::sync::Arc::new(parking_lot::Mutex::new(vec![
            json!({
                "request_id": "gw-1",
                "in_flight": true,
                "started_at": now - 500,
                "session_id": "sess-a"
            }),
            json!({
                "request_id": "gw-2",
                "in_flight": true,
                "started_at": now - 500,
                "session_id": "sess-a"
            }),
            json!({
                "request_id": "gw-dup",
                "in_flight": true,
                "started_at": now - 400,
                "session_id": "sess-b"
            }),
        ]));
        let gw_reader = std::sync::Arc::clone(&gw_rows);
        live.gateway_inflight
            .get_or_init(|| Box::new(move || gw_reader.lock().clone()));

        let mut local = Map::new();
        local.insert("session_id".into(), json!("sess-b"));
        live.start("gw-dup", local, now - 400);

        // gw-dup must not double-count, and sess-a must include gw-1 + gw-2.
        assert_eq!(live.inflight_count(now), 3);
        let counts = live.session_counts(&["sess-a".into(), "sess-b".into()]);
        assert_eq!(counts.get("sess-a").copied(), Some(2));
        assert_eq!(counts.get("sess-b").copied(), Some(1));

        // Deterministic tie-breaking on equal started_at (gw-2 before gw-1).
        let listed = live.list_live_and_recent(10, false, now);
        let ids: Vec<&str> = listed
            .iter()
            .filter_map(|v| v.get("request_id").and_then(Value::as_str))
            .collect();
        assert_eq!(ids, vec!["gw-dup", "gw-2", "gw-1"]);

        // Once gw-1 is recorded in recent, it is suppressed from inflight counts/lists.
        let mut summary = Map::new();
        summary.insert("request_id".into(), json!("gw-1"));
        summary.insert("status".into(), json!(200));
        live.finish("gw-1", Some(&summary), now);
        assert_eq!(live.inflight_count(now), 2);
        let counts_after = live.session_counts(&["sess-a".into(), "sess-b".into()]);
        assert_eq!(counts_after.get("sess-a").copied(), Some(1));
        assert_eq!(counts_after.get("sess-b").copied(), Some(1));
        let listed_no_recent = live.list_live_and_recent(10, false, now);
        assert!(
            !listed_no_recent
                .iter()
                .any(|v| v.get("request_id") == Some(&json!("gw-1")))
        );
    }

    #[test]
    fn r8_p1_upsert_inflight_recent_check_is_o1_and_preserves_refcount_semantics() {
        let live = LiveLogs::new();
        let t0 = 1_700_000_000_000i64;

        let make_inflight = |phase: &str| {
            let mut m = Map::new();
            m.insert("phase".into(), json!(phase));
            m.insert("started_at".into(), json!(t0));
            m
        };
        let make_summary = |id: &str, completed_at: i64| {
            let mut m = Map::new();
            m.insert("request_id".into(), json!(id));
            m.insert("status".into(), json!(200));
            m.insert("completed_at".into(), json!(completed_at));
            m
        };

        // 1. Baseline at 0 recent entries.
        let _ = live.take_recent_lookup_steps();
        assert!(
            live.upsert_inflight("req-probe-0", make_inflight("routing"), t0)
                .is_some()
        );
        let steps_at_0 = live.take_recent_lookup_steps();
        assert!(
            steps_at_0 <= 1,
            "expected O(1) recent lookup at 0 recent entries, got {steps_at_0} steps"
        );

        // 2. Populate 1,500 distinct recent entries and verify upsert lookup stays O(1).
        for i in 0..1_500usize {
            let id = format!("req-recent-{i:04}");
            live.finish(&id, Some(&make_summary(&id, t0)), t0);
        }
        let _ = live.take_recent_lookup_steps();
        assert!(
            live.upsert_inflight("req-probe-1500", make_inflight("routing"), t0)
                .is_some()
        );
        let steps_at_1500 = live.take_recent_lookup_steps();
        assert!(
            steps_at_1500 <= 1,
            "upsert_inflight recent membership check must be O(1) independent of recent size (got {steps_at_1500} steps at 1500 recent entries)"
        );

        // 3. Late heartbeat for an already-finished ID in recent MUST NOT resurrect it.
        assert!(
            live.upsert_inflight("req-recent-0042", make_inflight("streaming"), t0 + 100)
                .is_none(),
            "late heartbeat must not resurrect a finished ID present in recent"
        );

        // 4. Duplicate IDs in recent: first copy expires by TTL while second copy is still alive ->
        //    refcount decrements from 2 to 1 and ID remains blocked until second copy expires.
        live.clear();
        live.finish("req-dup", Some(&make_summary("req-dup", t0)), t0);
        live.finish(
            "req-dup",
            Some(&make_summary("req-dup", t0 + 5_000)),
            t0 + 5_000,
        );
        assert_eq!(live.recent_len(), 2);
        assert_eq!(live.recent_distinct_count(), 1);
        assert_eq!(live.recent_refcount("req-dup"), 2);
        // At t0 + RECENT_TTL_MS + 1, first copy expires, second copy (t0 + 5_000) is still valid.
        assert!(
            live.upsert_inflight(
                "req-dup",
                make_inflight("streaming"),
                t0 + RECENT_TTL_MS + 1
            )
            .is_none(),
            "second recent copy must keep req-dup blocked after first copy expires"
        );
        assert_eq!(live.recent_len(), 1);
        assert_eq!(live.recent_distinct_count(), 1);
        assert_eq!(live.recent_refcount("req-dup"), 1);
        // Once second copy expires too, req-dup is no longer blocked and recent index is empty.
        assert!(
            live.upsert_inflight(
                "req-dup",
                make_inflight("routing"),
                t0 + 5_000 + RECENT_TTL_MS + 1
            )
            .is_some(),
            "once all recent copies expire, new upsert must succeed"
        );
        assert_eq!(live.recent_len(), 0);
        assert_eq!(live.recent_distinct_count(), 0);
        assert_eq!(live.recent_refcount("req-dup"), 0);

        // 5. Capacity eviction (> RECENT_MAX): evicted ID is removed without leaking.
        live.clear();
        for i in 0..=RECENT_MAX {
            let id = format!("req-cap-{i:04}");
            live.finish(&id, Some(&make_summary(&id, t0)), t0);
        }
        assert_eq!(live.recent_len(), RECENT_MAX);
        assert_eq!(live.recent_distinct_count(), RECENT_MAX);
        assert_eq!(live.recent_refcount("req-cap-0000"), 0);
        assert_eq!(live.recent_refcount("req-cap-0001"), 1);
        // req-cap-0000 was evicted by capacity, while req-cap-0001..=2000 remain.
        assert!(
            live.upsert_inflight("req-cap-0000", make_inflight("routing"), t0)
                .is_some(),
            "capacity-evicted ID must be removed from recent index"
        );
        assert!(
            live.upsert_inflight("req-cap-0001", make_inflight("streaming"), t0)
                .is_none(),
            "non-evicted ID must still be blocked by recent index"
        );
    }
}
