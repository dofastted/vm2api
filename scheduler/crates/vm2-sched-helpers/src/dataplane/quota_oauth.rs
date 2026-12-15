//! The pure, row-local part of `AccountQuota.ingestOAuthUsage` (pool/account-quota.mjs:1359-1683)
//! and crs-usage-probe.mjs, lifted byte for byte out of vm2-dataplane `quota::oauth` so the
//! control plane (usage probe / panel reset-credit path) does not need vm2-dataplane: the probe
//! result classifiers (`isOrganizationDisabledUsageResult`, `isFableCreditsRequiredMessage`,
//! `isFableTransportFailure`, `isFablePlanDenied`, `isInventedFableWindow`,
//! `isOfficialUsageRateLimited`), `checkResetWindowWrite`, `applyOfficialWindow` with
//! `statusFromProbeWindow`, and `resetGenerations` / `recordQuotaReset`. Values keep JS semantics
//! on the account JSON (truthiness, `Number()`, `Date.parse`).

use super::window::*;
use serde_json::{Map, Value, json};
use vm2_core::jscompat_local::json::num;
use vm2_core::jscompat_local::value::{to_js_string, to_number, truthy};
use vm2_jscompat::regexp::Re;

pub const FABLE_CREDITS_DENY_MS: f64 = 6.0 * 60.0 * 60_000.0;
/// Minimum post-inference settle age before an unconfirmed active query crosses the low-reading guard.
pub const ACTIVE_CALIBRATION_SETTLE_MS: f64 = 5.0 * 60_000.0;
const MAX_APPLIED_RESET_OPS: usize = 32;

static ORG_DISABLED: [Re; 5] = [
    Re::new(r"organization has been disabled", "i"),
    Re::new(r"oauth authentication is currently not allowed", "i"),
    Re::new(r"organization.*(?:blocked|banned|disabled)", "i"),
    Re::new(r"account_deactivated", "i"),
    Re::new(r"workspace_deactivated", "i"),
];
static FAST_MODE: Re = Re::new(r"\bfast (?:mode|request)", "i");
static FABLE_CREDITS: [Re; 2] = [
    Re::new(r"extra usage required", "i"),
    Re::new(r"usage credits? (?:are )?required", "i"),
];
static TRANSPORT0: Re = Re::new(
    r"SOCKS|transport|worker_error|upstream_transport|refusing SOCKS|socket",
    "i",
);
static TRANSPORT502: Re = Re::new(
    r"SOCKS|greeting|reset by peer|transport|worker_error|upstream_transport|refusing SOCKS",
    "i",
);
static OAUTH_AUTH: Re = Re::new(r"oauth|authentication", "i");
static PERMISSION: Re = Re::new(r"permission", "i");
static RATE_LIMITED_TEXT: Re = Re::new(
    r"rate limited|please try again later|too many requests",
    "i",
);

fn m(re: &Re, s: &str) -> bool {
    re.is_match(&s.encode_utf16().collect::<Vec<u16>>())
}

fn s_or_empty(v: Option<&Value>) -> String {
    if truthy(v) {
        to_js_string(v)
    } else {
        String::new()
    }
}

fn first<'a>(vals: &[Option<&'a Value>]) -> Option<&'a Value> {
    let mut last = None;
    for v in vals {
        if truthy(*v) {
            return *v;
        }
        last = *v;
    }
    last
}

fn nullish<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    nn(a).or(b)
}

fn num0(v: Option<&Value>) -> f64 {
    if truthy(v) { to_number(v) } else { 0.0 }
}

fn is_obj(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::Object(_)) | Some(Value::Array(_)))
}

/// `rejected` / `rate_limited` (pool/quota-window.mjs).
fn is_rejected_str(s: &str) -> bool {
    s == "rejected" || s == "rate_limited"
}

/// `officialUtilToExtra(v)`: a percent reading (> 1.5) becomes a ratio.
fn official_util_to_extra(v: Option<&Value>) -> Option<f64> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(x) => {
            let n = to_number(Some(x));
            if !n.is_finite() {
                None
            } else if n > 1.5 {
                Some(n / 100.0)
            } else {
                Some(n)
            }
        }
    }
}

/// `statusFromUtil(u)`.
fn status_from_util(u: f64) -> &'static str {
    let r = official_util_to_extra(Some(&num(u))).unwrap_or(0.0);
    let r = if r.is_nan() { 0.0 } else { r };
    if r >= 1.0 {
        "rate_limited"
    } else if r >= 0.85 {
        "warning"
    } else {
        "active"
    }
}

/// upstream-error-policy.mjs `isOrganizationDisabledText(text)`.
pub fn is_organization_disabled_text(text: Option<&Value>) -> bool {
    let blob = match text {
        Some(Value::String(s)) => s.clone(),
        other => s_or_empty(first(&[at(other, "message"), at(other, "error")])),
    };
    !blob.is_empty() && ORG_DISABLED.iter().any(|r| m(r, &blob))
}

/// `isOrganizationDisabledUsageResult(result)`.
pub fn is_organization_disabled_usage_result(r: &Value) -> bool {
    if r.get("ok") == Some(&Value::Bool(true)) || truthy(r.get("usage_scope_missing")) {
        return false;
    }
    let st = num0(first(&[r.get("usage_status"), r.get("status")]));
    if st != 400.0 && st != 401.0 && st != 403.0 {
        return false;
    }
    let text = first(&[
        r.get("usage_error"),
        r.get("error"),
        at(r.get("fable"), "error"),
        r.get("message"),
    ])
    .filter(|v| truthy(Some(v)));
    is_organization_disabled_text(text.or(Some(&json!(""))))
}

/// `isFableCreditsRequiredMessage(message)`.
pub fn is_fable_credits_required_message(msg: Option<&Value>) -> bool {
    let t = s_or_empty(msg);
    !m(&FAST_MODE, &t) && FABLE_CREDITS.iter().any(|r| m(r, &t))
}

/// `isFableTransportFailure(probe)`.
pub fn is_fable_transport_failure(probe: &Value) -> bool {
    let empty = json!({});
    let fable = probe
        .get("fable")
        .filter(|f| truthy(Some(f)))
        .unwrap_or(&empty);
    if truthy(fable.get("transport")) {
        return true;
    }
    if truthy(probe.get("transportError")) || truthy(probe.get("transport")) {
        return true;
    }
    let st = num0(fable.get("status"));
    let err = s_or_empty(first(&[
        fable.get("error"),
        probe.get("error"),
        probe.get("usage_error"),
    ]));
    if st == 0.0 && m(&TRANSPORT0, &err) {
        return true;
    }
    (st == 502.0 || st == 0.0) && m(&TRANSPORT502, &err)
}

/// crs-usage-probe.mjs `isFablePlanDenied(fb)`.
pub fn is_fable_plan_denied(fb: &Value) -> bool {
    if !is_obj(Some(fb)) {
        return false;
    }
    let st = num0(fb.get("status"));
    let err = s_or_empty(first(&[fb.get("error"), fb.get("type")]));
    if st == 401.0 || st == 429.0 || m(&OAUTH_AUTH, &err) {
        return false;
    }
    if truthy(fb.get("plan_denied")) {
        return true;
    }
    st == 403.0 || m(&PERMISSION, &err)
}

fn norm_oi_util(u: Option<&Value>) -> Option<f64> {
    match u {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(v) => {
            let n = to_number(Some(v));
            n.is_finite().then(|| if n > 1.5 { n / 100.0 } else { n })
        }
    }
}

/// crs-usage-probe.mjs `isInventedFableWindow(fb, quota)`.
pub fn is_invented_fable_window(fb: &Value, quota: &Value) -> bool {
    let st = num0(at(Some(fb), "status"));
    if truthy(at(Some(fb), "ok")) {
        return false;
    }
    if st != 429.0 && !truthy(at(Some(fb), "limited")) {
        return false;
    }
    let oi7 = at(Some(quota), "7d_oi");
    let oi = norm_oi_util(nullish(
        at(Some(quota), "utilization_7d_oi"),
        at(oi7, "utilization"),
    ));
    let reset = first(&[at(Some(quota), "reset_7d_oi"), at(oi7, "reset")]);
    if oi.is_none() && !truthy(reset) {
        return true;
    }
    oi.is_some_and(|o| o >= 1.0) && !truthy(reset)
}

/// crs-usage-probe.mjs `usageErrorText(probe)`.
fn usage_error_text(probe: &Value) -> String {
    let raw = first(&[
        probe.get("usage_error"),
        probe.get("error"),
        probe.get("message"),
    ])
    .filter(|v| truthy(Some(v)));
    let cands: Vec<Option<&Value>> = match raw {
        Some(r) if is_obj(Some(r)) => vec![r.get("message"), r.get("type"), r.get("code")],
        other => vec![other],
    };
    cands
        .into_iter()
        .find_map(|v| match v {
            Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

/// crs-usage-probe.mjs `isOfficialUsageRateLimited(probe)`.
pub fn is_official_usage_rate_limited(probe: &Value) -> bool {
    if !is_obj(Some(probe)) {
        return false;
    }
    if probe.get("rate_limited") == Some(&Value::Bool(true)) {
        return true;
    }
    if num0(first(&[probe.get("usage_status"), probe.get("status")])) == 429.0 {
        return true;
    }
    m(&RATE_LIMITED_TEXT, &usage_error_text(probe))
}

/// `checkResetWindowWrite(acc, key, { resetGenerations, startedAtMs, probedAtMs, allowProbedAtFallback })`.
#[derive(Clone, Copy, Debug)]
pub struct WriteCheck {
    pub allowed: bool,
    pub pending_reset: bool,
}

pub fn check_reset_window_write(
    acc: &Map<String, Value>,
    key: &str,
    gens: Option<&Value>,
    started: Option<f64>,
    probed: Option<f64>,
    allow_probed: bool,
) -> WriteCheck {
    let Some(b) = at(at(acc.get("unified"), "reset_boundaries"), key).filter(|b| truthy(Some(b)))
    else {
        return WriteCheck {
            allowed: true,
            pending_reset: false,
        };
    };
    let bgen = num0(b.get("generation"));
    let bgen = if bgen.is_nan() { 0.0 } else { bgen };
    let bat = parse_timestamp_ms(nullish(b.get("at_ms"), b.get("at")));
    let pending = b.get("reconciled") != Some(&Value::Bool(true));
    let has_gen = matches!(gens, Some(Value::Object(_) | Value::Array(_)));
    let has_start = started.is_some_and(f64::is_finite);
    let has_probed = allow_probed && probed.is_some_and(f64::is_finite);
    let deny = WriteCheck {
        allowed: false,
        pending_reset: pending,
    };
    if has_gen {
        let captured = to_number(Some(nn(at(gens, key)).unwrap_or(&json!(0))));
        if captured < bgen {
            return deny;
        }
    }
    if has_start {
        if let (Some(s), Some(ba)) = (started, bat) {
            if s < ba {
                return deny;
            }
        }
    }
    if has_probed {
        if let (Some(p), Some(ba)) = (probed, bat) {
            if p < ba {
                return deny;
            }
        }
    }
    if !has_gen && !has_start && !has_probed {
        return deny;
    }
    WriteCheck {
        allowed: true,
        pending_reset: pending,
    }
}

/// `statusFromProbeWindow(utilization, incomingStatus)` (`utilization` is the raw number or null).
fn status_from_probe_window(raw: Option<f64>, incoming: Option<&Value>) -> Value {
    let raw_v = raw.map(num).unwrap_or(Value::Null);
    let ratio = official_util_to_extra(Some(&raw_v));
    let percent = raw.unwrap_or(0.0) > 1.5;
    if let Some(r) = ratio {
        if r >= 1.0 {
            return json!("rejected");
        }
        let s = s_or_empty(incoming).to_lowercase();
        if s == "allowed" || s == "allowed_warning" || s == "active" {
            return incoming.cloned().unwrap_or(Value::Null);
        }
        if percent && is_rejected_str(&s) {
            return json!("allowed");
        }
        if is_rejected_str(&s) {
            return incoming.cloned().unwrap_or(Value::Null);
        }
        return json!(status_from_util(r));
    }
    or_null(incoming)
}

/// `applyOfficialWindow(incoming)`.
pub fn apply_official_window(inc: &Value) -> Option<Value> {
    let g = |k: &str| at(Some(inc), k);
    if nn(g("utilization")).is_none()
        && !truthy(g("status"))
        && !truthy(g("resets_at"))
        && !truthy(g("reset"))
    {
        return None;
    }
    let raw = nn(g("utilization")).map(|v| to_number(Some(v)));
    let utilization = raw
        .filter(|r| r.is_finite())
        .and_then(|r| official_util_to_extra(Some(&num(r))));
    let status = status_from_probe_window(raw.filter(|r| !r.is_nan()), g("status"));
    let status = if truthy(Some(&status)) {
        status
    } else {
        json!("allowed")
    };
    // `Number(x)` NaN is passed as-is to statusFromProbeWindow: ratio null → incoming status.
    let status = if raw.is_some_and(f64::is_nan) {
        let s = or_null(g("status"));
        if truthy(Some(&s)) {
            s
        } else {
            json!("allowed")
        }
    } else {
        status
    };
    let mut o = Map::new();
    o.insert(
        "utilization".into(),
        utilization.map(num).unwrap_or(Value::Null),
    );
    o.insert(
        "reset".into(),
        or_null(first(&[g("resets_at"), g("reset")])),
    );
    o.insert("status".into(), status);
    if truthy(g("stale")) {
        o.insert("stale".into(), json!(true));
        o.insert("stale_reason".into(), or_null(g("stale_reason")));
    }
    Some(Value::Object(o))
}

/// `resetGenerations(accountId)` from the row (`reset_boundaries.*.generation`).
pub fn reset_generations(acc: Option<&Map<String, Value>>) -> Value {
    let b = acc.and_then(|a| at(a.get("unified"), "reset_boundaries"));
    let g = |k: &str| {
        let n = to_number(at(at(b, k), "generation"));
        if n.is_finite() && n != 0.0 {
            num(n)
        } else {
            json!(0)
        }
    };
    json!({ "5h": g("5h"), "7d": g("7d"), "7d_oi": g("7d_oi") })
}

/// `RESET_WINDOW_MAP`.
fn reset_window_key(w: &str) -> Option<&'static str> {
    match w {
        "five_hour" | "5h" => Some("5h"),
        "seven_day" | "7d" => Some("7d"),
        "seven_day_overage_included" | "7d_oi" => Some("7d_oi"),
        _ => None,
    }
}

/// `recordQuotaReset(accountId, { cleared, at, operationId, now, replayed })` on `acc` (already
/// `ensure`d) → `(applied, replayed, windows, saved)`; `saved` = the row must be written.
pub fn record_quota_reset(
    acc: &mut Map<String, Value>,
    cleared: &[String],
    at_v: Option<&Value>,
    operation_id: Option<&str>,
    now: f64,
    replayed: bool,
) -> (bool, bool, Vec<&'static str>, bool) {
    let mut windows: Vec<&'static str> = Vec::new();
    for c in cleared {
        if let Some(k) = reset_window_key(c) {
            if !windows.contains(&k) {
                windows.push(k);
            }
        }
    }
    if windows.is_empty() {
        return (false, replayed, Vec::new(), false);
    }
    unified_mut(acc);
    let mut applied_ops: Vec<Value> = match at(acc.get("unified"), "applied_reset_ops") {
        Some(Value::Array(a)) => a.clone(),
        _ => Vec::new(),
    };
    if let Some(op) = operation_id {
        if applied_ops.iter().any(|v| v.as_str() == Some(op)) {
            return (false, true, Vec::new(), false);
        }
    }
    let parsed_at = parse_timestamp_ms(at_v);
    if replayed && parsed_at.is_none() {
        return (false, true, Vec::new(), false);
    }
    let at_ms = parsed_at.unwrap_or(now);
    let at_iso = iso(at_ms);
    let mut boundaries = match at(acc.get("unified"), "reset_boundaries") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    let mut updated = Vec::new();
    for key in windows {
        let prev = boundaries.get(key).cloned();
        let prev_at =
            parse_timestamp_ms(nullish(at(prev.as_ref(), "at_ms"), at(prev.as_ref(), "at")));
        if truthy(prev.as_ref()) {
            if let Some(pa) = prev_at {
                if at_ms < pa {
                    continue;
                }
            }
        }
        let prev_gen = {
            let n = to_number(at(prev.as_ref(), "generation"));
            if n.is_finite() { n } else { 0.0 }
        };
        let hs = at(acc.get("unified"), "headers");
        let existing = if key == "7d_oi" {
            parse_timestamp_ms(at(hs, "sampled_at"))
        } else {
            parse_timestamp_ms(at(at(hs, key), "sampled_at"))
        };
        let already = replayed && existing.is_some_and(|e| e > at_ms);
        let mut b = Map::new();
        b.insert("generation".into(), num(prev_gen + 1.0));
        b.insert("at".into(), json!(at_iso));
        b.insert("at_ms".into(), num(at_ms));
        if let Some(op) = operation_id {
            b.insert("operation_id".into(), json!(op));
        }
        b.insert("reconciled".into(), json!(already));
        boundaries.insert(key.into(), Value::Object(b));
        updated.push(key);
    }
    if let Some(op) = operation_id {
        applied_ops.push(json!(op));
        let skip = applied_ops.len().saturating_sub(MAX_APPLIED_RESET_OPS);
        unified_mut(acc).insert(
            "applied_reset_ops".into(),
            Value::Array(applied_ops[skip..].to_vec()),
        );
    }
    if updated.is_empty() {
        return (false, replayed, Vec::new(), operation_id.is_some());
    }
    let u = unified_mut(acc);
    u.insert("reset_boundaries".into(), Value::Object(boundaries));
    u.insert("updated_at".into(), json!(iso(now)));
    (true, replayed, updated, true)
}
