//! In-stream Codex rate-limit frames (#4496).
//!
//! WebSocket turns carry no per-turn HTTP response headers: the direct WS transport only has the
//! handshake headers of a possibly reused socket, and `kin-codex-kernel` returns its opening
//! headers on the first turn of a connection only. Upstream instead reports the account windows
//! in the event stream (`{"type":"codex.rate_limits","rate_limits":{"primary":{..}}}`, the shape
//! parsed by codex-rs `parse_rate_limit_event`), which the kernel forwards verbatim as
//! `event: response` SSE frames.
//!
//! [`CodexRateLimitTap`] observes the raw upstream bytes without altering them, parses those
//! frames, merges them per turn, and hands the merged reading to a callback as synthesized
//! `x-codex-*` headers. That keeps every downstream consumer (scheduler telemetry, lease release
//! quota headers, `codex_slot_runtime` persistence) on the single existing header parser.

use gateway_proto::sse::{Utf8SseFrameDecoder, parse_sse_frame_event};
use http::{HeaderMap, HeaderName, HeaderValue};
use scheduler_proto::QuotaHeaders;
use serde_json::{Map, Value};
use std::sync::Arc;

/// Frame types that carry the Codex account rate-limit snapshot. Only `codex.rate_limits` is
/// emitted by the current upstream; the others share the payload shape and are accepted so a
/// rename does not silently drop the signal again.
pub const CODEX_RATE_LIMIT_FRAME_TYPES: [&str; 4] = [
    "codex.rate_limits",
    "response.rate_limits",
    "rate_limits",
    "rate_limits.updated",
];

/// Upper bound for buffering one SSE frame inside the tap. Rate-limit frames are tiny; a larger
/// pending frame only means a big content frame is in flight, so the tap stops observing instead
/// of growing its buffer (the stream itself is never affected).
const MAX_TAP_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// Cheap pre-filter: every accepted frame type and payload contains this substring.
const RATE_LIMITS_NEEDLE: &[u8] = b"rate_limits";

/// Latest frame-derived quota and retry-after observation for the current attempt, shared
/// between the stream tap and the attempt's [`crate::lease_guard::LeaseGuard`]. Live quota
/// telemetry is already pushed immediately by the tap; this cell carries failure-classification
/// metadata (rejected windows, resets, `Retry-After`) for failure/switch attribution without
/// replaying stale live telemetry over concurrent turns (#4496, #4590).
#[derive(Clone, Debug, Default)]
pub struct FrameQuotaObservation {
    pub quota: Option<QuotaHeaders>,
    pub retry_after_sec: Option<u64>,
}

pub type FrameQuotaCell = Arc<parking_lot::Mutex<Option<FrameQuotaObservation>>>;

/// Callback receiving the merged reading of the turn as synthesized `x-codex-*` headers.
pub type CodexRateLimitCallback = Box<dyn FnMut(&HeaderMap) + Send + Sync>;
type FrameCallback = Box<dyn FnMut(&HeaderMap, &HeaderMap, u64) + Send + Sync>;

/// `x-codex-*` headers that carry an account quota reading (windows, credits, limit state),
/// including named metered-limit families such as `x-codex-other-primary-used-percent`.
pub fn is_codex_quota_header_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("x-codex-") else {
        return false;
    };
    rest.starts_with("credits-")
        || rest.starts_with("rate-limit-")
        || rest.starts_with("primary-")
        || rest.starts_with("secondary-")
        || rest.contains("-primary-")
        || rest.contains("-secondary-")
}

/// Drop every quota-bearing `x-codex-*` header (see [`is_codex_quota_header_name`]).
pub fn strip_codex_quota_headers(headers: &mut HeaderMap) {
    let stale: Vec<HeaderName> = headers
        .keys()
        .filter(|k| is_codex_quota_header_name(k.as_str()))
        .cloned()
        .collect();
    for name in stale {
        headers.remove(name);
    }
}

pub fn is_codex_rate_limit_frame_type(kind: &str) -> bool {
    let kind = kind.trim();
    CODEX_RATE_LIMIT_FRAME_TYPES
        .iter()
        .any(|name| kind.eq_ignore_ascii_case(name))
}

/// One rate-limit window as reported in a frame. Every field is optional so partial frames can be
/// merged into an earlier reading without clobbering what they do not carry.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CodexRateLimitWindow {
    pub used_percent: Option<f64>,
    pub window_minutes: Option<i64>,
    /// Unix seconds (or milliseconds; the header parser accepts both).
    pub reset_at: Option<i64>,
    pub reset_after_seconds: Option<i64>,
}

impl CodexRateLimitWindow {
    fn is_empty(&self) -> bool {
        self.used_percent.is_none()
            && self.window_minutes.is_none()
            && self.reset_at.is_none()
            && self.reset_after_seconds.is_none()
    }

    /// Later values win field by field. A window whose duration changed is a different window,
    /// so it replaces the earlier one instead of mixing fields of both.
    fn merge(self, newer: Self) -> Self {
        if self
            .window_minutes
            .zip(newer.window_minutes)
            .is_some_and(|(a, b)| a != b)
        {
            return newer;
        }
        Self {
            used_percent: newer.used_percent.or(self.used_percent),
            window_minutes: newer.window_minutes.or(self.window_minutes),
            reset_at: newer.reset_at.or(self
                .reset_at
                .filter(|_| newer.reset_after_seconds.is_none())),
            reset_after_seconds: newer.reset_after_seconds.or(self
                .reset_after_seconds
                .filter(|_| newer.reset_at.is_none())),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CodexRateLimitCredits {
    pub has_credits: bool,
    pub unlimited: bool,
    pub balance: Option<String>,
}

/// Merged Codex rate-limit reading of one turn.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CodexRateLimitSnapshot {
    pub primary: Option<CodexRateLimitWindow>,
    pub secondary: Option<CodexRateLimitWindow>,
    pub credits: Option<CodexRateLimitCredits>,
}

impl CodexRateLimitSnapshot {
    pub fn is_empty(&self) -> bool {
        self.primary.is_none() && self.secondary.is_none() && self.credits.is_none()
    }

    /// Merge a newer frame into this reading (latest valid sample wins per field).
    pub fn merge(&mut self, newer: Self) {
        fn merge_window(
            old: Option<CodexRateLimitWindow>,
            new: Option<CodexRateLimitWindow>,
        ) -> Option<CodexRateLimitWindow> {
            match (old, new) {
                (Some(o), Some(n)) => Some(o.merge(n)),
                (o, n) => n.or(o),
            }
        }
        // A role change moves the other window too. Otherwise a 7d-only frame switching
        // to primary would evict 5h and leave two different 7d readings in the turn.
        let moves = |new: Option<CodexRateLimitWindow>, other: Option<CodexRateLimitWindow>| {
            new.and_then(|w| w.window_minutes)
                .zip(other.and_then(|w| w.window_minutes))
                .is_some_and(|(a, b)| a == b)
        };
        if moves(newer.primary, self.secondary) || moves(newer.secondary, self.primary) {
            std::mem::swap(&mut self.primary, &mut self.secondary);
        }
        self.primary = merge_window(self.primary, newer.primary);
        self.secondary = merge_window(self.secondary, newer.secondary);
        if newer.credits.is_some() {
            self.credits = newer.credits;
        }
    }

    /// Render the reading as the `x-codex-*` header family the HTTP transport carries, so the
    /// existing header parsers stay the single source of truth for window classification.
    pub fn to_headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        let mut put = |name: String, value: String| {
            if let (Ok(name), Ok(value)) = (
                HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(&value),
            ) {
                headers.insert(name, value);
            }
        };
        for (role, window) in [("primary", self.primary), ("secondary", self.secondary)] {
            let Some(w) = window else { continue };
            if let Some(v) = w.used_percent {
                put(format!("x-codex-{role}-used-percent"), v.to_string());
            }
            if let Some(v) = w.window_minutes {
                put(format!("x-codex-{role}-window-minutes"), v.to_string());
            }
            if let Some(v) = w.reset_at {
                put(format!("x-codex-{role}-reset-at"), v.to_string());
            }
            if let Some(v) = w.reset_after_seconds {
                put(format!("x-codex-{role}-reset-after-seconds"), v.to_string());
            }
        }
        if let Some(c) = &self.credits {
            put(
                "x-codex-credits-has-credits".into(),
                c.has_credits.to_string(),
            );
            put("x-codex-credits-unlimited".into(), c.unlimited.to_string());
            if let Some(b) = c.balance.as_deref() {
                put("x-codex-credits-balance".into(), b.to_owned());
            }
        }
        headers
    }
}

fn num(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
    .filter(|n| n.is_finite())
}

fn int(v: Option<&Value>) -> Option<i64> {
    num(v).map(|n| n.trunc() as i64)
}

fn flag(v: Option<&Value>) -> Option<bool> {
    match v? {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => None,
        },
        Value::Number(n) => n.as_f64().map(|n| n != 0.0),
        _ => None,
    }
}

fn first<'a>(obj: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .find_map(|k| obj.get(*k).filter(|v| !v.is_null()))
}

fn parse_window(v: Option<&Value>) -> Option<CodexRateLimitWindow> {
    let obj = v?.as_object()?;
    let window = CodexRateLimitWindow {
        used_percent: num(first(obj, &["used_percent", "usedPercent"])).filter(|p| *p >= 0.0),
        window_minutes: int(first(obj, &["window_minutes", "windowMinutes"]))
            .or_else(|| {
                num(first(obj, &["limit_window_seconds", "limitWindowSeconds"]))
                    .map(|s| (s / 60.0).round() as i64)
            })
            .filter(|m| *m > 0),
        reset_at: int(first(
            obj,
            &["reset_at", "resets_at", "resetAt", "resetsAt"],
        ))
        .filter(|t| *t > 0),
        reset_after_seconds: int(first(obj, &["reset_after_seconds", "resetAfterSeconds"]))
            .filter(|s| *s >= 0),
    };
    (!window.is_empty()).then_some(window)
}

fn parse_credits(v: Option<&Value>) -> Option<CodexRateLimitCredits> {
    let obj = v?.as_object()?;
    let has_credits = flag(first(obj, &["has_credits", "hasCredits"]))?;
    let unlimited = flag(obj.get("unlimited"))?;
    let balance = match obj.get("balance") {
        Some(Value::String(s)) => Some(s.trim().to_owned()).filter(|s| !s.is_empty()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    };
    Some(CodexRateLimitCredits {
        has_credits,
        unlimited,
        balance,
    })
}

/// Parse one upstream event (`event:` name + `data:` payload) into a rate-limit snapshot.
///
/// The type comes from the JSON `type` field (the kernel names every frame `event: response`)
/// and falls back to the SSE event name (the direct WS bridge uses the type as event name).
/// Returns `None` for non-rate-limit events, malformed payloads, frames without any usable
/// window or credits, and named metered limits other than the default `codex` family: those
/// (e.g. a reserve pool) have their own windows and must not overwrite the 5h/7d reading.
pub fn parse_codex_rate_limit_frame(
    event_name: Option<&str>,
    data: &str,
) -> Option<CodexRateLimitSnapshot> {
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(data.trim()) else {
        return None;
    };
    let kind = obj
        .get("type")
        .and_then(Value::as_str)
        .or(event_name)
        .unwrap_or("");
    if !is_codex_rate_limit_frame_type(kind) {
        return None;
    }
    let limit = first(&obj, &["metered_limit_name", "limit_name", "limit_id"])
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase().replace('-', "_"))
        .filter(|s| !s.is_empty());
    if limit.is_some_and(|l| l != "codex") {
        return None;
    }
    let details = match obj.get("rate_limits") {
        Some(Value::Object(d)) => d,
        _ => &obj,
    };
    let snapshot = CodexRateLimitSnapshot {
        primary: parse_window(first(
            details,
            &["primary", "primary_window", "primaryWindow"],
        )),
        secondary: parse_window(first(
            details,
            &["secondary", "secondary_window", "secondaryWindow"],
        )),
        credits: parse_credits(obj.get("credits").or_else(|| details.get("credits"))),
    };
    (!snapshot.is_empty()).then_some(snapshot)
}

/// Passive observer of a Codex upstream byte stream. Never modifies or fails the stream: framing
/// errors only disable the tap.
pub struct CodexRateLimitTap {
    framer: Option<Utf8SseFrameDecoder>,
    merged: CodexRateLimitSnapshot,
    on_update: FrameCallback,
    order: Option<&'static parking_lot::Mutex<()>>,
    clock: Box<dyn Fn() -> u64 + Send + Sync>,
    degraded: Option<Arc<crate::codex_degraded::CodexDegradedCell>>,
}

impl CodexRateLimitTap {
    pub fn new(mut on_update: CodexRateLimitCallback) -> Self {
        Self::with_delta(
            None,
            Box::new(scheduler_core::now_ms),
            Box::new(move |_, merged, _| on_update(merged)),
        )
    }

    pub(crate) fn with_delta(
        order: Option<&'static parking_lot::Mutex<()>>,
        clock: Box<dyn Fn() -> u64 + Send + Sync>,
        on_update: FrameCallback,
    ) -> Self {
        Self {
            order,
            clock,
            framer: Some(Utf8SseFrameDecoder::new(MAX_TAP_FRAME_BYTES)),
            merged: CodexRateLimitSnapshot::default(),
            on_update,
            degraded: None,
        }
    }

    pub(crate) fn with_degraded_observer(
        mut self,
        degraded: Option<Arc<crate::codex_degraded::CodexDegradedCell>>,
    ) -> Self {
        self.degraded = degraded;
        self
    }

    /// Merged reading observed so far in this turn.
    pub fn snapshot(&self) -> &CodexRateLimitSnapshot {
        &self.merged
    }

    pub fn observe(&mut self, chunk: &[u8]) {
        let Some(framer) = self.framer.as_mut() else {
            return;
        };
        match framer.push(chunk) {
            Ok(frames) => {
                for frame in frames {
                    self.observe_frame(&frame);
                }
            }
            Err(_) => self.framer = None,
        }
    }

    /// End of stream: an unterminated trailing frame may still be a complete event.
    pub fn finish(&mut self) {
        if let Some(tail) = self.framer.take().and_then(|mut f| f.finish()) {
            self.observe_frame(&tail);
        }
    }

    fn observe_frame(&mut self, frame: &[u8]) {
        if let Some(ref deg) = self.degraded {
            if deg.needs_body_observation() {
                deg.observe_frame(frame);
            }
        }
        if !frame
            .windows(RATE_LIMITS_NEEDLE.len())
            .any(|w| w == RATE_LIMITS_NEEDLE)
        {
            return;
        }
        let Some((event, data)) = parse_sse_frame_event(frame) else {
            return;
        };
        let Some(mut snapshot) = parse_codex_rate_limit_frame(event.as_deref(), &data) else {
            return;
        };
        // A relative reset belongs to this frame, even when a later partial frame
        // carries the window forward. Freeze it before building either view.
        // The sample clock and the synchronous observer must see the same slot order.
        let _order = self.order.map(|order| order.lock());
        let now_ms = (self.clock)();
        for window in [&mut snapshot.primary, &mut snapshot.secondary]
            .into_iter()
            .flatten()
        {
            if let Some(seconds) = window.reset_after_seconds.take().filter(|s| *s > 0)
                && window.reset_at.is_none()
                && now_ms > 0
            {
                window.reset_at = i64::try_from(now_ms)
                    .ok()
                    .and_then(|now| now.checked_add(seconds.checked_mul(1000)?));
            }
        }
        let mut delta = snapshot.clone();
        self.merged.merge(snapshot);
        // Only the fields in this frame were sampled now. A partial window recovers its
        // identity (the length) from the turn, never an earlier utilization or reset: those
        // keep their own sample time in the merged reading (#4680 review P1-1).
        let primary = self.merged.primary.and_then(|w| w.window_minutes);
        let secondary = self.merged.secondary.and_then(|w| w.window_minutes);
        for (frame, merged, sibling, fallback) in [
            (
                &mut delta.primary,
                &mut self.merged.primary,
                secondary,
                10080,
            ),
            (
                &mut delta.secondary,
                &mut self.merged.secondary,
                primary,
                300,
            ),
        ] {
            if let (Some(w), Some(held)) = (frame, merged) {
                // Freeze the inferred role too. A later partial frame may omit its sibling.
                use scheduler_proto::codex_quota::QuotaField;
                held.window_minutes.get_or_insert_with(|| {
                    match sibling.and_then(QuotaField::window_from_minutes) {
                        Some(QuotaField::Window5h) => 10080,
                        Some(QuotaField::Window7d) => 300,
                        _ => fallback,
                    }
                });
                w.window_minutes = held.window_minutes;
            }
        }
        (self.on_update)(&delta.to_headers(), &self.merged.to_headers(), now_ms);
    }
}

/// Overlay the frame-derived reading of a turn on the response-header reading: frame values win
/// per window (they were observed later in the same turn), header values fill what frames lack.
///
/// Only rejected windows contribute to `resets_at_ms`; allowed 5h/7d window resets stay in
/// `reset_5h_at_ms` / `reset_7d_at_ms` without becoming rate-limit cooldown targets (#4590).
pub fn overlay_frame_quota(
    base: Option<QuotaHeaders>,
    frame: Option<&QuotaHeaders>,
) -> Option<QuotaHeaders> {
    let Some(f) = frame else {
        return base;
    };
    let base_was_rejected = base
        .as_ref()
        .is_some_and(|b| b.rejected_5h || b.rejected_7d || b.rejected_fable_7d);
    let non_window_base_reset = (!base_was_rejected)
        .then(|| base.as_ref().and_then(|b| b.resets_at_ms))
        .flatten();
    let mut out = base.unwrap_or_default();
    if f.quota_util_5h_pct.is_some() {
        out.quota_util_5h_pct = f.quota_util_5h_pct;
        out.rejected_5h = f.rejected_5h;
    } else if f.rejected_5h {
        out.rejected_5h = true;
    }
    if f.quota_util_7d_pct.is_some() {
        out.quota_util_7d_pct = f.quota_util_7d_pct;
        out.rejected_7d = f.rejected_7d;
    } else if f.rejected_7d {
        out.rejected_7d = true;
    }
    if f.quota_util_fable_7d_pct.is_some() {
        out.quota_util_fable_7d_pct = f.quota_util_fable_7d_pct;
        out.rejected_fable_7d = f.rejected_fable_7d;
    } else if f.rejected_fable_7d {
        out.rejected_fable_7d = true;
    }
    if f.reset_5h_at_ms.is_some() {
        out.reset_5h_at_ms = f.reset_5h_at_ms;
    }
    if f.reset_7d_at_ms.is_some() {
        out.reset_7d_at_ms = f.reset_7d_at_ms;
    }
    if f.reset_fable_7d_at_ms.is_some() {
        out.reset_fable_7d_at_ms = f.reset_fable_7d_at_ms;
    }
    let rejected_5h_reset = out.rejected_5h.then_some(out.reset_5h_at_ms).flatten();
    let rejected_7d_reset = out.rejected_7d.then_some(out.reset_7d_at_ms).flatten();
    let rejected_fable_reset = out
        .rejected_fable_7d
        .then_some(out.reset_fable_7d_at_ms)
        .flatten();
    let is_allowed_window_reset = |r: u64| {
        let matches_rejected = rejected_5h_reset == Some(r)
            || rejected_7d_reset == Some(r)
            || rejected_fable_reset == Some(r);
        let matches_allowed = (!out.rejected_5h && out.reset_5h_at_ms == Some(r))
            || (!out.rejected_7d && out.reset_7d_at_ms == Some(r))
            || (!out.rejected_fable_7d && out.reset_fable_7d_at_ms == Some(r));
        matches_allowed && !matches_rejected
    };
    let frame_reset = f.resets_at_ms.filter(|&r| !is_allowed_window_reset(r));
    let base_reset = non_window_base_reset.filter(|&r| !is_allowed_window_reset(r));
    out.resets_at_ms = if out.rejected_5h || out.rejected_7d {
        match (rejected_5h_reset, rejected_7d_reset) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
        .or(frame_reset)
        .or(base_reset)
    } else if out.rejected_fable_7d {
        rejected_fable_reset.or(frame_reset).or(base_reset)
    } else {
        frame_reset.or(base_reset)
    };
    Some(out)
}

/// Strip live utilization/non-rejected-window telemetry from an overlaid `QuotaHeaders` when the
/// tap has already ingested live quota in real time. Preserves only failure-classification
/// metadata (`resets_at_ms`, `rejected_*`, and rejected windows' reset timestamps) with
/// `skip_live_telemetry = true` so late failure/switch releases can never overwrite newer
/// concurrent readings in scheduler state (#4590).
pub fn failure_classification_quota(merged: QuotaHeaders) -> Option<QuotaHeaders> {
    let q = QuotaHeaders {
        quota_util_5h_pct: None,
        quota_util_7d_pct: None,
        resets_at_ms: merged.resets_at_ms,
        rejected_5h: merged.rejected_5h,
        rejected_7d: merged.rejected_7d,
        rejected_fable_7d: merged.rejected_fable_7d,
        quota_util_fable_7d_pct: None,
        reset_5h_at_ms: merged
            .rejected_5h
            .then_some(merged.reset_5h_at_ms)
            .flatten(),
        reset_7d_at_ms: merged
            .rejected_7d
            .then_some(merged.reset_7d_at_ms)
            .flatten(),
        reset_fable_7d_at_ms: merged
            .rejected_fable_7d
            .then_some(merged.reset_fable_7d_at_ms)
            .flatten(),
        skip_live_telemetry: true,
    };
    (q.resets_at_ms.is_some() || q.rejected_5h || q.rejected_7d || q.rejected_fable_7d).then_some(q)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quota_headers::{
        extract_codex_runtime_persist_event, to_scheduler_quota_headers_with_context,
    };
    use http::StatusCode;
    use std::sync::Mutex;

    /// The `codex.rate_limits` payload from codex-rs `client_websockets.rs`.
    const CODEX_RS_FRAME: &str = r#"{"type":"codex.rate_limits","plan_type":"plus","rate_limits":{"allowed":true,"limit_reached":false,"primary":{"used_percent":42,"window_minutes":60,"reset_at":1700000000},"secondary":null},"code_review_rate_limits":null,"credits":{"has_credits":true,"unlimited":false,"balance":"123"},"promo":null}"#;

    fn full_frame(p5: f64, p7: f64) -> String {
        format!(
            r#"{{"type":"codex.rate_limits","rate_limits":{{"primary":{{"used_percent":{p7},"window_minutes":10080,"reset_at":1900000000}},"secondary":{{"used_percent":{p5},"window_minutes":300,"reset_at":1800000000}}}}}}"#
        )
    }

    fn recording_tap() -> (CodexRateLimitTap, Arc<Mutex<Vec<HeaderMap>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let tap = CodexRateLimitTap::new(Box::new(move |h: &HeaderMap| {
            sink.lock().unwrap().push(h.clone());
        }));
        (tap, seen)
    }

    fn header(h: &HeaderMap, name: &str) -> Option<String> {
        h.get(name).map(|v| v.to_str().unwrap().to_owned())
    }

    #[test]
    fn parses_the_codex_rs_websocket_frame() {
        let snap = parse_codex_rate_limit_frame(None, CODEX_RS_FRAME).expect("snapshot");
        assert_eq!(
            snap.primary,
            Some(CodexRateLimitWindow {
                used_percent: Some(42.0),
                window_minutes: Some(60),
                reset_at: Some(1_700_000_000),
                reset_after_seconds: None,
            })
        );
        assert_eq!(snap.secondary, None, "a null window is skipped");
        assert_eq!(
            snap.credits,
            Some(CodexRateLimitCredits {
                has_credits: true,
                unlimited: false,
                balance: Some("123".into()),
            })
        );
    }

    #[test]
    fn parses_the_kernel_minimal_frame_and_named_variants() {
        // `kin-codex-kernel` responses_websocket.rs forwards exactly this frame.
        let minimal =
            r#"{"type":"codex.rate_limits","rate_limits":{"primary":{"used_percent":37}}}"#;
        let snap = parse_codex_rate_limit_frame(Some("response"), minimal).unwrap();
        assert_eq!(snap.primary.unwrap().used_percent, Some(37.0));
        for kind in ["response.rate_limits", "rate_limits", "rate_limits.updated"] {
            let data = minimal.replace("codex.rate_limits", kind);
            assert!(
                parse_codex_rate_limit_frame(None, &data).is_some(),
                "{kind}"
            );
        }
        // Direct WS bridge: type only in the event name.
        let untyped =
            r#"{"rate_limits":{"secondary":{"used_percent":"12.5","reset_after_seconds":60}}}"#;
        let snap = parse_codex_rate_limit_frame(Some("codex.rate_limits"), untyped).unwrap();
        let w = snap.secondary.unwrap();
        assert_eq!(
            (w.used_percent, w.reset_after_seconds),
            (Some(12.5), Some(60))
        );
    }

    #[test]
    fn ignores_malformed_foreign_and_named_limit_frames() {
        for (event, data) in [
            (None, "not json"),
            (None, "[1,2]"),
            (None, r#"{"type":"codex.rate_limits""#),
            (
                None,
                r#"{"type":"response.output_text.delta","delta":"rate_limits"}"#,
            ),
            (
                Some("response"),
                r#"{"type":"response.completed","rate_limits":{"primary":{"used_percent":5}}}"#,
            ),
            (None, r#"{"type":"codex.rate_limits"}"#),
            (
                None,
                r#"{"type":"codex.rate_limits","rate_limits":{"primary":null,"secondary":"x"}}"#,
            ),
            (
                None,
                r#"{"type":"codex.rate_limits","rate_limits":{"primary":{"used_percent":"NaN"}}}"#,
            ),
            (
                None,
                r#"{"type":"codex.rate_limits","rate_limits":{"primary":{"used_percent":-3}}}"#,
            ),
            (
                None,
                r#"{"type":"codex.rate_limits","credits":{"has_credits":true}}"#,
            ),
            (
                None,
                r#"{"type":"codex.rate_limits","metered_limit_name":"codex_other","rate_limits":{"primary":{"used_percent":99}}}"#,
            ),
            (
                None,
                r#"{"type":"codex.rate_limits","limit_name":"codex-luna-reserve","rate_limits":{"primary":{"used_percent":99}}}"#,
            ),
            // A null `metered_limit_name` is absent: `limit_name` still names the family.
            (
                None,
                r#"{"type":"codex.rate_limits","metered_limit_name":null,"limit_name":"codex_other","rate_limits":{"primary":{"used_percent":99}}}"#,
            ),
        ] {
            assert_eq!(parse_codex_rate_limit_frame(event, data), None, "{data}");
        }
        let default_family = r#"{"type":"codex.rate_limits","metered_limit_name":"Codex","rate_limits":{"primary":{"used_percent":1}}}"#;
        assert!(parse_codex_rate_limit_frame(None, default_family).is_some());
    }

    #[test]
    fn synthesized_headers_feed_the_existing_quota_parsers() {
        let snap = parse_codex_rate_limit_frame(None, &full_frame(30.0, 140.0)).unwrap();
        let headers = snap.to_headers();
        assert_eq!(
            header(&headers, "x-codex-secondary-used-percent").as_deref(),
            Some("30")
        );
        assert_eq!(
            header(&headers, "x-codex-primary-window-minutes").as_deref(),
            Some("10080")
        );
        let q = to_scheduler_quota_headers_with_context(&headers, None, 1_000).unwrap();
        assert_eq!(q.quota_util_5h_pct, Some(30.0));
        assert_eq!(q.quota_util_7d_pct, Some(100.0), "over-100 readings clamp");
        assert!(q.rejected_7d && !q.rejected_5h);
        assert_eq!(q.reset_5h_at_ms, Some(1_800_000_000_000));
        assert_eq!(q.reset_7d_at_ms, Some(1_900_000_000_000));
        assert_eq!(
            q.resets_at_ms,
            Some(1_900_000_000_000),
            "only the rejected 7d window's reset becomes resets_at_ms"
        );

        let ev = extract_codex_runtime_persist_event(
            &scheduler_proto::CodexGrant::default(),
            "vm-1",
            StatusCode::OK,
            &headers,
            None,
            5_000,
        )
        .expect("persist event");
        assert_eq!(ev.used_5h_pct, Some(30.0));
        assert_eq!(ev.used_7d_pct, Some(100.0));
        assert!(ev.critical, "a full window is a critical transition");
        assert_eq!(
            ev.extra_patch["codex_usage_updated_at"],
            "1970-01-01T00:00:05.000Z"
        );
        assert_eq!(ev.extra_patch["codex_secondary_window_minutes"], 300);

        let credits = parse_codex_rate_limit_frame(None, CODEX_RS_FRAME)
            .unwrap()
            .to_headers();
        let ev = extract_codex_runtime_persist_event(
            &scheduler_proto::CodexGrant::default(),
            "vm-1",
            StatusCode::OK,
            &credits,
            None,
            5_000,
        )
        .unwrap();
        let c = ev.credits.unwrap();
        assert!(c.has_credits && !c.unlimited);
        assert_eq!(c.balance.as_deref(), Some("123"));
    }

    #[test]
    fn later_frames_win_and_partial_frames_do_not_clobber() {
        let mut snap = parse_codex_rate_limit_frame(None, &full_frame(10.0, 20.0)).unwrap();
        snap.merge(
            parse_codex_rate_limit_frame(
                None,
                r#"{"type":"codex.rate_limits","rate_limits":{"secondary":{"used_percent":11}}}"#,
            )
            .unwrap(),
        );
        let s = snap.secondary.unwrap();
        assert_eq!(s.used_percent, Some(11.0));
        assert_eq!(
            s.window_minutes,
            Some(300),
            "partial frame keeps the window length"
        );
        assert_eq!(
            s.reset_at,
            Some(1_800_000_000),
            "partial frame keeps the reset"
        );
        assert_eq!(snap.primary.unwrap().used_percent, Some(20.0));

        // A window whose length changed is replaced, not mixed.
        snap.merge(
            parse_codex_rate_limit_frame(
                None,
                r#"{"type":"codex.rate_limits","rate_limits":{"secondary":{"used_percent":3,"window_minutes":1440}}}"#,
            )
            .unwrap(),
        );
        let s = snap.secondary.unwrap();
        assert_eq!(
            (s.used_percent, s.window_minutes, s.reset_at),
            (Some(3.0), Some(1440), None)
        );
    }

    #[test]
    fn tap_reassembles_split_frames_and_reports_the_merged_reading() {
        let (mut tap, seen) = recording_tap();
        let stream = format!(
            "event: response\ndata: {{\"type\":\"response.created\",\"response\":{{\"id\":\"r1\"}}}}\n\n\
             event: response\ndata: {}\n\n\
             event: response\ndata: {{\"type\":\"response.output_text.delta\",\"delta\":\"rate_limits\"}}\n\n\
             event: codex.rate_limits\ndata: {{\"rate_limits\":{{\"primary\":{{\"used_percent\":55}}}}}}\n\n\
             event: response\ndata: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"r1\"}}}}\n\n",
            full_frame(10.0, 20.0)
        );
        // Byte-by-byte delivery: frames and UTF-8 split across arbitrary chunk boundaries.
        for b in stream.as_bytes().chunks(7) {
            tap.observe(b);
        }
        tap.finish();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "one callback per rate-limit frame");
        assert_eq!(
            header(&seen[0], "x-codex-primary-used-percent").as_deref(),
            Some("20")
        );
        let last = &seen[1];
        assert_eq!(
            header(last, "x-codex-primary-used-percent").as_deref(),
            Some("55")
        );
        assert_eq!(
            header(last, "x-codex-primary-window-minutes").as_deref(),
            Some("10080")
        );
        assert_eq!(
            header(last, "x-codex-secondary-used-percent").as_deref(),
            Some("10")
        );
    }

    #[test]
    fn tap_handles_crlf_unterminated_tail_and_garbage_without_panicking() {
        let (mut tap, seen) = recording_tap();
        tap.observe(b"\xff\xfe garbage\r\n\r\n");
        tap.observe(
            b"data: {\"type\":\"codex.rate_limits\",\"rate_limits\":{\"primary\":{bad json\r\n\r\n",
        );
        tap.observe(b"data: {\"type\":\"codex.rate_limits\",\"rate_limits\":{\"primary\":{\"used_percent\":9}}}");
        assert!(seen.lock().unwrap().is_empty(), "no delimiter yet");
        tap.finish();
        tap.observe(b"data: {\"type\":\"codex.rate_limits\",\"rate_limits\":{\"primary\":{\"used_percent\":1}}}\n\n");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "the tap stops after finish");
        assert_eq!(
            header(&seen[0], "x-codex-primary-used-percent").as_deref(),
            Some("9")
        );
    }

    #[test]
    fn tap_disables_itself_on_an_oversized_frame() {
        let (mut tap, seen) = recording_tap();
        tap.observe(&vec![b'a'; MAX_TAP_FRAME_BYTES + 1]);
        tap.observe(full_frame(1.0, 2.0).as_bytes());
        tap.observe(b"\n\n");
        tap.finish();
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn strips_only_quota_bearing_codex_headers() {
        let mut h = HeaderMap::new();
        for k in [
            "x-codex-primary-used-percent",
            "x-codex-secondary-reset-at",
            "x-codex-credits-balance",
            "x-codex-rate-limit-reached-type",
            "x-codex-primary-over-secondary-limit-percent",
            "x-codex-other-primary-used-percent",
            "x-codex-turn-state",
            "x-models-etag",
            "content-type",
        ] {
            h.insert(HeaderName::from_static(k), HeaderValue::from_static("1"));
        }
        strip_codex_quota_headers(&mut h);
        let mut left: Vec<&str> = h.keys().map(HeaderName::as_str).collect();
        left.sort_unstable();
        assert_eq!(
            left,
            ["content-type", "x-codex-turn-state", "x-models-etag"]
        );
    }

    #[test]
    fn frame_reading_overrides_stale_header_reading() {
        let mut stale = HeaderMap::new();
        for (k, v) in [
            ("x-codex-primary-used-percent", "100"),
            ("x-codex-primary-window-minutes", "10080"),
            ("x-codex-primary-reset-at", "1900000000"),
            ("x-codex-secondary-used-percent", "12"),
            ("x-codex-secondary-window-minutes", "300"),
            ("x-codex-secondary-reset-at", "1700000000"),
        ] {
            stale.insert(HeaderName::from_static(k), HeaderValue::from_static(v));
        }
        let base = to_scheduler_quota_headers_with_context(&stale, None, 0);
        assert!(base.as_ref().unwrap().rejected_7d);
        // The turn's frame only reports the 7d window (now reset to 4%).
        let frame_headers = parse_codex_rate_limit_frame(
            None,
            r#"{"type":"codex.rate_limits","rate_limits":{"primary":{"used_percent":4,"window_minutes":10080,"reset_at":1950000000}}}"#,
        )
        .unwrap()
        .to_headers();
        let frame = to_scheduler_quota_headers_with_context(&frame_headers, None, 0);
        let merged = overlay_frame_quota(base.clone(), frame.as_ref()).unwrap();
        assert_eq!(merged.quota_util_7d_pct, Some(4.0));
        assert!(
            !merged.rejected_7d,
            "stale rejection is lifted by the newer frame"
        );
        assert_eq!(merged.reset_7d_at_ms, Some(1_950_000_000_000));
        assert_eq!(
            merged.quota_util_5h_pct,
            Some(12.0),
            "header fills what the frame lacks"
        );
        assert_eq!(merged.reset_5h_at_ms, Some(1_700_000_000_000));
        assert_eq!(
            merged.resets_at_ms, None,
            "once 7d rejection is lifted and neither window is rejected, no window reset becomes resets_at_ms"
        );

        assert!(overlay_frame_quota(None, None).is_none());
        let only_frame = overlay_frame_quota(None, frame.as_ref()).unwrap();
        assert_eq!(only_frame.quota_util_7d_pct, Some(4.0));
        assert_eq!(only_frame.quota_util_5h_pct, None);
        let untouched = overlay_frame_quota(base.clone(), None).unwrap();
        assert_eq!(untouched.quota_util_7d_pct, Some(100.0));
    }

    #[test]
    fn overlay_preserves_rejected_without_utilization_and_7d_oi_and_ignores_allowed_resets() {
        // 1. Allowed 5h/7d windows must NOT turn their normal future resets into `resets_at_ms`.
        let mut allowed = HeaderMap::new();
        for (k, v) in [
            ("anthropic-ratelimit-unified-status", "allowed"),
            ("anthropic-ratelimit-unified-5h-status", "allowed"),
            ("anthropic-ratelimit-unified-5h-utilization", "0.25"),
            ("anthropic-ratelimit-unified-5h-reset", "1900000000"),
            ("anthropic-ratelimit-unified-7d-status", "allowed"),
            ("anthropic-ratelimit-unified-7d-utilization", "0.10"),
            ("anthropic-ratelimit-unified-7d-reset", "1900500000"),
        ] {
            allowed.insert(HeaderName::from_static(k), HeaderValue::from_static(v));
        }
        let allowed_q = to_scheduler_quota_headers_with_context(&allowed, None, 1_899_990_000_000)
            .expect("allowed headers still carry window telemetry");
        assert_eq!(allowed_q.reset_5h_at_ms, Some(1_900_000_000_000));
        assert_eq!(allowed_q.reset_7d_at_ms, Some(1_900_500_000_000));
        assert_eq!(
            allowed_q.resets_at_ms, None,
            "allowed window resets must not become rate-limit cooldown targets"
        );
        let overlaid_allowed = overlay_frame_quota(None, Some(&allowed_q)).unwrap();
        assert_eq!(overlaid_allowed.resets_at_ms, None);

        // 2. Rejected without utilization must survive both header parsing and overlay.
        let mut rejected_no_util = HeaderMap::new();
        rejected_no_util.insert(
            HeaderName::from_static("anthropic-ratelimit-unified-5h-status"),
            HeaderValue::from_static("rejected"),
        );
        let q_no_util = to_scheduler_quota_headers_with_context(&rejected_no_util, None, 0)
            .expect("rejected status without utilization must not be dropped");
        assert!(q_no_util.rejected_5h);
        assert_eq!(q_no_util.quota_util_5h_pct, None);
        let merged_no_util = overlay_frame_quota(None, Some(&q_no_util)).unwrap();
        assert!(merged_no_util.rejected_5h);

        // 3. 7d_oi (Fable) fields and reset must survive overlay without being clobbered by allowed 5h reset.
        let mut fable = HeaderMap::new();
        for (k, v) in [
            ("anthropic-ratelimit-unified-5h-status", "allowed"),
            ("anthropic-ratelimit-unified-5h-utilization", "0.10"),
            ("anthropic-ratelimit-unified-5h-reset", "1900010000"),
            ("anthropic-ratelimit-unified-7d_oi-status", "rejected"),
            ("anthropic-ratelimit-unified-7d_oi-utilization", "1.0"),
            ("anthropic-ratelimit-unified-7d_oi-reset", "1900200000"),
            (
                "anthropic-ratelimit-unified-representative-claim",
                "seven_day_overage_included",
            ),
        ] {
            fable.insert(HeaderName::from_static(k), HeaderValue::from_static(v));
        }
        let fable_q = to_scheduler_quota_headers_with_context(&fable, None, 0).unwrap();
        let overlaid_fable = overlay_frame_quota(None, Some(&fable_q)).unwrap();
        assert!(overlaid_fable.rejected_fable_7d);
        assert!(!overlaid_fable.rejected_5h);
        assert_eq!(overlaid_fable.quota_util_fable_7d_pct, Some(100.0));
        assert_eq!(overlaid_fable.reset_fable_7d_at_ms, Some(1_900_200_000_000));
        assert_eq!(overlaid_fable.resets_at_ms, Some(1_900_200_000_000));

        // 4. 7d_oi rejected without utilization must also survive overlay.
        let mut fable_no_util = HeaderMap::new();
        fable_no_util.insert(
            HeaderName::from_static("anthropic-ratelimit-unified-7d_oi-status"),
            HeaderValue::from_static("rejected"),
        );
        fable_no_util.insert(
            HeaderName::from_static("anthropic-ratelimit-unified-7d_oi-reset"),
            HeaderValue::from_static("1900300000"),
        );
        let fable_no_util_q =
            to_scheduler_quota_headers_with_context(&fable_no_util, None, 0).unwrap();
        let overlaid_fable_no_util = overlay_frame_quota(None, Some(&fable_no_util_q)).unwrap();
        assert!(overlaid_fable_no_util.rejected_fable_7d);
        assert_eq!(
            overlaid_fable_no_util.reset_fable_7d_at_ms,
            Some(1_900_300_000_000)
        );
        assert_eq!(overlaid_fable_no_util.resets_at_ms, Some(1_900_300_000_000));
    }

    /// Round 2 P1: when 5h is rejected WITHOUT its own reset while 7d is allowed WITH a 6-day
    /// reset and `retry-after: 60` is present, `resets_at_ms` must stay `None` (NEVER fall back
    /// to the allowed 7d 6-day reset) so `Retry-After` (60s) governs cooldown.
    #[test]
    fn rejected_5h_without_reset_never_falls_back_to_allowed_7d_reset() {
        let mut mixed = HeaderMap::new();
        for (k, v) in [
            ("anthropic-ratelimit-unified-5h-status", "rejected"),
            ("anthropic-ratelimit-unified-7d-status", "allowed"),
            ("anthropic-ratelimit-unified-7d-utilization", "0.20"),
            ("anthropic-ratelimit-unified-7d-reset", "1900518400"),
            ("retry-after", "60"),
        ] {
            mixed.insert(HeaderName::from_static(k), HeaderValue::from_static(v));
        }
        let q = to_scheduler_quota_headers_with_context(&mixed, None, 1_900_000_000_000)
            .expect("rejected 5h must produce QuotaHeaders");
        assert!(q.rejected_5h);
        assert!(!q.rejected_7d);
        assert_eq!(q.reset_5h_at_ms, None);
        assert_eq!(q.reset_7d_at_ms, Some(1_900_518_400_000));
        assert_eq!(
            q.resets_at_ms, None,
            "allowed 7d reset must never become resets_at_ms when 5h is rejected without its own reset"
        );
        let overlaid = overlay_frame_quota(None, Some(&q)).unwrap();
        assert!(overlaid.rejected_5h);
        assert!(!overlaid.rejected_7d);
        assert_eq!(
            overlaid.resets_at_ms, None,
            "overlay must not fall back to allowed 7d reset when rejected 5h lacks a reset"
        );
    }
}
