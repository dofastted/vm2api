//! Stream sources the SSE endpoints consume. The framework owns transport, tenant filtering,
//! resumption and handover; the slot/scheduler packages publish into these hubs.
//!
//! * [`PoolStreamHub`] ([`pool`]) feeds `GET /api/panel/pool/stream` (`pool-seat-stream.mjs`):
//!   `seats` and `proxy` frames; tenants see only their own slots (`scopeByVisible`), admin/super
//!   see all.
//! * [`SchedulerEventHub`] feeds `GET /api/panel/scheduler/events`
//!   (`scheduler-pools-routes.mjs:2353-2470`): `?after=` / `Last-Event-ID` resume, `?pool_id=`
//!   filter, strict field whitelist, `: connected` preamble, `: keep-alive` heartbeat.

pub mod pool;

pub use pool::{
    NoPoolSource, PoolHubTiming, PoolSeatSource, PoolStreamHub, PoolSubscription, TenantView,
    ViewerPolicyDecision,
};

use crate::sse::{EventHub, HubEvent, SseFrame};
use serde_json::{Map, Value, json};
use std::collections::HashSet;

/// A `seats` snapshot (`scheduler.seatSnapshot(liveSnap)`), already JSON.
#[derive(Clone, Debug, Default)]
pub struct SeatSnapshot {
    pub seats: Map<String, Value>,
    pub codex_seats: Map<String, Value>,
    pub gemini_seats: Option<Map<String, Value>>,
    pub main_pools: Option<Value>,
    pub global_queue_depth: f64,
    pub claude_queue_depth: Option<f64>,
    pub queue_max: f64,
}

impl SeatSnapshot {
    /// From the JS object shape (numbers or absent; `main_pools` kept when truthy).
    pub fn from_value(v: &Value) -> Self {
        let obj = |k: &str| {
            v.get(k)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default()
        };
        let number = |k: &str| v.get(k).and_then(Value::as_f64);
        let truthy = |x: &Value| match x {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
            Value::String(s) => !s.is_empty(),
            _ => true,
        };
        Self {
            seats: obj("seats"),
            codex_seats: obj("codex_seats"),
            gemini_seats: v.get("gemini_seats").and_then(Value::as_object).cloned(),
            main_pools: v.get("main_pools").filter(|x| truthy(x)).cloned(),
            global_queue_depth: number("global_queue_depth").unwrap_or(0.0),
            claude_queue_depth: v
                .get("claude_queue_depth")
                .filter(|x| !x.is_null())
                .map(|x| x.as_f64().unwrap_or(0.0)),
            queue_max: number("queue_max").unwrap_or(0.0),
        }
    }
}

/// A JS number as `JSON.stringify` prints it (integers without `.0`, `-0` as `0`).
fn num(v: f64) -> Value {
    if v.fract() == 0.0 && v.is_finite() && v.abs() < 9.007_199_254_740_992e15 {
        json!(v as i64)
    } else if v.is_finite() {
        json!(v)
    } else {
        Value::Null
    }
}

/// `buildSeatFrame(snap, visible, ts)`.
pub fn build_seat_frame(snap: &SeatSnapshot, visible: Option<&HashSet<String>>, ts: i64) -> Value {
    let mut m = Map::new();
    m.insert(
        "seats".into(),
        Value::Object(crate::sse::scope_by_visible(&snap.seats, visible)),
    );
    m.insert(
        "codex_seats".into(),
        Value::Object(crate::sse::scope_by_visible(&snap.codex_seats, visible)),
    );
    if let (Some(gemini), None) = (&snap.gemini_seats, visible) {
        m.insert("gemini_seats".into(), Value::Object(gemini.clone()));
    }
    if let (Some(main), None) = (&snap.main_pools, visible) {
        m.insert("main_pools".into(), main.clone());
    }
    m.insert("global_queue_depth".into(), num(snap.global_queue_depth));
    if let (Some(depth), None) = (snap.claude_queue_depth, visible) {
        m.insert("claude_queue_depth".into(), num(depth));
    }
    m.insert("queue_max".into(), num(snap.queue_max));
    m.insert("ts".into(), json!(ts));
    Value::Object(m)
}

/// Visible slot ids for a tenant (`listVisibleVmIds` for role `user`). Synchronous on purpose:
/// it is re-evaluated per broadcast through the 5-second [`VisibleSetCache`], like Node, and the
/// slot registry it reads is in memory.
pub trait VisibleSlots: Send + Sync {
    fn visible_vm_ids(&self, owner_user_id: Option<&str>) -> HashSet<String>;
}

/// Default: tenants see nothing.
pub struct NoVisibleSlots;

impl VisibleSlots for NoVisibleSlots {
    fn visible_vm_ids(&self, _owner: Option<&str>) -> HashSet<String> {
        HashSet::new()
    }
}

/// A scheduler event (`frame.data` from the scheduler event stream).
#[derive(Clone, Debug, Default)]
pub struct SchedulerEvent {
    pub kind: String,
    pub ts_ms: Option<i64>,
    pub pool_id: Option<String>,
    pub node_key: Option<String>,
    pub request_id: Option<String>,
    pub detail: Option<String>,
    pub code: Option<String>,
    pub message: Option<String>,
}

/// Shared hub for `/api/panel/scheduler/events` (512-event ring like scheduler-core).
pub struct SchedulerEventHub {
    pub hub: EventHub<SchedulerEvent>,
}

impl SchedulerEventHub {
    pub fn new(epoch: impl Into<String>) -> Self {
        Self {
            hub: EventHub::new(epoch, 512),
        }
    }
}

/// What Node forwards when the scheduler reports a lagging subscriber (scheduler-daemon router.rs:528
/// emits `event: snapshot_required`, which the panel proxy re-sanitizes without a cursor).
pub fn scheduler_lag_frame(now: i64) -> SseFrame {
    let data = json!({
        "cursor": null, "epoch": null, "seq": null, "ts": now, "ts_ms": now,
        "kind": "snapshot_required", "type": "snapshot_required", "event_type": "snapshot_required",
        "code": "snapshot_required", "message": "event stream lagged",
    });
    SseFrame::Event {
        id: None,
        event: Some("snapshot_required".to_owned()),
        data: data.to_string(),
    }
}

/// `JSON.stringify(String(s).slice(0, n))`: UTF-16 cut, and a surrogate pair split by the cut
/// leaves a lone high surrogate that `JSON.stringify` escapes as `\udXXX`.
pub fn js_json_slice(s: &str, n: usize) -> String {
    let mut units = 0usize;
    for (idx, ch) in s.char_indices() {
        let w = ch.len_utf16();
        if units + w > n {
            let mut out = Value::String(s[..idx].to_owned()).to_string();
            if units < n {
                // Two-unit char with one unit left: keep its high surrogate.
                let hi = 0xD800 + ((ch as u32 - 0x1_0000) >> 10);
                out.insert_str(out.len() - 1, &format!("\\u{hi:04x}"));
            }
            return out;
        }
        units += w;
    }
    Value::String(s.to_owned()).to_string()
}

/// `?after=` / `Last-Event-ID` and `?pool_id=` of `GET /api/panel/scheduler/events`
/// (`scheduler-pools-routes.mjs:2361-2362`): `String(get('after') || header || '').trim() || undefined`
/// (a present-but-blank `after` still shadows the header only when it is non-empty before trimming)
/// and `String(get('pool_id') || '').trim() || null`. `search` is `url.search` without `?`.
pub fn scheduler_events_params(
    search: &str,
    last_event_id: &str,
) -> (Option<String>, Option<String>) {
    let raw_param = |name: &str| {
        url::form_urlencoded::parse(search.as_bytes())
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.into_owned())
    };
    let after = {
        let raw = raw_param("after")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| last_event_id.to_owned());
        let t = crate::jscompat_local::js_trim(&raw);
        (!t.is_empty()).then(|| t.to_owned())
    };
    let pool = raw_param("pool_id")
        .map(|v| crate::jscompat_local::js_trim(&v).to_owned())
        .filter(|v| !v.is_empty());
    (after, pool)
}

/// The sanitized frame (`scheduler-pools-routes.mjs:2428-2456`); `None` when filtered by
/// `pool_id` (an empty `pool_id` is falsy in Node and never filtered).
pub fn render_scheduler_event(
    ev: &HubEvent<SchedulerEvent>,
    pool_filter: Option<&str>,
    now: i64,
) -> Option<SseFrame> {
    let raw = &ev.payload;
    if let (Some(filter), Some(pool)) = (pool_filter, raw.pool_id.as_deref()) {
        if !pool.is_empty() && pool != filter {
            return None;
        }
    }
    let kind = if raw.kind.is_empty() {
        "event".to_owned()
    } else {
        raw.kind.clone()
    };
    let ts = raw.ts_ms.unwrap_or(now);
    let q = |v: &str| Value::String(v.to_owned()).to_string();
    let mut fields: Vec<(&str, String)> = vec![
        ("cursor", q(&ev.cursor)),
        ("epoch", q(&ev.epoch)),
        ("seq", ev.seq.to_string()),
        ("ts", ts.to_string()),
        ("ts_ms", ts.to_string()),
        ("kind", q(&kind)),
        ("type", q(&kind)),
        ("event_type", q(&kind)),
    ];
    if let Some(v) = &raw.pool_id {
        fields.push(("pool_id", q(v)));
    }
    if let Some(v) = &raw.node_key {
        fields.push(("node_key", q(v)));
    }
    if let Some(v) = &raw.request_id {
        fields.push(("request_id", q(v)));
    }
    if let Some(v) = &raw.detail {
        fields.push(("detail", js_json_slice(v, 256)));
    }
    if let Some(v) = &raw.code {
        fields.push(("code", q(v)));
    }
    if let Some(v) = &raw.message {
        fields.push(("message", js_json_slice(v, 256)));
    }
    let mut data = String::with_capacity(256);
    data.push('{');
    for (i, (k, v)) in fields.iter().enumerate() {
        if i > 0 {
            data.push(',');
        }
        data.push('"');
        data.push_str(k);
        data.push_str("\":");
        data.push_str(v);
    }
    data.push('}');
    Some(SseFrame::Event {
        id: Some(ev.cursor.clone()),
        event: Some(kind),
        data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_seat_frame_exposes_gemini_seats_to_admin_and_hides_from_tenant() {
        let raw = json!({
            "seats": {
                "vm-a": { "seats_used": 1, "seats_max": 2 },
                "vm-b": { "seats_used": 0, "seats_max": 2 }
            },
            "codex_seats": {
                "codex-a": { "seats_used": 1, "seats_max": 4 }
            },
            "gemini_seats": {
                "gemini-001": {
                    "seats_used": 2,
                    "seats_max": 20,
                    "inflight": 2,
                    "sessions": [],
                    "main_pool": "google",
                    "restrict_reasons": []
                }
            },
            "global_queue_depth": 1,
            "claude_queue_depth": 1,
            "queue_max": 50
        });
        let snap = SeatSnapshot::from_value(&raw);

        let admin_frame = build_seat_frame(&snap, None, 12345);
        assert_eq!(admin_frame["gemini_seats"], raw["gemini_seats"]);
        assert_eq!(admin_frame["claude_queue_depth"], json!(1));
        assert!(admin_frame["seats"].get("vm-a").is_some());
        assert!(admin_frame["seats"].get("vm-b").is_some());

        let visible: HashSet<String> = ["vm-a".to_owned(), "gemini-001".to_owned()]
            .into_iter()
            .collect();
        let tenant_frame = build_seat_frame(&snap, Some(&visible), 12345);
        assert!(tenant_frame.get("gemini_seats").is_none());
        assert!(tenant_frame.get("claude_queue_depth").is_none());
        assert!(tenant_frame["seats"].get("vm-a").is_some());
        assert!(tenant_frame["seats"].get("vm-b").is_none());
        assert!(tenant_frame["codex_seats"].get("codex-a").is_none());
    }
}
