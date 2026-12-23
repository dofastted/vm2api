//! Quota windows, gate zones, tier policies, per-slot overrides, weekly split and Claude tier —
//! the pure helpers `enrichVm` reads (`src/lib/pool/quota-window.mjs`, `quota-gate.mjs`,
//! `quota-tiers.mjs`, `vm-quota-override.mjs`, `weekly-split.mjs`, `claude-tier.mjs`,
//! `credential-weight.mjs`, `slot-model-gate.mjs`; `admin/panel-api.mjs` `quotaFromAccount`).

use super::js::{
    Obj, at, coalesce, date_parse, num, number, or, path, present, round, string, string_or_empty,
    trim, truthy,
};
use serde_json::{Value, json};

pub const WINDOW_5H_MS: f64 = 5.0 * 3_600_000.0;
pub const WINDOW_7D_MS: f64 = 7.0 * 24.0 * 3_600_000.0;
const NO_RESET_REJECT_HOLD_MS: f64 = 30.0 * 60_000.0;
const REJECT_WITHOUT_RESET_EXPIRED: &str = "reject_without_reset_expired";

fn is_numeric_text(s: &str) -> bool {
    let mut parts = s.splitn(2, '.');
    let a = parts.next().unwrap_or("");
    let ok_a = !a.is_empty() && a.bytes().all(|b| b.is_ascii_digit());
    match parts.next() {
        None => ok_a,
        Some(b) => ok_a && !b.is_empty() && b.bytes().all(|c| c.is_ascii_digit()),
    }
}

/// `parseResetMs(reset)` (quota-window.mjs:26) → NaN when unknown.
pub fn parse_reset_ms(v: Option<&Value>) -> f64 {
    match v {
        None | Some(Value::Null) => f64::NAN,
        Some(Value::String(s)) if s.is_empty() => f64::NAN,
        Some(Value::Number(n)) => {
            let f = n.as_f64().unwrap_or(f64::NAN);
            if f.is_finite() {
                if f < 10_000_000_000.0 { f * 1000.0 } else { f }
            } else {
                f64::NAN
            }
        }
        Some(other) => {
            let text = string(Some(other));
            let s = trim(&text);
            if s.is_empty() {
                return f64::NAN;
            }
            if is_numeric_text(s) {
                let n = super::js::str_to_number(s);
                if !n.is_finite() || n <= 0.0 {
                    return f64::NAN;
                }
                return if n < 10_000_000_000.0 { n * 1000.0 } else { n };
            }
            date_parse(s).unwrap_or(f64::NAN)
        }
    }
}

/// `parseUsedAtMs(value)` (quota-window.mjs:138).
pub fn parse_used_at_ms(v: Option<&Value>) -> f64 {
    match v {
        None | Some(Value::Null) => 0.0,
        Some(Value::String(s)) if s.is_empty() => 0.0,
        Some(Value::Number(n)) => {
            let f = n.as_f64().unwrap_or(0.0);
            if !f.is_finite() {
                return 0.0;
            }
            if f < 10_000_000_000.0 { f * 1000.0 } else { f }
        }
        Some(other) => date_parse(&string(Some(other))).unwrap_or(0.0),
    }
}

fn window_has_data(w: Option<&Value>) -> bool {
    let Some(Value::Object(_)) = w else {
        return false;
    };
    present(at(w, "utilization"))
        || truthy(at(w, "status"))
        || truthy(at(w, "reset"))
        || truthy(at(w, "resets_at"))
}

fn is_official_source(v: Option<&Value>) -> bool {
    matches!(
        string_or_empty(v).as_str(),
        "vm-oauth-usage" | "official-cc-usage"
    )
}

/// `officialWindow(unified, key)`.
pub fn official_window(unified: Option<&Value>, key: &str) -> Value {
    let o = path(unified, &["official", key]);
    if window_has_data(o) {
        return o.cloned().unwrap_or(Value::Null);
    }
    let legacy = is_official_source(at(unified, "source"))
        || is_official_source(path(unified, &["last_probe", "source"]));
    if legacy && window_has_data(at(unified, key)) {
        return at(unified, key).cloned().unwrap_or(Value::Null);
    }
    json!({ "utilization": 0, "reset": null, "status": "active" })
}

/// `headerWindow(unified, key)`.
pub fn header_window(unified: Option<&Value>, key: &str) -> Value {
    let h = path(unified, &["headers", key]);
    if window_has_data(h) {
        return h.cloned().unwrap_or(Value::Null);
    }
    json!({ "utilization": null, "reset": null, "status": null })
}

fn is_lifted_no_reset_reject(w: Option<&Value>) -> bool {
    at(w, "stale_reason").and_then(Value::as_str) == Some(REJECT_WITHOUT_RESET_EXPIRED)
}

/// `headerWindowOrEmpty(unified, key, { now })`.
pub fn header_window_or_empty(unified: Option<&Value>, key: &str, now: f64) -> Value {
    let raw = header_window(unified, key);
    if !window_has_data(Some(&raw)) {
        return json!({ "utilization": null, "reset": null, "status": null });
    }
    let reset_ms = parse_reset_ms(raw.get("reset"));
    if reset_ms.is_finite() && reset_ms <= now {
        return json!({
            "utilization": 0,
            "status": "active",
            "reset": coalesce(&[raw.get("reset")]).cloned().unwrap_or(Value::Null),
            "stale": true,
            "stale_reason": "reset_elapsed",
        });
    }
    let util = if is_lifted_no_reset_reject(Some(&raw)) {
        Value::Null
    } else {
        coalesce(&[raw.get("utilization")])
            .cloned()
            .unwrap_or(Value::Null)
    };
    json!({
        "utilization": util,
        "reset": coalesce(&[raw.get("reset")]).cloned().unwrap_or(Value::Null),
        "status": coalesce(&[raw.get("status")]).cloned().unwrap_or(Value::Null),
    })
}

fn keep_sampled_at(w: Option<&Value>, o: &mut Obj) {
    if truthy(at(w, "sampled_at")) {
        o.set(
            "sampled_at",
            at(w, "sampled_at").cloned().unwrap_or_default(),
        );
    }
}

fn wipe_elapsed_window(w: Option<&Value>, now: f64) -> Option<Value> {
    if !window_has_data(w) {
        return None;
    }
    let reset_ms = parse_reset_ms(at(w, "reset"));
    if !reset_ms.is_finite() || reset_ms > now {
        return None;
    }
    let mut o = Obj::new();
    o.set("utilization", 0)
        .set("status", "active")
        .set(
            "reset",
            coalesce(&[at(w, "reset")]).cloned().unwrap_or(Value::Null),
        )
        .set("stale", true)
        .set("stale_reason", "reset_elapsed");
    keep_sampled_at(w, &mut o);
    Some(o.build())
}

fn header_recorded_at_ms(headers: Option<&Value>) -> Option<f64> {
    for v in [at(headers, "exhausted_at"), at(headers, "sampled_at")] {
        let s = if truthy(v) { string(v) } else { String::new() };
        if let Some(ms) = date_parse(&s) {
            return Some(ms);
        }
    }
    None
}

fn is_rejected_status(s: Option<&Value>) -> bool {
    let t = string_or_empty(s).to_lowercase();
    t == "rejected" || t == "rate_limited"
}

/// `noResetRejectUntilMs(unified, key)` (`None` = not a reset-less rejected window).
pub fn no_reset_reject_until_ms(unified: Option<&Value>, key: &str) -> Option<f64> {
    let w = path(unified, &["headers", key]);
    if !truthy(w) || !is_rejected_status(at(w, "status")) {
        return None;
    }
    if parse_reset_ms(at(w, "reset")).is_finite() {
        return None;
    }
    Some(match header_recorded_at_ms(at(unified, "headers")) {
        None => 0.0,
        Some(at) => at + NO_RESET_REJECT_HOLD_MS,
    })
}

fn no_reset_reject_expired(unified: Option<&Value>, key: &str, now: f64) -> bool {
    no_reset_reject_until_ms(unified, key).is_some_and(|u| u <= now)
}

/// `wipeElapsedHeaderWindows(unified, { now })` → `(headers, oi, changed)`.
fn wipe_elapsed_header_windows(
    unified: Option<&Value>,
    now: f64,
) -> (Option<Value>, Option<Value>, bool) {
    let headers = at(unified, "headers");
    let mut changed = false;
    let mut next = match headers {
        Some(Value::Object(m)) => Some(Value::Object(m.clone())),
        other => other.cloned(),
    };
    if let Some(Value::Object(m)) = next.as_mut() {
        for key in ["5h", "7d", "7d_oi"] {
            let cur = m.get(key).cloned();
            let mut wiped = wipe_elapsed_window(cur.as_ref(), now);
            if wiped.is_none() && key != "7d_oi" && no_reset_reject_expired(unified, key, now) {
                let mut o = Obj::new();
                o.set("utilization", Value::Null)
                    .set("status", "allowed")
                    .set("reset", Value::Null)
                    .set("stale", true)
                    .set("stale_reason", REJECT_WITHOUT_RESET_EXPIRED);
                keep_sampled_at(cur.as_ref(), &mut o);
                wiped = Some(o.build());
            }
            if let Some(w) = wiped {
                m.insert(key.to_owned(), w);
                changed = true;
            }
        }
        if changed {
            let live = ["5h", "7d"]
                .iter()
                .any(|k| is_rejected_status(at(m.get(*k), "status")));
            if !live {
                m.insert("exhausted_at".into(), Value::Null);
            }
        }
    }
    let mut oi = None;
    if let Some(w) = wipe_elapsed_window(at(unified, "7d_oi"), now) {
        oi = Some(w);
        changed = true;
    }
    (next, oi, changed)
}

/// `listQuotaFromHeaders(unified, { now })`.
pub fn list_quota_from_headers(unified: Option<&Value>, now: f64) -> Value {
    let (headers, oi_wiped, _) = wipe_elapsed_header_windows(unified, now);
    let wiped = if truthy(headers.as_ref()) {
        headers.clone().unwrap_or_default()
    } else if truthy(at(unified, "headers")) {
        at(unified, "headers").cloned().unwrap_or_default()
    } else {
        json!({})
    };
    let mut view = super::js::clone_obj(unified);
    view.insert("headers".into(), wiped.clone());
    let view = Value::Object(view);
    let w5 = header_window_or_empty(Some(&view), "5h", now);
    let w7 = header_window_or_empty(Some(&view), "7d", now);
    let oi = oi_wiped
        .or_else(|| at(unified, "7d_oi").filter(|v| present(Some(v))).cloned())
        .or_else(|| wiped.get("7d_oi").filter(|v| !v.is_null()).cloned())
        .unwrap_or_else(|| json!({}));
    let n_or_null = |v: Option<&Value>| {
        if present(v) {
            num(number(v))
        } else {
            Value::Null
        }
    };
    let or_null = |v: Option<&Value>| super::js::or_null(&[v]);
    json!({
        "utilization_5h": n_or_null(w5.get("utilization")),
        "utilization_7d": n_or_null(w7.get("utilization")),
        "status_5h": or_null(w5.get("status")),
        "status_7d": or_null(w7.get("status")),
        "reset_5h": or_null(w5.get("reset")),
        "reset_7d": or_null(w7.get("reset")),
        "utilization_7d_oi": n_or_null(oi.get("utilization")),
        "status_7d_oi": or_null(oi.get("status")),
        "reset_7d_oi": or_null(oi.get("reset")),
        "5h": w5,
        "7d": w7,
    })
}

fn util_ratio_qw(v: Option<&Value>) -> Option<f64> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        _ => {
            let n = number(v);
            if !n.is_finite() || n < 0.0 {
                return None;
            }
            Some(if n > 1.5 { n / 100.0 } else { n })
        }
    }
}

fn is_percent_reading(v: Option<&Value>) -> bool {
    let n = number(v);
    n.is_finite() && n > 1.5
}

/// `headerHardBlocked(unified, key, now)`.
pub fn header_hard_blocked(unified: Option<&Value>, key: &str, now: f64) -> bool {
    let h = header_window(unified, key);
    if !is_rejected_status(h.get("status")) {
        return false;
    }
    let ratio = util_ratio_qw(h.get("utilization"));
    if is_percent_reading(h.get("utilization")) && ratio.is_some_and(|r| r < 1.0) {
        return false;
    }
    let reset_ms = parse_reset_ms(h.get("reset"));
    if reset_ms.is_finite() && reset_ms <= now {
        return false;
    }
    if no_reset_reject_expired(unified, key, now) {
        return false;
    }
    true
}

fn is_limited(status: Option<&Value>, utilization: Option<&Value>) -> bool {
    let ratio = util_ratio_qw(utilization);
    if is_percent_reading(utilization) && ratio.is_some_and(|r| r < 1.0) {
        return false;
    }
    let s = string_or_empty(status).to_lowercase();
    if s == "rejected" || s == "rate_limited" {
        return true;
    }
    ratio.is_some_and(|r| r >= 1.0)
}

fn cleared(w: Option<&Value>, reason: &str) -> Value {
    json!({
        "utilization": 0,
        "status": "active",
        "reset": coalesce(&[at(w, "reset")]).cloned().unwrap_or(Value::Null),
        "stale": true,
        "stale_reason": reason,
    })
}

/// `effectiveRateWindow(window, { now, lastUsedAt, source, durationMs })`.
pub fn effective_rate_window(
    w: &Value,
    now: f64,
    last_used_at: Option<&Value>,
    source: Option<&str>,
    duration_ms: f64,
) -> Value {
    let wv = Some(w);
    let utilization = if present(at(wv, "utilization")) {
        Some(number(at(wv, "utilization")))
    } else {
        None
    };
    let status = coalesce(&[at(wv, "status")])
        .cloned()
        .unwrap_or(Value::Null);
    let reset_ms = parse_reset_ms(at(wv, "reset"));
    if reset_ms.is_finite() && reset_ms <= now {
        return cleared(wv, "reset_elapsed");
    }
    let util_out = || match utilization {
        Some(u) if u.is_finite() => num(u),
        _ => coalesce(&[at(wv, "utilization")])
            .cloned()
            .unwrap_or(Value::Null),
    };
    let keep = || {
        json!({
            "utilization": util_out(),
            "status": status.clone(),
            "reset": coalesce(&[at(wv, "reset")]).cloned().unwrap_or(Value::Null),
            "stale": false,
        })
    };
    if !is_limited(Some(&status), at(wv, "utilization")) {
        return keep();
    }
    let from_probe = matches!(source, Some("vm-oauth-usage" | "official-cc-usage"));
    if !from_probe {
        return keep();
    }
    let used_at = parse_used_at_ms(last_used_at);
    let window_start = if reset_ms.is_finite() {
        reset_ms - duration_ms
    } else {
        f64::NAN
    };
    if window_start.is_finite() && used_at != 0.0 && used_at < window_start {
        return cleared(wv, "probe_no_in_window_usage");
    }
    keep()
}

/// `isOfficialWindowLimited(window, { now })`.
pub fn is_official_window_limited(w: Option<&Value>, now: f64) -> bool {
    if !is_limited(at(w, "status"), at(w, "utilization")) {
        return false;
    }
    let reset_ms = parse_reset_ms(at(w, "reset"));
    !(reset_ms.is_finite() && reset_ms <= now)
}

/// `toPercentUsed(value)`.
pub fn to_percent_used(v: Option<&Value>) -> Option<f64> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        _ => {
            let n = number(v);
            if !n.is_finite() {
                return None;
            }
            if n < 0.0 {
                return Some(0.0);
            }
            if n <= 1.0 {
                return Some(round(n * 10000.0) / 100.0);
            }
            if n > 100.0 {
                return Some(100.0);
            }
            Some(n)
        }
    }
}

// ------------------------------------------------------------------------------ quota-gate.mjs

pub const GATE_OPEN: &str = "open";
pub const GATE_DRAINING: &str = "draining";
pub const GATE_GATED: &str = "gated";

#[derive(Clone, Copy, Debug)]
pub struct Gate {
    pub band: f64,
    pub overshoot: f64,
}

pub fn critical_band_of(q: Option<&Value>) -> f64 {
    let n = number(at(q, "critical_band"));
    if n.is_finite() && (0.0..=0.5).contains(&n) {
        n
    } else {
        0.05
    }
}

pub fn gate_overshoot_of(q: Option<&Value>) -> f64 {
    let raw = at(q, "gate_overshoot");
    if !present(raw) || raw.and_then(Value::as_str) == Some("") {
        return 0.05;
    }
    let n = number(raw);
    if n.is_finite() && (0.0..=0.1).contains(&n) {
        n
    } else {
        0.05
    }
}

pub fn quota_gate_of(q: Option<&Value>) -> Gate {
    Gate {
        band: critical_band_of(q),
        overshoot: gate_overshoot_of(q),
    }
}

/// `gateZone(util, limit, gate)`.
pub fn gate_zone(util: f64, limit: f64, g: Gate) -> &'static str {
    // Node `!(limit > 0) || !(util > 0)`: NaN counts as not positive.
    let positive = |n: f64| n.partial_cmp(&0.0) == Some(std::cmp::Ordering::Greater);
    if !positive(limit) || !positive(util) {
        return GATE_OPEN;
    }
    if util + 1e-9 >= limit + g.overshoot {
        return GATE_GATED;
    }
    if util + 1e-9 >= limit - g.band {
        return GATE_DRAINING;
    }
    GATE_OPEN
}

// ----------------------------------------------------------------------------- quota-tiers.mjs

fn tier_defaults(key: &str) -> Value {
    match key {
        "max" => json!({
            "max_concurrency": vm2_core::routing::capacity::STANDARD["anthropic_max"]["max_concurrency"], "max_rpm": 0, "limit_5h": 0.95, "limit_7d": 0.95,
            "safety_ratio": 0.95, "weekly_safety_ratio": 0.95, "warn_ratio": 0.85
        }),
        _ => json!({
            "max_concurrency": vm2_core::routing::capacity::STANDARD["anthropic_pro"]["max_concurrency"], "max_rpm": 0, "limit_5h": 0.85, "limit_7d": 0.8,
            "safety_ratio": 0.85, "weekly_safety_ratio": 0.8, "warn_ratio": 0.75
        }),
    }
}

fn clamp_ratio(v: Option<&Value>, fallback: f64) -> f64 {
    let n = number(v);
    if !n.is_finite() {
        return fallback;
    }
    n.clamp(0.3, 1.0)
}

fn clamp_concurrency(v: Option<&Value>, fallback: f64) -> f64 {
    let n = number(v);
    if !n.is_finite() || n < 0.0 {
        return fallback;
    }
    round(n).min(256.0)
}

fn clamp_rpm(v: Option<&Value>, fallback: f64) -> f64 {
    let n = number(v);
    if !n.is_finite() || n < 0.0 {
        return fallback;
    }
    round(n).min(1e6)
}

/// One normalized tier (`normalizeTiers(raw)[key]`).
fn normalize_tier(raw: Option<&Value>, key: &str) -> Value {
    let t = match at(raw, key) {
        Some(v @ Value::Object(_)) => Some(v),
        _ => None,
    };
    let base = tier_defaults(key);
    let b = |k: &str| base[k].as_f64().unwrap_or(0.0);
    let limit5 = clamp_ratio(
        coalesce(&[at(t, "limit_5h"), at(t, "safety_ratio")]),
        b("limit_5h"),
    );
    let limit7 = clamp_ratio(
        coalesce(&[
            at(t, "limit_7d"),
            at(t, "weekly_safety_ratio"),
            at(t, "weekly_ratio"),
        ]),
        b("limit_7d"),
    );
    let mut warn = clamp_ratio(at(t, "warn_ratio"), b("warn_ratio"));
    if warn > limit5 {
        warn = limit5;
    }
    json!({
        "max_concurrency": num(clamp_concurrency(at(t, "max_concurrency"), b("max_concurrency"))),
        "max_rpm": num(clamp_rpm(at(t, "max_rpm"), b("max_rpm"))),
        "limit_5h": num(limit5),
        "limit_7d": num(limit7),
        "safety_ratio": num(limit5),
        "weekly_safety_ratio": num(limit7),
        "warn_ratio": num(warn),
    })
}

fn resolve_tier_key(tier: &str) -> &'static str {
    match tier.to_lowercase().as_str() {
        "pro" => "pro",
        "max" => "max",
        _ => "default",
    }
}

/// `resolveTierPolicy({ tiers }, tier)`.
pub fn resolve_tier_policy(tiers: Option<&Value>, tier: &str) -> Value {
    let raw = match tiers {
        Some(v @ Value::Object(_)) => Some(v),
        _ => None,
    };
    normalize_tier(raw, resolve_tier_key(tier))
}

// ----------------------------------------------------------------------- vm-quota-override.mjs

const QUOTA_FIELDS: [&str; 7] = [
    "limit_5h",
    "limit_7d",
    "block_on_5h",
    "block_on_7d",
    "weekly_split",
    "daily_session_limit",
    "daily_image_limit",
];

fn parse_quota_field(key: &str, v: &Value) -> Option<Value> {
    match key {
        "block_on_5h" | "block_on_7d" | "weekly_split" => v.as_bool().map(Value::Bool),
        "daily_session_limit" | "daily_image_limit" => match v {
            Value::Number(n) => {
                let f = n.as_f64()?;
                (f.fract() == 0.0 && (0.0..=100_000.0).contains(&f)).then(|| num(f))
            }
            _ => None,
        },
        _ => match v {
            Value::Number(n) => {
                let f = n.as_f64()?;
                (f.is_finite() && (0.3..=1.0).contains(&f)).then(|| v.clone())
            }
            _ => None,
        },
    }
}

/// `vmQuotaOverrideOf(vm)` (reads `policy.quota ?? quota_override`).
pub fn vm_quota_override_of(vm: Option<&Value>) -> Option<Value> {
    let raw = coalesce(&[path(vm, &["policy", "quota"]), at(vm, "quota_override")]);
    let Some(Value::Object(m)) = raw else {
        return None;
    };
    let mut out = Obj::new();
    for key in QUOTA_FIELDS {
        match m.get(key) {
            None | Some(Value::Null) => continue,
            Some(v) => {
                if let Some(p) = parse_quota_field(key, v) {
                    out.set(key, p);
                }
            }
        }
    }
    if out.0.is_empty() {
        None
    } else {
        Some(out.build())
    }
}

/// `applyVmQuotaPolicy(policy, override)`.
pub fn apply_vm_quota_policy(policy: &Value, ov: Option<&Value>) -> Value {
    let Some(ov) = ov else {
        return policy.clone();
    };
    let mut next = super::js::clone_obj(Some(policy));
    if let Some(l5) = ov.get("limit_5h").filter(|v| !v.is_null()) {
        next.insert("limit_5h".into(), l5.clone());
        next.insert("safety_ratio".into(), l5.clone());
        if number(next.get("warn_ratio")) > number(Some(l5)) {
            next.insert("warn_ratio".into(), l5.clone());
        }
    }
    if let Some(l7) = ov.get("limit_7d").filter(|v| !v.is_null()) {
        next.insert("limit_7d".into(), l7.clone());
        next.insert("weekly_safety_ratio".into(), l7.clone());
    }
    if let Some(d) = ov.get("daily_session_limit").filter(|v| !v.is_null()) {
        next.insert("daily_session_limit".into(), d.clone());
    }
    if let Some(d) = ov.get("daily_image_limit").filter(|v| !v.is_null()) {
        next.insert("daily_image_limit".into(), d.clone());
    }
    Value::Object(next)
}

/// `applyVmQuotaConfig(quota, override)`.
pub fn apply_vm_quota_config(quota: Option<&Value>, ov: Option<&Value>) -> Value {
    let base = match quota {
        Some(v @ Value::Object(_)) => v.clone(),
        _ => json!({}),
    };
    let Some(ov) = ov else {
        return base;
    };
    let mut next = super::js::clone_obj(Some(&base));
    for k in ["block_on_5h", "block_on_7d"] {
        if let Some(v) = ov.get(k).filter(|v| !v.is_null()) {
            next.insert(k.into(), v.clone());
        }
    }
    if let Some(ws) = ov.get("weekly_split").filter(|v| !v.is_null()) {
        let mut m = match base.get("weekly_split") {
            Some(Value::Object(m)) => m.clone(),
            _ => serde_json::Map::new(),
        };
        m.insert("enabled".into(), ws.clone());
        next.insert("weekly_split".into(), Value::Object(m));
    }
    if let Some(d) = ov.get("daily_session_limit").filter(|v| !v.is_null()) {
        next.insert("daily_session_limit".into(), d.clone());
    }
    if let Some(d) = ov.get("daily_image_limit").filter(|v| !v.is_null()) {
        next.insert("daily_image_limit".into(), d.clone());
    }
    Value::Object(next)
}

fn clean_daily_session_limit(v: Option<&Value>) -> Option<f64> {
    let f = v?.as_f64()?;
    (f.fract() == 0.0 && (0.0..=100_000.0).contains(&f)).then_some(f)
}

/// `vmQuotaView(policy, quota, { daily_session_limit })`.
pub fn vm_quota_view(policy: &Value, quota: &Value, extra_limit: f64) -> Value {
    let extra = clean_daily_session_limit(Some(&num(extra_limit)));
    let dsl = clean_daily_session_limit(quota.get("daily_session_limit"))
        .or_else(|| clean_daily_session_limit(policy.get("daily_session_limit")))
        .or(extra)
        .unwrap_or(0.0);
    json!({
        "limit_5h": num(number(coalesce(&[policy.get("limit_5h"), policy.get("safety_ratio")]).or(Some(&json!(0.85))))),
        "limit_7d": num(number(coalesce(&[policy.get("limit_7d"), policy.get("weekly_safety_ratio")]).or(Some(&json!(0.8))))),
        "block_on_5h": quota.get("block_on_5h") != Some(&Value::Bool(false)),
        "block_on_7d": quota.get("block_on_7d") != Some(&Value::Bool(false)),
        "weekly_split": weekly_split_config(Some(quota)).0,
        "daily_session_limit": num(dsl),
    })
}

// --------------------------------------------------------------------------- weekly-split.mjs

/// `weeklySplitConfig(quota)` → `(enabled, fable_share)`.
pub fn weekly_split_config(q: Option<&Value>) -> (bool, f64) {
    let raw = match at(q, "weekly_split") {
        Some(v @ Value::Object(_)) => Some(v),
        _ => None,
    };
    let enabled = at(raw, "enabled") == Some(&Value::Bool(true));
    let share = match at(raw, "fable_share") {
        Some(Value::Number(n)) => n.as_f64().filter(|f| (0.0..=1.0).contains(f)),
        _ => None,
    }
    .unwrap_or(0.5);
    (enabled, share)
}

fn normalize_util(v: Option<&Value>) -> Option<f64> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        _ => {
            let x = number(v);
            if !x.is_finite() {
                return None;
            }
            let x = if x > 1.5 { x / 100.0 } else { x };
            Some(x.clamp(0.0, 1.0))
        }
    }
}

/// `publicWeeklySplit(computeWeeklySplit(...))` (null when disabled).
pub fn public_weekly_split(
    enabled: bool,
    share: f64,
    u7: Option<&Value>,
    u_oi: Option<&Value>,
    status_oi: Option<&Value>,
) -> Option<Value> {
    if !enabled {
        return None;
    }
    let u7 = normalize_util(u7).unwrap_or(0.0);
    let u_oi = normalize_util(u_oi).unwrap_or(0.0);
    let oi_rejected = matches!(
        string_or_empty(status_oi).to_lowercase().as_str(),
        "rejected" | "rate_limited"
    );
    let fable_used = share.min((u_oi * share).max(0.0));
    let regular_used = 1f64.min((u7 - fable_used).max(0.0));
    let fable_remain = (share - fable_used).max(0.0);
    let regular_remain = ((1.0 - share) - regular_used).max(0.0);
    let fable_blocked = fable_remain <= 1e-9 || oi_rejected || u_oi >= 1.0;
    let regular_blocked = regular_remain <= 1e-9;
    let mode = if regular_blocked {
        "fable_only"
    } else if fable_blocked {
        "regular_only"
    } else {
        "open"
    };
    Some(json!({
        "enabled": true,
        "fable_share": num(share),
        "fable_used_weekly": num(fable_used),
        "regular_used_weekly": num(regular_used),
        "fable_remain_weekly": num(fable_remain),
        "regular_remain_weekly": num(regular_remain),
        "mode": mode,
    }))
}

// ---------------------------------------------------------------------------- claude-tier.mjs

fn norm_oi_util(v: Option<&Value>) -> Option<f64> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        _ => {
            let n = number(v);
            if !n.is_finite() {
                return None;
            }
            Some(if n > 1.5 { n / 100.0 } else { n })
        }
    }
}

/// `isInventedFableWindow(fb, quota)` (crs-usage-probe.mjs:230).
fn is_invented_fable_window(fb: Option<&Value>, q: &Value) -> bool {
    let st = number_or0(at(fb, "status"));
    if truthy(at(fb, "ok")) {
        return false;
    }
    if st != 429.0 && !truthy(at(fb, "limited")) {
        return false;
    }
    let oi = norm_oi_util(coalesce(&[
        q.get("utilization_7d_oi"),
        path(Some(q), &["7d_oi", "utilization"]),
    ]));
    let reset = or(&[q.get("reset_7d_oi"), path(Some(q), &["7d_oi", "reset"])]);
    if oi.is_none() && !truthy(reset) {
        return true;
    }
    oi.is_some_and(|o| o >= 1.0) && !truthy(reset)
}

fn number_or0(v: Option<&Value>) -> f64 {
    super::js::number_or0(v)
}

fn tier_quota_view(vm: &Value, quota: &Value) -> Value {
    json!({
        "utilization_7d_oi": coalesce(&[quota.get("utilization_7d_oi"), vm.get("utilization_7d_oi")]).cloned(),
        "reset_7d_oi": or(&[quota.get("reset_7d_oi"), vm.get("reset_7d_oi")]).cloned(),
        "status_7d_oi": or(&[quota.get("status_7d_oi"), vm.get("status_7d_oi")]).cloned(),
        "7d_oi": or(&[quota.get("7d_oi"), vm.get("7d_oi")]).cloned(),
        "usage_has_fable": coalesce(&[quota.get("usage_has_fable"), vm.get("usage_has_fable")]).cloned(),
    })
}

fn has_claude_fable_usage(vm: &Value, quota: &Value) -> bool {
    let q = tier_quota_view(vm, quota);
    if present(q.get("usage_has_fable")) {
        return q.get("usage_has_fable") == Some(&Value::Bool(true));
    }
    let fb = or(&[quota.get("fable"), vm.get("fable")]);
    let oi = q.get("7d_oi");
    let has_oi = present(q.get("utilization_7d_oi"))
        || truthy(q.get("reset_7d_oi"))
        || truthy(q.get("status_7d_oi"))
        || present(at(oi, "utilization"))
        || truthy(at(oi, "reset"))
        || truthy(at(oi, "resets_at"))
        || truthy(at(oi, "status"));
    if !has_oi {
        return false;
    }
    let fb_obj = if truthy(fb) { fb } else { None };
    !is_invented_fable_window(fb_obj, &q)
}

pub fn is_pro_rate_limit_tier(tier: Option<&Value>) -> bool {
    trim(&string_or_empty(tier)).to_lowercase() == "default_claude_ai"
}

/// `inferClaudeTier(vm, quota).key`.
pub fn infer_claude_tier(vm: &Value, quota: &Value) -> &'static str {
    let has_token = truthy(vm.get("has_token")) || truthy(vm.get("has_access"));
    if !has_token {
        return "none";
    }
    let is_profile = |r: &Value| {
        r.get("account_tier_source").and_then(Value::as_str) == Some("profile")
            && matches!(
                r.get("account_tier").and_then(Value::as_str),
                Some("pro" | "max")
            )
    };
    let profile = if is_profile(vm) {
        Some(vm)
    } else if is_profile(quota) {
        Some(quota)
    } else {
        None
    };
    match profile
        .and_then(|p| p.get("account_tier"))
        .and_then(Value::as_str)
    {
        Some("pro") => return "pro",
        Some("max") => return "max",
        _ => {}
    }
    let q = tier_quota_view(vm, quota);
    if q.get("usage_has_fable") == Some(&Value::Bool(false)) {
        return "pro";
    }
    if is_pro_rate_limit_tier(or(&[
        vm.get("rate_limit_tier"),
        quota.get("rate_limit_tier"),
    ])) {
        return "pro";
    }
    let stored =
        string_or_empty(or(&[vm.get("account_tier"), quota.get("account_tier")])).to_lowercase();
    if has_claude_fable_usage(vm, quota) || stored == "max" {
        return "max";
    }
    "pro"
}

// ------------------------------------------------------------------------- credential-weight.mjs

fn normalized_manual_level(v: Option<&Value>) -> Option<f64> {
    match v {
        None | Some(Value::Null) => return None,
        Some(Value::String(s)) if s.is_empty() => return None,
        _ => {}
    }
    if trim(&string(v)).to_lowercase() == "auto" {
        return None;
    }
    let level = number(v);
    (level.fract() == 0.0 && (1.0..=10.0).contains(&level)).then_some(level)
}

/// `manualScheduleLevelOf(vm)` (raw record: `policy.priority`).
pub fn manual_schedule_level_of(vm: Option<&Value>) -> Option<f64> {
    normalized_manual_level(path(vm, &["policy", "priority"]))
}

fn weekly_reset_at(unified: Option<&Value>, now: f64) -> Value {
    let header = header_window_or_empty(unified, "7d", now);
    let hr = coalesce(&[header.get("reset"), header.get("resets_at")])
        .cloned()
        .unwrap_or(Value::Null);
    if parse_reset_ms(Some(&hr)) > now {
        return hr;
    }
    let official = official_window(unified, "7d");
    let or_ = coalesce(&[official.get("reset"), official.get("resets_at")])
        .cloned()
        .unwrap_or(Value::Null);
    if parse_reset_ms(Some(&or_)) > now {
        or_
    } else {
        Value::Null
    }
}

/// Automatic schedule level (`1..=7`) from a future reset timestamp in ms
/// (`7 - floor((reset - now) / 24h)`). Returns `1` when `reset_priority` is off or reset is unknown/elapsed.
pub fn automatic_schedule_level_from_ms(
    reset_ms: Option<f64>,
    reset_priority: bool,
    now: f64,
) -> f64 {
    if !reset_priority {
        return 1.0;
    }
    let Some(ms) = reset_ms.filter(|ms| ms.is_finite() && *ms > now) else {
        return 1.0;
    };
    let full_days = ((ms - now) / 86_400_000.0).floor();
    (7.0 - full_days).clamp(1.0, 7.0)
}

/// Extract a Codex / OpenAI slot's 7-day quota reset timestamp (epoch ms) from summary,
/// `codex_usage` (`limits` / `quota` / `windows`), or raw `codex.extra` fields.
/// Prefers the first valid future (`> now`) candidate so a stale expired `vm.reset_7d` cannot
/// shadow a fresh `codex_usage` reading.
pub fn codex_weekly_reset_ms(vm: &Value, now: f64) -> Option<f64> {
    let v = Some(vm);
    fn win_7d(arr: Option<&Value>) -> Option<&Value> {
        arr.and_then(Value::as_array)?
            .iter()
            .find(|w| w.get("id").and_then(Value::as_str) == Some("7d"))
            .and_then(|w| w.get("reset_at"))
    }
    fn extra_7d_reset(extra: Option<&Value>) -> Option<&Value> {
        let m = extra.and_then(Value::as_object)?;
        let p_mins = m
            .get("codex_primary_window_minutes")
            .and_then(Value::as_f64);
        let s_mins = m
            .get("codex_secondary_window_minutes")
            .and_then(Value::as_f64);
        if p_mins == Some(10080.0) {
            if let Some(r) = m.get("codex_primary_reset_at").filter(|v| !v.is_null()) {
                return Some(r);
            }
        }
        if s_mins == Some(10080.0) {
            if let Some(r) = m.get("codex_secondary_reset_at").filter(|v| !v.is_null()) {
                return Some(r);
            }
        }
        if let Some(r) = m.get("codex_7d_reset_at").filter(|v| !v.is_null()) {
            return Some(r);
        }
        if p_mins.is_none() && s_mins != Some(10080.0) {
            if let Some(r) = m.get("codex_primary_reset_at").filter(|v| !v.is_null()) {
                return Some(r);
            }
        }
        if s_mins.is_none() && p_mins == Some(300.0) {
            if let Some(r) = m
                .get("codex_secondary_reset_at")
                .or_else(|| m.get("secondary_reset_at"))
                .filter(|v| !v.is_null())
            {
                return Some(r);
            }
        }
        None
    }
    let candidates = [
        v.and_then(|o| o.get("reset_7d")),
        path(v, &["codex_usage", "limits", "reset_7d_at"]),
        path(v, &["codex_usage", "quota", "reset_7d"]),
        win_7d(path(v, &["codex_usage", "windows"])),
        path(v, &["codex", "usage", "limits", "reset_7d_at"]),
        path(v, &["codex", "usage", "quota", "reset_7d"]),
        win_7d(path(v, &["codex", "usage", "windows"])),
        extra_7d_reset(path(v, &["codex", "extra"])),
        extra_7d_reset(v.and_then(|o| o.get("codex_extra"))),
    ];
    let mut fallback: Option<f64> = None;
    for c in candidates {
        let ms = parse_reset_ms(c);
        if ms.is_finite() && ms > 0.0 {
            if ms > now {
                return Some(ms);
            }
            if fallback.is_none() {
                fallback = Some(ms);
            }
        }
    }
    fallback
}

static GEMINI_DEDICATED_QUOTA_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(
    || {
        regex::Regex::new(
            r"(?i)(?:^|[^a-z0-9])(?:3p|third[ _-]party|anthropic|openai|claude|gpt|argon)(?:[^a-z0-9]|$)",
        )
        .expect("gemini dedicated regex")
    },
);

fn gemini_window_period(win: &Value) -> Option<&'static str> {
    let p = trim(&string_or_empty(or(&[
        win.get("period"),
        win.get("window"),
    ])))
    .to_ascii_lowercase();
    match p.as_str() {
        "5h" | "5hr" | "300m" => return Some("5h"),
        "weekly" | "week" | "7d" | "1w" | "168h" => return Some("weekly"),
        _ => {}
    }
    let id = trim(&string_or_empty(win.get("id"))).to_ascii_lowercase();
    if id.ends_with("-5h") || id.ends_with("_5h") {
        Some("5h")
    } else if id.ends_with("-weekly")
        || id.ends_with("_weekly")
        || id.ends_with("-7d")
        || id.ends_with("_7d")
    {
        Some("weekly")
    } else {
        None
    }
}

/// Extract a Gemini environment's automatic weight reset timestamp (epoch ms), preferring weekly /
/// long-horizon (> 6h) future resets before falling back to the earliest future quota reset.
/// Aligned with `vm2_schedcfg::tier::resolve_gemini_auto_reset_at_ms`.
pub fn gemini_auto_reset_ms(env: &Value, now: f64) -> Option<f64> {
    const LONG_HORIZON_MS: f64 = 6.0 * 3_600_000.0;
    let e = Some(env);
    let push_min = |slot: &mut Option<f64>, raw: Option<&Value>| {
        let ms = parse_reset_ms(raw);
        if ms.is_finite() && ms > now {
            let f = ms.floor();
            *slot = Some(slot.map_or(f, |cur: f64| cur.min(f)));
        }
    };
    let is_dedicated = |text: &str| GEMINI_DEDICATED_QUOTA_RE.is_match(text);

    let mut weekly_shared: Option<f64> = None;
    let mut weekly_any: Option<f64> = None;
    let mut long_shared: Option<f64> = None;
    let mut long_any: Option<f64> = None;
    let mut earliest: Option<f64> = None;

    push_min(&mut weekly_shared, env.get("reset_7d"));
    let account = env.get("account");
    push_min(&mut weekly_shared, at(account, "reset_7d"));
    if let Some(Value::Array(groups)) = path(e, &["account", "quota_groups"]) {
        for group in groups {
            if !group.is_object() {
                continue;
            }
            let (group_name, windows): (&str, Vec<&Value>) = match group.get("windows") {
                Some(Value::Array(ws)) => (
                    group.get("name").and_then(Value::as_str).unwrap_or(""),
                    ws.iter().collect(),
                ),
                _ if group
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty()) =>
                {
                    (
                        group.get("group").and_then(Value::as_str).unwrap_or(""),
                        vec![group],
                    )
                }
                _ => continue,
            };
            for win in windows {
                if !win.is_object() {
                    continue;
                }
                let raw_reset = win.get("reset_at");
                let ms = parse_reset_ms(raw_reset);
                if !ms.is_finite() || ms <= now {
                    continue;
                }
                push_min(&mut earliest, raw_reset);
                let period = gemini_window_period(win);
                let id = win.get("id").and_then(Value::as_str).unwrap_or("");
                if period == Some("weekly") {
                    let shared = id.eq_ignore_ascii_case("gemini-weekly")
                        || (!is_dedicated(group_name) && !is_dedicated(id));
                    if shared {
                        push_min(&mut weekly_shared, raw_reset);
                    } else {
                        push_min(&mut weekly_any, raw_reset);
                    }
                } else if period != Some("5h") && ms - now > LONG_HORIZON_MS {
                    if !is_dedicated(group_name) && !is_dedicated(id) {
                        push_min(&mut long_shared, raw_reset);
                    } else {
                        push_min(&mut long_any, raw_reset);
                    }
                }
            }
        }
    }
    if let Some(ms) = weekly_shared.or(weekly_any) {
        return Some(ms);
    }

    if let Some(Value::Array(qs)) = at(account, "quotas") {
        for q in qs {
            let ms = parse_reset_ms(q.get("reset_at"));
            if !ms.is_finite() || ms <= now {
                continue;
            }
            push_min(&mut earliest, q.get("reset_at"));
            if ms - now > LONG_HORIZON_MS {
                let model = q.get("model").and_then(Value::as_str).unwrap_or("");
                if model.to_ascii_lowercase().starts_with("gemini-") && !is_dedicated(model) {
                    push_min(&mut long_shared, q.get("reset_at"));
                } else {
                    push_min(&mut long_any, q.get("reset_at"));
                }
            }
        }
    }
    if let Some(ms) = long_shared.or(long_any) {
        return Some(ms);
    }

    push_min(&mut earliest, path(e, &["account", "quota", "reset_at"]));
    push_min(&mut earliest, env.get("quota_reset_at"));
    push_min(&mut earliest, env.get("reset_at"));
    earliest
}

/// `resolveCredentialScheduleLevel({ manualLevel, unified, resetAt, resetPriority })` → `(level, mode)`.
pub fn resolve_credential_schedule_level_with_reset(
    manual: Option<&Value>,
    unified: Option<&Value>,
    explicit_reset_ms: Option<f64>,
    fallback_reset_ms: Option<f64>,
    reset_priority: bool,
    now: f64,
) -> (f64, &'static str) {
    if let Some(m) = normalized_manual_level(manual) {
        return (m, "manual");
    }
    if !reset_priority {
        return (1.0, "auto");
    }
    let reset_ms = explicit_reset_ms
        .filter(|ms| ms.is_finite() && *ms > now)
        .or_else(|| {
            let u = weekly_reset_at(unified, now);
            let ms = parse_reset_ms(Some(&u));
            (ms.is_finite() && ms > now).then_some(ms)
        })
        .or_else(|| fallback_reset_ms.filter(|ms| ms.is_finite() && *ms > now));
    (
        automatic_schedule_level_from_ms(reset_ms, reset_priority, now),
        "auto",
    )
}

/// `resolveCredentialScheduleLevel({ manualLevel, unified, resetPriority })` → `(level, mode)`.
pub fn resolve_credential_schedule_level(
    manual: Option<&Value>,
    unified: Option<&Value>,
    reset_priority: bool,
    now: f64,
) -> (f64, &'static str) {
    resolve_credential_schedule_level_with_reset(manual, unified, None, None, reset_priority, now)
}

// -------------------------------------------------------------------------- slot-model-gate.mjs

/// `resolveSlotTier(vm, account)` (vm = the listVms summary).
fn resolve_slot_tier(vm: &Value, account: Option<&Value>) -> &'static str {
    let vm_plan = if truthy(path(Some(vm), &["claude", "account_tier"])) {
        vm.get("claude").unwrap_or(vm)
    } else {
        vm
    };
    let is_profile = |r: &Value| {
        r.get("account_tier_source").and_then(Value::as_str) == Some("profile")
            && matches!(
                r.get("account_tier").and_then(Value::as_str),
                Some("pro" | "max")
            )
    };
    if is_profile(vm_plan) {
        return if vm_plan.get("account_tier").and_then(Value::as_str) == Some("max") {
            "max"
        } else {
            "pro"
        };
    }
    let unified = match at(account, "unified") {
        Some(v @ Value::Object(_)) => Some(v),
        _ => None,
    };
    let fable = or(&[
        at(unified, "fable"),
        path(Some(vm), &["claude", "fable"]),
        vm.get("fable"),
    ])
    .cloned()
    .filter(|v| truthy(Some(v)))
    .unwrap_or_else(|| json!({}));
    let tier = or(&[
        at(unified, "account_tier"),
        path(Some(vm), &["claude", "account_tier"]),
        vm.get("account_tier"),
    ])
    .cloned();
    let tier_source = if truthy(at(unified, "account_tier")) {
        at(unified, "account_tier_source").cloned()
    } else if truthy(path(Some(vm), &["claude", "account_tier"])) {
        path(Some(vm), &["claude", "account_tier_source"]).cloned()
    } else {
        vm.get("account_tier_source").cloned()
    };
    let quota = json!({
        "fable": fable,
        "utilization_7d_oi": coalesce(&[at(unified, "utilization_7d_oi"), path(unified, &["7d_oi", "utilization"]), vm.get("utilization_7d_oi")]).cloned(),
        "reset_7d_oi": or(&[at(unified, "reset_7d_oi"), path(unified, &["7d_oi", "reset"]), vm.get("reset_7d_oi")]).cloned(),
        "status_7d_oi": or(&[at(unified, "status_7d_oi"), path(unified, &["7d_oi", "status"]), vm.get("status_7d_oi")]).cloned(),
        "7d_oi": at(unified, "7d_oi").cloned(),
        "account_tier": tier,
        "account_tier_source": tier_source,
        "rate_limit_tier": super::js::or_null(&[path(Some(vm), &["claude", "rate_limit_tier"]), vm.get("rate_limit_tier"), at(unified, "rate_limit_tier")]),
        "usage_has_fable": super::js::coalesce_null(&[at(unified, "usage_has_fable"), vm.get("usage_has_fable")]),
    });
    if is_profile(&quota) {
        return if quota.get("account_tier").and_then(Value::as_str) == Some("max") {
            "max"
        } else {
            "pro"
        };
    }
    if string_or_empty(or(&[
        path(Some(vm), &["claude", "account_tier"]),
        vm.get("account_tier"),
    ]))
    .to_lowercase()
        == "pro"
        || string_or_empty(at(unified, "account_tier")).to_lowercase() == "pro"
    {
        return "pro";
    }
    let probe_vm = json!({
        "has_token": true,
        "account_tier": quota["account_tier"],
        "rate_limit_tier": quota["rate_limit_tier"],
        "fable": quota["fable"],
        "utilization_7d_oi": quota["utilization_7d_oi"],
        "reset_7d_oi": quota["reset_7d_oi"],
        "status_7d_oi": quota["status_7d_oi"],
        "usage_has_fable": quota["usage_has_fable"],
    });
    infer_claude_tier(&strip_nulls_for_undefined(probe_vm), &quota)
}

/// Fields built from `undefined` would be JSON `null` here; `inferClaudeTier` only tests them with
/// `??` / `||` / `!= null`, which treat null and undefined alike.
fn strip_nulls_for_undefined(v: Value) -> Value {
    v
}

/// `slotDeniesFableForPlan({ vm, account, fableRequiresMax })`.
pub fn slot_denies_fable_for_plan(vm: &Value, account: Option<&Value>, routing: &Value) -> bool {
    let requires = path(Some(routing), &["pool", "fable_requires_max"]) == Some(&Value::Bool(true));
    if !requires {
        return false;
    }
    resolve_slot_tier(vm, account) != "max"
}

// ------------------------------------------------------------------- panel-api.mjs quota view

fn active_fable_credits_required(u: Option<&Value>, now: f64) -> Value {
    let mark = at(u, "fable_credits_required");
    if !truthy(mark) {
        return Value::Null;
    }
    let until = date_parse(&string_or_empty(at(mark, "until"))).unwrap_or(f64::NAN);
    if !until.is_finite() || until <= now {
        return Value::Null;
    }
    let model = string(at(mark, "model"));
    let denied = number_or0(path(u, &["model_denied_until", &model]));
    if denied <= now {
        return Value::Null;
    }
    json!({
        "model": super::js::or_null(&[at(mark, "model")]),
        "at": super::js::or_null(&[at(mark, "at")]),
        "until": at(mark, "until").cloned().unwrap_or(Value::Null),
    })
}

fn quota_observation_window(w: Option<&Value>) -> Value {
    let Some(Value::Object(_)) = w else {
        return Value::Null;
    };
    let raw = at(w, "utilization");
    let value = if !present(raw) || raw.and_then(Value::as_str) == Some("") {
        None
    } else {
        Some(number(raw))
    };
    json!({
        "utilization": value.filter(|v| v.is_finite()).map(num).unwrap_or(Value::Null),
        "status": at(w, "status").filter(|v| v.is_string()).cloned().unwrap_or(Value::Null),
        "reset": super::js::or_null(&[at(w, "reset"), at(w, "resets_at")]),
        "sampled_at": super::js::or_null(&[at(w, "sampled_at")]),
        "stale": at(w, "stale") == Some(&Value::Bool(true)),
    })
}

fn quota_observations(u: Option<&Value>) -> Value {
    let official = at(u, "official");
    json!({
        "official": if truthy(official) {
            json!({
                "updated_at": super::js::or_null(&[at(official, "updated_at")]),
                "5h": quota_observation_window(at(official, "5h")),
                "7d": quota_observation_window(at(official, "7d")),
            })
        } else { Value::Null },
        "passive": {
            "5h": quota_observation_window(path(u, &["headers", "5h"])),
            "7d": quota_observation_window(path(u, &["headers", "7d"])),
        },
    })
}

/// `quotaFromAccount(acc, quotaConfig)` (panel-api.mjs:2441).
pub fn quota_from_account(acc: Option<&Value>, quota_config: Option<&Value>, now: f64) -> Value {
    let u_owned = match at(acc, "unified") {
        Some(v) if truthy(Some(v)) => v.clone(),
        _ => json!({}),
    };
    let u = Some(&u_owned);
    let listed = list_quota_from_headers(u, now);
    let sonnet = or(&[at(u, "seven_day_sonnet")])
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let oi = if present(listed.get("utilization_7d_oi"))
        || truthy(listed.get("status_7d_oi"))
        || truthy(listed.get("reset_7d_oi"))
    {
        json!({
            "utilization": listed["utilization_7d_oi"],
            "status": listed["status_7d_oi"],
            "reset": listed["reset_7d_oi"],
        })
    } else {
        at(u, "7d_oi")
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| json!({}))
    };
    let fable = super::js::or_null(&[at(u, "fable")]);
    let extra = super::js::or_null(&[at(u, "extra_usage")]);
    // Keep the reset, status and ratio from one window. Expired headers from
    // the previous cycle must not hide a fresh official reading or vice versa.
    let select = |key: &str| {
        let official = or(&[path(u, &["official", key]), at(u, key)]).unwrap_or(&Value::Null);
        let header = &listed[key];
        let expired = |w: &Value| w["stale"] == true || parse_reset_ms(w.get("reset")) <= now;
        let has_header = present(header.get("utilization")) && !expired(header);
        let observed = |source: &str| {
            parse_reset_ms(coalesce(&[
                u_owned[source][key].get("sampled_at"),
                u_owned["quota_observed_at"][source].get(key),
            ]))
        };
        let header_at = observed("headers");
        let official_at = observed("official");
        let limited = !expired(official)
            && is_official_window_limited(Some(official), now)
            && (!has_header
                || !header_at.is_finite()
                || !official_at.is_finite()
                || header_at < official_at);
        if limited {
            return (json!(1), json!("rejected"), official["reset"].clone());
        }
        // Older gateways wrote the newer probe only to official. Preserve a
        // conservative higher counter until a calibration actually replaces it.
        let advanced = official_at > header_at
            && util_ratio_qw(official.get("utilization"))
                > util_ratio_qw(header.get("utilization"));
        let sample =
            if (!has_header || advanced) && !expired(official) && window_has_data(Some(official)) {
                official
            } else {
                header
            };
        let used = util_ratio_qw(sample.get("utilization"))
            .map(num)
            .unwrap_or(Value::Null);
        (
            used,
            sample["status"].clone(),
            super::js::or_null(&[sample.get("reset"), sample.get("resets_at")]),
        )
    };
    let (u5, st5, reset5) = select("5h");
    let (u7, st7, reset7) = select("7d");
    let n_or_null = |v: Option<&Value>| {
        if present(v) {
            num(number(v))
        } else {
            Value::Null
        }
    };
    let u_oi = if present(oi.get("utilization")) {
        num(number(oi.get("utilization")))
    } else if present(at(Some(&fable), "utilization")) {
        num(number(at(Some(&fable), "utilization")))
    } else {
        Value::Null
    };
    let mut q = Obj::new();
    q.set("quota_observations", quota_observations(u))
        .set("utilization_5h", u5)
        .set("utilization_7d", u7.clone())
        .set(
            "utilization_7d_sonnet",
            n_or_null(sonnet.get("utilization")),
        )
        .set("utilization_7d_oi", u_oi.clone())
        .set("reset_5h", reset5)
        .set("reset_7d", reset7)
        .set(
            "reset_7d_sonnet",
            super::js::or_null(&[sonnet.get("reset")]),
        )
        .set(
            "reset_7d_oi",
            super::js::or_null(&[oi.get("reset"), listed.get("reset_7d_oi")]),
        )
        .set("status_5h", st5)
        .set("status_7d", st7)
        .set(
            "status_7d_sonnet",
            super::js::or_null(&[sonnet.get("status")]),
        )
        .set(
            "status_7d_oi",
            super::js::or_null(&[oi.get("status"), listed.get("status_7d_oi")]),
        )
        .set("extra_usage", extra)
        .set("fable", fable)
        .set(
            "last_probe",
            super::js::or_null(&[at(acc, "last_probe"), at(u, "last_probe")]),
        )
        .set(
            "last_probe_check",
            super::js::or_null(&[at(u, "last_probe_check")]),
        )
        .set(
            "probe_source",
            super::js::or_null(&[at(u, "source"), path(acc, &["last_probe", "source"])]),
        )
        .set("account_tier", super::js::or_null(&[at(u, "account_tier")]))
        .set(
            "account_tier_source",
            super::js::or_null(&[at(u, "account_tier_source")]),
        )
        .set(
            "usage_has_fable",
            super::js::coalesce_null(&[at(u, "usage_has_fable")]),
        )
        .set(
            "fable_credits_required",
            active_fable_credits_required(u, now),
        );
    let (enabled, share) = weekly_split_config(quota_config);
    let q_status_oi = q.0.get("status_7d_oi").cloned();
    if let Some(split) =
        public_weekly_split(enabled, share, Some(&u7), Some(&u_oi), q_status_oi.as_ref())
    {
        q.set("weekly_split", split);
    }
    q.build()
}

/// `hardBlockOf(state, now)`.
pub fn hard_block_of(state: Option<&Value>, now: f64) -> Option<(String, f64)> {
    if !truthy(state) {
        return None;
    }
    let rl = number_or0(at(state, "rate_limit_reset_at"));
    if rl > now {
        return Some(("rate_limited".into(), rl));
    }
    let ov = number_or0(at(state, "overload_until"));
    if ov > now {
        return Some(("overloaded".into(), ov));
    }
    None
}
