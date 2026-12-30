//! The official usage probe of one Claude slot: oauth/crs-usage-probe.mjs (all exports) and
//! oauth/usage-probe.mjs `probeAccount`, plus the `/internal/oauth/usage` branch of
//! transport/go-worker-client.mjs `callWorkerGet` (CRAG kernel first, in-process OAuth usage fallback).
//!
//! [`UsagePorts`] provides the three upstream-facing calls:
//! the kernel `GET /internal/v1/oauth/usage` over the slot's `kernel.sock` (vm2d, same headers as Node's
//! `workerRequest`), in-process OAuth usage/profile (the [`crate::refresh::RefreshCoordinator`] single
//! writer — refresh-first when due, exactly `runSlotOauth`), and the Fable Messages hop through the slot
//! kernel (`probeFableEntitlement`'s `callRustKernel`).
//!
//! Values keep JS semantics (`||`, `??`, `Number()`, `String()`); `None` is `undefined`.

use async_trait::async_trait;
use regex::Regex;
use serde_json::{Map, Value, json};
use std::sync::OnceLock;

use crate::js::{self, truthy};
use crate::mode::flatten_oauth_identity;
use crate::usage::{
    compare_usage_interpretations, fable_scope_text, interpret_official_usage, norm_legacy_mixed,
    norm_usage_percent, usage_fable_presence,
};

/// Current Max model first; the previous ids are only fallbacks when this one is missing.
pub const FABLE_TIER_MODELS: [&str; 3] = ["claude-fable-5-2", "claude-fable-5-1", "claude-fable-5"];
pub const FABLE_PROBE_MODEL: &str = FABLE_TIER_MODELS[0];
/// Passive sampling from Messages response headers (no `GET /api/oauth/usage`).
pub const PASSIVE_HEADER_SOURCE: &str = "messages-headers";

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).expect("static regex"))
}

fn nullish<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    match a {
        Some(v) if !v.is_null() => Some(v),
        _ => b,
    }
}

fn or_null(v: Option<&Value>) -> Value {
    v.filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or(Value::Null)
}

fn opt_num(v: Option<f64>) -> Value {
    v.map(js::num).unwrap_or(Value::Null)
}

fn is_obj(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::Object(_)) | Some(Value::Array(_)))
}

/// `Date.parse(String(x || ''))` as a finite number.
fn parse_ms(v: Option<&Value>) -> Option<f64> {
    let s = js::str_or_empty(v);
    if s.is_empty() {
        return None;
    }
    js::date_parse(&s).map(|ms| ms as f64)
}

/// `probeFromPassiveHeaders(unified, nowIso)`; `Value::Null` when no header window has data.
pub fn probe_from_passive_headers(unified: Option<&Value>, now_iso: &str) -> Value {
    let empty = Value::Object(Map::new());
    let headers = js::get(unified, "headers");
    let h5 = js::get(headers, "5h")
        .filter(|v| truthy(Some(v)))
        .unwrap_or(&empty);
    let h7 = js::get(headers, "7d")
        .filter(|v| truthy(Some(v)))
        .unwrap_or(&empty);
    let oi = js::or(&[js::get(unified, "7d_oi"), js::get(headers, "7d_oi")]);
    let blank = |h: &Value| {
        nullish(js::get(Some(h), "utilization"), None).is_none()
            && !truthy(js::get(Some(h), "status"))
            && !truthy(js::get(Some(h), "reset"))
    };
    if blank(h5) && blank(h7) {
        return Value::Null;
    }
    let win = |h: &Value| {
        json!({
            "utilization": nullish(js::get(Some(h), "utilization"), None).cloned().unwrap_or(Value::Null),
            "resets_at": or_null(js::get(Some(h), "reset")),
            "status": or_null(js::get(Some(h), "status")),
        })
    };
    json!({
        "ok": true,
        "source": PASSIVE_HEADER_SOURCE,
        "via": "passive-headers",
        "five_hour": win(h5),
        "seven_day": win(h7),
        "seven_day_oi": or_null(oi),
        "probed_at": now_iso,
    })
}

/// `normUtilization`: rate-limit headers stay 0–1 (or percent when > 1.5).
pub fn norm_utilization(v: Option<&Value>) -> Option<f64> {
    norm_legacy_mixed(v)
}

/// `statusFromUtilization`.
pub fn status_from_utilization(u: Option<f64>) -> Value {
    match u {
        None => Value::Null,
        Some(u) if u >= 1.0 => json!("rejected"),
        Some(u) if u >= 0.85 => json!("allowed_warning"),
        Some(_) => json!("allowed"),
    }
}

/// `windowOf(w, scale)`; `header` = the 0–1 / legacy-mixed scale.
fn window_of(w: Option<&Value>, header: bool) -> Value {
    let Some(w) = w.filter(|w| truthy(Some(w)) && is_obj(Some(w))) else {
        return Value::Null;
    };
    let raw = nullish(js::get(Some(w), "utilization"), js::get(Some(w), "percent"));
    let utilization = if header {
        norm_legacy_mixed(raw)
    } else {
        norm_usage_percent(raw)
    };
    let resets_at = js::or(&[
        js::get(Some(w), "resets_at"),
        js::get(Some(w), "resetsAt"),
        js::get(Some(w), "reset"),
        js::get(Some(w), "reset_at"),
    ]);
    let status = js::get(Some(w), "status");
    if utilization.is_none() && !truthy(resets_at) && !truthy(status) {
        return Value::Null;
    }
    json!({
        "utilization": opt_num(utilization),
        "utilization_pct": opt_num(utilization.map(|u| js::round(u * 1000.0) / 10.0)),
        "resets_at": or_null(resets_at),
        "status": if truthy(status) { status.cloned().unwrap_or(Value::Null) } else { status_from_utilization(utilization) },
    })
}

fn fable_scope_name(s: &str) -> bool {
    s.to_lowercase().contains("fable")
}

/// `parseFableScopedWindow(data)`: the Fable weekly window (7d_oi) of `/api/oauth/usage`.
pub fn parse_fable_scoped_window(data: &Value) -> Value {
    let direct = js::or(&[
        js::get(Some(data), "seven_day_overage_included"),
        js::get(Some(data), "seven_day_oi"),
        js::get(Some(data), "seven_day_fable"),
    ]);
    let d = window_of(direct, false);
    if !d.is_null() {
        return d;
    }
    if let Some(Value::Array(items)) = js::get(Some(data), "limits") {
        for item in items {
            if !truthy(Some(item)) || !is_obj(Some(item)) {
                continue;
            }
            let kind = js::str_or_empty(js::or(&[
                js::get(Some(item), "kind"),
                js::get(Some(item), "type"),
            ]))
            .to_lowercase();
            let scoped =
                kind == "weekly_scoped" || kind == "seven_day_overage_included" || kind == "7d_oi";
            if !scoped || !fable_scope_name(&fable_scope_text(item)) {
                continue;
            }
            return window_of(Some(item), false);
        }
    }
    if let Some(Value::Array(items)) = js::get(Some(data), "model_scoped") {
        for item in items {
            if !truthy(Some(item)) || !is_obj(Some(item)) {
                continue;
            }
            if !fable_scope_name(&fable_scope_text(item)) {
                continue;
            }
            return window_of(Some(item), false);
        }
    }
    Value::Null
}

/// Lower-cased copy of a header object (`for [k, v] of Object.entries(headers || {})`).
fn lower_headers(headers: Option<&Value>) -> Map<String, Value> {
    let mut h = Map::new();
    if let Some(Value::Object(m)) = headers {
        for (k, v) in m {
            h.insert(k.to_lowercase(), v.clone());
        }
    }
    h
}

/// `windowFromRateLimitHeaders(headers, prefix)`.
pub fn window_from_rate_limit_headers(headers: Option<&Value>, prefix: &str) -> Value {
    let h = lower_headers(headers);
    let g = |s: &str| h.get(&format!("anthropic-ratelimit-unified-{prefix}-{s}"));
    let mut w = Map::new();
    if let Some(u) = g("utilization") {
        w.insert("utilization".into(), u.clone());
    }
    w.insert("resets_at".into(), or_null(g("reset")));
    w.insert("status".into(), or_null(g("status")));
    window_of(Some(&Value::Object(w)), true)
}

/// `parseOAuthUsage(data)`.
pub fn parse_oauth_usage(data: &Value) -> Value {
    let g = |k: &str| js::get(Some(data), k);
    let extra = js::or(&[g("extra_usage"), g("extraUsage")]).filter(|e| truthy(Some(e)));
    let extra_v = match extra {
        Some(e) if is_obj(Some(e)) => {
            let eg = |k: &str| js::get(Some(e), k);
            json!({
                "is_enabled": truthy(nullish(eg("is_enabled"), eg("enabled"))),
                "monthly_limit": nullish(nullish(eg("monthly_limit"), eg("monthlyLimit")), None).filter(|v| !v.is_null()).cloned().unwrap_or(Value::Null),
                "used_credits": nullish(nullish(eg("used_credits"), eg("usedCredits")), None).filter(|v| !v.is_null()).cloned().unwrap_or(Value::Null),
                "utilization": opt_num(norm_usage_percent(eg("utilization"))),
                "resets_at": or_null(js::or(&[eg("resets_at"), eg("resetsAt")])),
                "status": or_null(js::or(&[eg("status"), eg("overage_status"), eg("overageStatus")])),
            })
        }
        _ => Value::Null,
    };
    json!({
        "five_hour": window_of(g("five_hour"), false),
        "seven_day": window_of(g("seven_day"), false),
        "seven_day_sonnet": window_of(g("seven_day_sonnet"), false),
        "seven_day_opus": window_of(g("seven_day_opus"), false),
        "seven_day_oauth_apps": window_of(g("seven_day_oauth_apps"), false),
        "seven_day_oi": parse_fable_scoped_window(data),
        "usage_has_fable": usage_fable_presence(data).map(Value::Bool).unwrap_or(Value::Null),
        "extra_usage": extra_v,
    })
}

/// `isCompleteOAuthUsage(data, parsed)`.
pub fn is_complete_oauth_usage(data: &Value, parsed: Option<&Value>) -> bool {
    let owned;
    let p = match parsed {
        Some(p) => p,
        None => {
            owned = parse_oauth_usage(data);
            &owned
        }
    };
    let g = |k: &str| js::get(Some(data), k);
    if !truthy(p.get("seven_day"))
        || (!truthy(p.get("five_hour")) && nullish(g("five_hour"), None).is_some())
    {
        return false;
    }
    if !matches!(p.get("usage_has_fable"), Some(Value::Null)) {
        return true;
    }
    if [
        "seven_day_sonnet",
        "seven_day_opus",
        "seven_day_oauth_apps",
        "extra_usage",
        "extraUsage",
    ]
    .iter()
    .any(|k| g(k).is_some())
    {
        return true;
    }
    g("seven_day_fable") == Some(&Value::Null)
        || g("seven_day_oi") == Some(&Value::Null)
        || g("seven_day_overage_included") == Some(&Value::Null)
        || matches!(g("limits"), Some(Value::Array(_)))
        || matches!(g("model_scoped"), Some(Value::Array(_)))
}

/// `usageScopeMissing(res)`.
pub fn usage_scope_missing(res: &Value) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    let body = res.get("body");
    let err = js::get(body, "error");
    let msg = js::str_or_empty(js::or(&[js::get(err, "message"), err]));
    js::num_or_zero(js::or(&[res.get("status")]).filter(|v| truthy(Some(v)))) == 403.0
        && re(
            &R,
            r"(?i)scope requirement|does not meet scope|user:profile",
        )
        .is_match(&msg)
}

/// `parseFableProbe({ status, body, transportError, headers })`.
pub fn parse_fable_probe(res: &Value) -> Value {
    static TRANSPORT_MSG: OnceLock<Regex> = OnceLock::new();
    static TRANSPORT_TYP: OnceLock<Regex> = OnceLock::new();
    static SOCKS_502: OnceLock<Regex> = OnceLock::new();
    static PERMISSION: OnceLock<Regex> = OnceLock::new();
    static RATE: OnceLock<Regex> = OnceLock::new();
    static OAUTH: OnceLock<Regex> = OnceLock::new();
    let status = res.get("status");
    let body = res.get("body");
    let empty = Value::Object(Map::new());
    let err = js::get(body, "error")
        .filter(|e| truthy(Some(e)))
        .unwrap_or(&empty);
    let msg = js::str_or_empty(js::or(&[
        js::get(Some(err), "message"),
        js::get(body, "message"),
        js::get(Some(err), "code"),
    ]));
    let typ = js::str_or_empty(js::or(&[
        js::get(Some(err), "type"),
        js::get(Some(err), "code"),
    ]));
    let st_num = |n: f64| matches!(status, Some(Value::Number(x)) if x.as_f64() == Some(n));
    let transport = truthy(res.get("transportError"))
        || st_num(0.0)
        || re(
            &TRANSPORT_MSG,
            r"(?i)SOCKS|transport|connection reset|worker_error|upstream_transport|refusing SOCKS",
        )
        .is_match(&msg)
        || re(&TRANSPORT_TYP, r"(?i)SOCKS|transport").is_match(&typ)
        || (st_num(502.0) && re(&SOCKS_502, r"(?i)SOCKS|greeting|reset by peer").is_match(&msg));
    let plan_denied = !transport
        && (st_num(403.0) || (re(&PERMISSION, r"(?i)permission").is_match(&typ) && !st_num(401.0)));
    let rate = re(&RATE, r"(?i)rate.?limit");
    let limited =
        !transport && !plan_denied && (st_num(429.0) || rate.is_match(&typ) || rate.is_match(&msg));
    let banned = !transport
        && !plan_denied
        && (st_num(401.0) || re(&OAUTH, r"(?i)oauth|authentication").is_match(&typ));
    let oi = window_from_rate_limit_headers(res.get("headers"), "7d_oi");
    let utilization = nullish(js::get(Some(&oi), "utilization"), None).cloned();
    let status_out = if truthy(status) {
        status.cloned().unwrap_or(Value::Null)
    } else {
        json!(0)
    };
    let ge400 = match status {
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f >= 400.0),
        Some(other) => js::to_number(Some(other)) >= 400.0,
        None => false,
    };
    let body_reset = js::or(&[
        js::get(js::get(body, "error"), "resets_at"),
        js::get(body, "resets_at"),
    ]);
    let seven_day_oi = if !oi.is_null() {
        oi.clone()
    } else if let Some(u) = utilization.clone() {
        let uf = js::to_number(Some(&u));
        json!({
            "utilization": u,
            "utilization_pct": js::num(js::round(uf * 1000.0) / 10.0),
            "resets_at": or_null(body_reset),
            "status": if limited { json!("rejected") } else { status_from_utilization(Some(uf)) },
        })
    } else {
        Value::Null
    };
    let error = if limited || banned || plan_denied || transport || ge400 {
        if !msg.is_empty() {
            json!(msg)
        } else if !typ.is_empty() {
            json!(typ)
        } else {
            json!(format!(
                "http_{}",
                status
                    .map(|s| js::to_string(Some(s)))
                    .unwrap_or_else(|| "undefined".into())
            ))
        }
    } else {
        Value::Null
    };
    json!({
        "model": FABLE_PROBE_MODEL,
        "status": status_out,
        "ok": st_num(200.0) && !limited && !banned && !transport && !plan_denied,
        "limited": limited,
        "banned": banned,
        "plan_denied": plan_denied,
        "transport": transport,
        "utilization": utilization.unwrap_or(Value::Null),
        "reset_at": or_null(js::or(&[body_reset, js::get(Some(&oi), "resets_at")])),
        "seven_day_oi": seven_day_oi,
        "error": error,
    })
}

/// `Number(x || 0)`.
fn num_or0(v: Option<&Value>) -> f64 {
    if truthy(v) { js::to_number(v) } else { 0.0 }
}

/// `isFablePlanDenied(fb)`: Fable 403/permission = the plan has no Fable (Pro), not a revoked account.
pub fn is_fable_plan_denied(fb: &Value) -> bool {
    static OAUTH: OnceLock<Regex> = OnceLock::new();
    static PERM: OnceLock<Regex> = OnceLock::new();
    if !is_obj(Some(fb)) {
        return false;
    }
    let st = num_or0(fb.get("status"));
    let err = js::str_or_empty(js::or(&[fb.get("error"), fb.get("type")]));
    if st == 401.0 || st == 429.0 || re(&OAUTH, r"(?i)oauth|authentication").is_match(&err) {
        return false;
    }
    if truthy(fb.get("plan_denied")) {
        return true;
    }
    st == 403.0 || re(&PERM, r"(?i)permission").is_match(&err)
}

fn norm_oi_util(u: Option<&Value>) -> Option<f64> {
    match u {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(v) => {
            let n = js::to_number(Some(v));
            if !n.is_finite() {
                return None;
            }
            Some(if n > 1.5 { n / 100.0 } else { n })
        }
    }
}

/// `isInventedFableWindow(fb, quota)`: a 100% 7d_oi written from a 429 leftover without a reset is not Max.
pub fn is_invented_fable_window(fb: &Value, quota: &Value) -> bool {
    let st = num_or0(js::get(Some(fb), "status"));
    if truthy(js::get(Some(fb), "ok")) {
        return false;
    }
    if st != 429.0 && !truthy(js::get(Some(fb), "limited")) {
        return false;
    }
    let oi7 = js::get(Some(quota), "7d_oi");
    let oi = norm_oi_util(nullish(
        js::get(Some(quota), "utilization_7d_oi"),
        js::get(oi7, "utilization"),
    ));
    let reset = js::or(&[js::get(Some(quota), "reset_7d_oi"), js::get(oi7, "reset")]);
    if oi.is_none() && !truthy(reset) {
        return true;
    }
    oi.is_some_and(|o| o >= 1.0) && !truthy(reset)
}

/// `isFableUnavailablePro(fb, quota)`: only an explicit Fable permission denial proves Pro.
pub fn is_fable_unavailable_pro(fb: &Value, _quota: &Value) -> bool {
    is_fable_plan_denied(fb)
}

/// `shouldProbeFable({ fable, quota, storedTier, now })`.
pub fn should_probe_fable(
    fable: &Value,
    quota: &Value,
    stored_tier: Option<&Value>,
    now: f64,
) -> bool {
    let q = |k: &str| js::get(Some(quota), k);
    if q("usage_has_fable") == Some(&Value::Bool(true)) {
        return false;
    }
    if !is_invented_fable_window(fable, quota)
        && (nullish(q("utilization_7d_oi"), None).is_some()
            || truthy(q("reset_7d_oi"))
            || truthy(q("status_7d_oi"))
            || truthy(js::get(q("7d_oi"), "reset")))
    {
        return false;
    }
    let stored = js::str_or_empty(js::or(&[stored_tier, q("account_tier")])).to_lowercase();
    if stored == "pro" || is_fable_unavailable_pro(fable, quota) {
        return match parse_ms(js::get(Some(fable), "probed_at")) {
            None => true,
            Some(p) => now - p >= 60.0 * 60_000.0,
        };
    }
    true
}

/// `usageErrorText(probe)`.
pub fn usage_error_text(probe: &Value) -> String {
    let raw = js::or(&[
        js::get(Some(probe), "usage_error"),
        js::get(Some(probe), "error"),
        js::get(Some(probe), "message"),
    ])
    .filter(|v| truthy(Some(v)));
    let candidates: Vec<Option<&Value>> = match raw {
        Some(r) if is_obj(Some(r)) => vec![
            js::get(Some(r), "message"),
            js::get(Some(r), "type"),
            js::get(Some(r), "code"),
        ],
        other => vec![other],
    };
    candidates
        .into_iter()
        .find_map(|v| match v {
            Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

/// `parseUsageRetryAfterMs(headers, body)` (ms, or `None`).
pub fn parse_usage_retry_after_ms(headers: Option<&Value>, body: Option<&Value>) -> Option<f64> {
    let h = lower_headers(headers);
    let raw = nullish(
        nullish(
            h.get("retry-after"),
            js::get(js::get(body, "error"), "retry_after"),
        ),
        js::get(body, "retry_after"),
    );
    let n = js::to_number(raw);
    if !n.is_finite() || n < 0.0 {
        return None;
    }
    Some(if n > 180.0 { n } else { n * 1000.0 })
}

/// `tierFromFableAttempts(attempts)` → `{ tier, fable }`.
pub fn tier_from_fable_attempts(attempts: &[Value]) -> Value {
    let mut denied: Option<&Value> = None;
    let mut limited: Option<&Value> = None;
    for fable in attempts {
        if !truthy(Some(fable)) {
            continue;
        }
        let f = |k: &str| truthy(js::get(Some(fable), k));
        if f("transport") {
            return json!({ "tier": null, "fable": fable });
        }
        if f("ok") {
            return json!({ "tier": "max", "fable": fable });
        }
        if f("banned") {
            return json!({ "tier": null, "fable": fable });
        }
        if f("limited") {
            limited = Some(fable);
            continue;
        }
        if f("plan_denied") {
            denied = Some(fable);
        }
    }
    if let (Some(d), None) = (denied, limited) {
        return json!({ "tier": "pro", "fable": d });
    }
    let last = attempts.iter().rev().find(|a| truthy(Some(a)));
    json!({ "tier": null, "fable": limited.or(denied).or(last).cloned().unwrap_or(Value::Null) })
}

/// `isOfficialUsageRateLimited(probe)`: official `/usage` 429 is quota-API throttling, not a dead grant.
pub fn is_official_usage_rate_limited(probe: &Value) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    if !is_obj(Some(probe)) {
        return false;
    }
    if probe.get("rate_limited") == Some(&Value::Bool(true)) {
        return true;
    }
    let st = num_or0(js::or(&[probe.get("usage_status"), probe.get("status")]));
    if st == 429.0 {
        return true;
    }
    re(
        &R,
        r"(?i)rate limited|please try again later|too many requests",
    )
    .is_match(&usage_error_text(probe))
}

/// `usageProbeBackoffRemainingMs(unified, now)`; 0 = may hop.
pub fn usage_probe_backoff_remaining_ms(unified: Option<&Value>, now: f64) -> f64 {
    match parse_ms(js::get(unified, "usage_rate_limited_until")) {
        Some(until) if until > now => until - now,
        _ => 0.0,
    }
}

/// `shouldHopOfficialUsage(unified, { now, hop, force })`: list ticks pass `hop=false`; force skips the 429 backoff.
pub fn should_hop_official_usage(
    unified: Option<&Value>,
    now: f64,
    hop: bool,
    force: bool,
) -> bool {
    if !hop {
        return false;
    }
    if force {
        return true;
    }
    usage_probe_backoff_remaining_ms(unified, now) <= 0.0
}

// ---------------------------------------------------------------------------------------------------------
// Orchestration (probeFableEntitlement, probeVmUsage, probeAccount) over ports.

/// What a probe needs to know about the slot (`exec` in Node: `{ vmId, homeDir, oauth, vm }`).
#[derive(Debug, Clone)]
pub struct ProbeExec {
    pub vm_id: String,
    /// `<project>/vms/<id>/cli-home`.
    pub home_dir: std::path::PathBuf,
    /// The slot record (`vm`).
    pub vm: Value,
}

/// The upstream-facing side effects of a probe. Every method answers in Node's result shape
/// (`{ ok, status, body, headers, via, transportError? }`).
#[async_trait]
pub trait UsagePorts: Send + Sync {
    /// `KIN_CRS_MOCK === '1'`.
    fn crs_mock(&self) -> bool {
        false
    }
    /// `Date.now()`.
    fn now_ms(&self) -> i64 {
        js::now_ms()
    }
    /// `buildActiveCragUsageExec(exec) != null`: the slot's `kernel.sock` exists and the CRAG v2 kernel is
    /// active (or `vm.runtime.kernel_socket` is set).
    fn crag_usage_kernel(&self, exec: &ProbeExec) -> bool;
    /// `GET /internal/v1/oauth/usage` on the slot kernel socket (`workerRequest`: both token headers,
    /// overall timer); `{ ok, status, body, headers: mergeRateLimitHeaders(publicHeaders(..)), via:
    /// 'go-worker' }` or the transport failure `{ ok:false, status:0, body:{ error:{ code, message } },
    /// headers:{}, via:'go-worker', transportError:true }`.
    async fn kernel_usage_get(&self, exec: &ProbeExec, timeout_ms: u64) -> Value;
    /// Optional `GET /internal/v1/oauth/profile` on the slot kernel socket (unified Bun transport).
    /// Returns `None` when the host port does not wire the kernel profile endpoint so callers
    /// fall back cleanly to `slot_oauth(exec, "profile", timeout_ms)`.
    async fn kernel_profile_get(&self, _exec: &ProbeExec, _timeout_ms: u64) -> Option<Value> {
        None
    }
    /// `runSlotOauth(exec, op, { timeoutMs })` for `usage` / `profile` (refresh-first when due, through
    /// the single writer). `Value::Null` = Node's `null` (KIN_CRS_MOCK).
    async fn slot_oauth(&self, exec: &ProbeExec, op: &str, timeout_ms: u64) -> Value;
    /// `probeFableEntitlement`'s `sendProbe` selection: `true` when a CRAG kernel can carry the Messages
    /// hop (Node: `kernel.sock` exists and CRAG is active). `false` → `{ tier: null, fable: null }`.
    fn fable_hop_available(&self, exec: &ProbeExec) -> bool;
    /// `callRustKernel({ exec, timeoutMs, identity, body })` → `{ status, body, headers, transportError? }`.
    async fn fable_hop(
        &self,
        exec: &ProbeExec,
        body: &Value,
        identity: Option<&Value>,
        timeout_ms: u64,
    ) -> Value;
}

/// `callWorkerGet(exec, '/internal/oauth/usage', { timeoutMs })` (go-worker-client.mjs:3088-3173).
pub async fn call_usage_get(ports: &dyn UsagePorts, exec: &ProbeExec, timeout_ms: u64) -> Value {
    if ports.crs_mock() {
        return json!({
            "ok": true,
            "status": 200,
            "body": {
                "five_hour": { "utilization": 0.12, "resets_at": "2026-08-19T20:00:00Z" },
                "seven_day": { "utilization": 0.34, "resets_at": "2026-08-25T00:00:00Z" },
                "limits": [{
                    "kind": "weekly_scoped",
                    "percent": 21,
                    "resets_at": "2026-08-25T00:00:00Z",
                    "scope": { "model": { "display_name": "Fable" } },
                }],
            },
            "headers": {},
            "via": "go-worker-mock",
        });
    }
    if ports.crag_usage_kernel(exec) {
        let mut r = ports.kernel_usage_get(exec, timeout_ms).await;
        let st = js::to_number(r.get("status"));
        if !truthy(r.get("transportError")) && st != 404.0 && st != 503.0 {
            let via = js::str_or_empty(r.get("via"));
            let via = if via.is_empty() {
                "go-worker".to_string()
            } else {
                via
            };
            r["via"] = json!(via.replace("go-worker", "crag-kernel"));
            return r;
        }
    }
    ports.slot_oauth(exec, "usage", timeout_ms).await
}

/// Prefer the active slot CRAG kernel socket (`GET /internal/v1/oauth/profile` over Bun FetchSession)
/// so `/api/oauth/profile` shares the exact same TLS/HTTP transport stack as `/api/oauth/usage` and
/// `/v1/messages`, falling back to `slot_oauth(exec, "profile", ...)` for older kernels or non-CRAG slots.
pub async fn call_profile_get(ports: &dyn UsagePorts, exec: &ProbeExec, timeout_ms: u64) -> Value {
    if ports.crag_usage_kernel(exec)
        && let Some(mut r) = ports.kernel_profile_get(exec, timeout_ms).await
    {
        let st = js::to_number(r.get("status"));
        if !truthy(r.get("transportError")) && st != 404.0 && st != 503.0 {
            let via = js::str_or_empty(r.get("via"));
            let via = if via.is_empty() {
                "go-worker".to_string()
            } else {
                via
            };
            r["via"] = json!(via.replace("go-worker", "crag-kernel"));
            return r;
        }
    }
    ports.slot_oauth(exec, "profile", timeout_ms).await
}

/// `probeFableEntitlement({ exec, timeoutMs, identity })` → `{ tier, fable }`.
pub async fn probe_fable_entitlement(
    ports: &dyn UsagePorts,
    exec: &ProbeExec,
    timeout_ms: u64,
    identity: Option<&Value>,
    models: &[&str],
) -> Value {
    if !ports.fable_hop_available(exec) {
        return json!({ "tier": null, "fable": null });
    }
    let mut attempts = Vec::new();
    for model in models {
        let body = json!({
            "model": model,
            "max_tokens": 128000,
            "messages": [{ "role": "user", "content": "hi" }],
        });
        let res = ports.fable_hop(exec, &body, identity, timeout_ms).await;
        let mut fable = parse_fable_probe(&res);
        fable["model"] = json!(model);
        let stop = ["transport", "ok", "banned"]
            .iter()
            .any(|k| truthy(fable.get(*k)));
        attempts.push(fable);
        if stop {
            break;
        }
    }
    tier_from_fable_attempts(&attempts)
}

fn mock_usage() -> Value {
    json!({
        "five_hour": { "utilization": 12, "resets_at": "2026-08-18T20:00:00Z" },
        "seven_day": { "utilization": 34, "resets_at": "2026-08-24T00:00:00Z" },
        "seven_day_sonnet": { "utilization": 8, "resets_at": "2026-08-24T00:00:00Z" },
        "extra_usage": { "is_enabled": false, "utilization": 0 },
        "limits": [{
            "kind": "weekly_scoped",
            "percent": 21,
            "resets_at": "2026-08-24T00:00:00Z",
            "scope": { "model": { "display_name": "Fable" } },
        }],
    })
}

fn iso_now(ports: &dyn UsagePorts) -> String {
    js::iso_from_ms(ports.now_ms())
}

/// oauth-identity.mjs `oauthSubscriptionFromProfile(profile, observedAt)`.
pub fn oauth_subscription_from_profile(profile: &Value, observed_at: i64) -> Value {
    static SEAT: OnceLock<Regex> = OnceLock::new();
    let id = flatten_oauth_identity(profile);
    let seat = js::str_or_empty(
        profile
            .pointer("/organization/seat_tier")
            .or_else(|| profile.get("seat_tier")),
    )
    .trim()
    .to_lowercase();
    let s = |v: &Option<String>| v.clone().map(Value::String).unwrap_or(Value::Null);
    let mut out = json!({
        "account_uuid": s(&id.account_uuid),
        "org_uuid": s(&id.org_uuid),
        "subscription_type": id.subscription_type.map(|t| json!(t)).unwrap_or(Value::Null),
        "rate_limit_tier": s(&id.rate_limit_tier),
        "seat_tier": if re(&SEAT, r"^[a-z0-9_]{1,96}$").is_match(&seat) { json!(seat) } else { Value::Null },
        "observed_at": observed_at,
    });
    if let Some(role) = id.organization_role.filter(|r| !r.trim().is_empty()) {
        out["organization_role"] = json!(role);
    }
    out
}

fn obj_insert_all(out: &mut Map<String, Value>, from: &Value) {
    if let Value::Object(m) = from {
        for (k, v) in m {
            out.insert(k.clone(), v.clone());
        }
    }
}

/// `probeVmUsage({ exec, includeFable, timeoutMs, identity })`.
pub async fn probe_vm_usage(
    ports: &dyn UsagePorts,
    exec: &ProbeExec,
    include_fable: bool,
    timeout_ms: u64,
    identity: Option<&Value>,
) -> Value {
    if ports.crs_mock() {
        let raw = mock_usage();
        let parsed = parse_oauth_usage(&raw);
        let official = interpret_official_usage(&raw);
        let mut out = Map::new();
        out.insert("ok".into(), json!(true));
        out.insert("source".into(), json!("official-cc-usage"));
        out.insert("via".into(), json!("crs-mock"));
        out.insert(
            "interpretations".into(),
            compare_usage_interpretations(&raw),
        );
        out.insert("limits_present".into(), json!(true));
        obj_insert_all(&mut out, &parsed);
        for k in ["five_hour", "seven_day", "seven_day_sonnet"] {
            let v = if truthy(official.get(k)) {
                official[k].clone()
            } else {
                parsed[k].clone()
            };
            out.insert(k.into(), v);
        }
        let oi = &parsed["seven_day_oi"];
        out.insert(
            "fable".into(),
            if include_fable {
                json!({
                    "model": FABLE_PROBE_MODEL,
                    "status": 200,
                    "ok": true,
                    "limited": false,
                    "banned": false,
                    "utilization": nullish(js::get(Some(oi), "utilization"), None).cloned().unwrap_or(json!(0.21)),
                    "reset_at": or_null(js::get(Some(oi), "resets_at")),
                    "error": null,
                })
            } else {
                Value::Null
            },
        );
        out.insert("probed_at".into(), json!(iso_now(ports)));
        return Value::Object(out);
    }
    let profile_started_at = ports.now_ms();
    let (usage_res, profile_res) = tokio::join!(
        call_usage_get(ports, exec, timeout_ms),
        call_profile_get(ports, exec, timeout_ms)
    );
    let profile_ok = truthy(js::get(Some(&profile_res), "ok"));
    let profile_body = js::get(Some(&profile_res), "body")
        .cloned()
        .unwrap_or(Value::Null);
    let profile_identity = profile_ok.then(|| flatten_oauth_identity(&profile_body));
    let subscription = if profile_ok {
        oauth_subscription_from_profile(&profile_body, profile_started_at)
    } else {
        Value::Null
    };
    let profile_tier = or_null(js::get(Some(&subscription), "subscription_type"));
    let usage_status = usage_res.get("status").cloned().unwrap_or(Value::Null);
    let usage_ok = truthy(usage_res.get("ok"));
    let usage_body = usage_res.get("body");
    let usage_err_raw = js::or(&[
        js::get(js::get(usage_body, "error"), "message"),
        js::get(usage_body, "error"),
    ]);
    let usage_rate_limited = js::to_number(Some(&usage_status)) == 429.0
        && usage_status.is_number()
        || is_official_usage_rate_limited(&json!({
            "usage_status": usage_status,
            "usage_error": usage_err_raw.cloned().unwrap_or(Value::Null),
            "rate_limited": false,
        }));
    let usage_missing_scope = usage_scope_missing(&usage_res);
    let raw_body = match usage_body {
        Some(b @ Value::Object(_)) | Some(b @ Value::Array(_)) if usage_ok => b.clone(),
        _ => Value::Object(Map::new()),
    };
    let official = usage_ok.then(|| interpret_official_usage(&raw_body));
    let parsed = if usage_ok {
        parse_oauth_usage(&raw_body)
    } else {
        json!({
            "five_hour": null,
            "seven_day": null,
            "seven_day_sonnet": null,
            "seven_day_opus": null,
            "seven_day_oi": null,
            "usage_has_fable": null,
            "extra_usage": null,
        })
    };

    let mut fable = Value::Null;
    if include_fable && !usage_missing_scope {
        fable = probe_fable_entitlement(ports, exec, timeout_ms, identity, &FABLE_TIER_MODELS)
            .await
            .get("fable")
            .cloned()
            .unwrap_or(Value::Null);
        let has_fable_usage = parsed.get("usage_has_fable") == Some(&Value::Bool(true))
            || truthy(parsed.get("seven_day_oi"));
        if usage_ok && truthy(Some(&fable)) && has_fable_usage {
            fable["banned"] = json!(false);
            fable["plan_denied"] = json!(false);
        } else if usage_ok && truthy(js::get(Some(&fable), "banned")) {
            fable["banned"] = json!(false);
        }
    }

    let seven_day_oi = if truthy(parsed.get("seven_day_oi")) {
        parsed["seven_day_oi"].clone()
    } else {
        or_null(js::get(Some(&fable), "seven_day_oi"))
    };
    if truthy(Some(&fable)) && truthy(Some(&seven_day_oi)) {
        let st = js::str_or_empty(seven_day_oi.get("status")).to_lowercase();
        let u = nullish(seven_day_oi.get("utilization"), None);
        let oi_full = st == "rejected"
            || st == "rate_limited"
            || u.is_some_and(|u| js::to_number(Some(u)) >= 1.0);
        let util = nullish(u, nullish(fable.get("utilization"), None))
            .cloned()
            .unwrap_or(Value::Null);
        let reset = or_null(js::or(&[
            seven_day_oi.get("resets_at"),
            fable.get("reset_at"),
        ]));
        let limited = oi_full || (truthy(fable.get("limited")) && u.is_none());
        fable["utilization"] = util;
        fable["reset_at"] = reset;
        fable["limited"] = json!(limited);
    }

    let usage_denied = matches!(js::to_number(Some(&usage_status)), s if (s == 401.0 || s == 403.0) && usage_status.is_number());
    let profile_err_code = js::get(
        js::get(js::get(Some(&profile_res), "body"), "error"),
        "code",
    );
    let profile_status = js::get(Some(&profile_res), "status");
    let mut out = Map::new();
    out.insert(
        "ok".into(),
        json!(
            (usage_ok || (include_fable && truthy(js::get(Some(&fable), "ok")))) && !usage_denied
        ),
    );
    out.insert(
        "rate_limited".into(),
        json!(usage_rate_limited && !usage_ok),
    );
    out.insert(
        "retry_after_ms".into(),
        if usage_rate_limited {
            let r = parse_usage_retry_after_ms(usage_res.get("headers"), usage_body)
                .filter(|v| *v != 0.0);
            js::num(r.unwrap_or(15.0 * 60_000.0))
        } else {
            Value::Null
        },
    );
    out.insert("source".into(), json!("official-cc-usage"));
    out.insert(
        "via".into(),
        if truthy(usage_res.get("via")) {
            usage_res["via"].clone()
        } else {
            json!("go-worker")
        },
    );
    out.insert("usage_status".into(), usage_status.clone());
    out.insert("account_tier".into(), profile_tier.clone());
    out.insert(
        "account_tier_source".into(),
        if truthy(Some(&profile_tier)) {
            json!("profile")
        } else {
            Value::Null
        },
    );
    out.insert("subscription_type".into(), profile_tier.clone());
    out.insert(
        "rate_limit_tier".into(),
        or_null(js::get(Some(&subscription), "rate_limit_tier")),
    );
    out.insert("subscription_profile".into(), subscription.clone());
    let pid = |f: fn(&crate::mode::OauthIdentity) -> &Option<String>| {
        profile_identity
            .as_ref()
            .and_then(|i| f(i).clone())
            .filter(|s| !s.is_empty())
            .map(Value::String)
            .unwrap_or(Value::Null)
    };
    out.insert("email".into(), pid(|i| &i.email));
    out.insert("account_uuid".into(), pid(|i| &i.account_uuid));
    out.insert("org_uuid".into(), pid(|i| &i.org_uuid));
    let http_status = || {
        let s = if truthy(profile_status) {
            js::to_string(profile_status)
        } else {
            "0".into()
        };
        json!(format!("http_{s}"))
    };
    out.insert(
        "subscription_error".into(),
        if profile_ok {
            Value::Null
        } else if truthy(profile_err_code) {
            profile_err_code.cloned().unwrap_or(Value::Null)
        } else {
            http_status()
        },
    );
    out.insert(
        "profile_error".into(),
        if profile_ok {
            Value::Null
        } else if truthy(profile_err_code) {
            profile_err_code.cloned().unwrap_or(Value::Null)
        } else {
            json!("profile_unavailable")
        },
    );
    out.insert(
        "limits_present".into(),
        json!(usage_ok && is_complete_oauth_usage(&raw_body, Some(&parsed))),
    );
    out.insert("usage_scope_missing".into(), json!(usage_missing_scope));
    out.insert(
        "credential_scope_required".into(),
        if usage_missing_scope {
            json!("user:profile")
        } else {
            Value::Null
        },
    );
    out.insert(
        "usage_error".into(),
        if usage_ok {
            Value::Null
        } else if usage_missing_scope {
            json!("当前凭证缺少 user:profile scope，需导入完整 OAuth 后才能探测官方 /usage")
        } else if truthy(js::get(js::get(usage_body, "error"), "message")) {
            js::get(js::get(usage_body, "error"), "message")
                .cloned()
                .unwrap_or(Value::Null)
        } else if truthy(js::get(usage_body, "error")) {
            js::get(usage_body, "error").cloned().unwrap_or(Value::Null)
        } else {
            json!(format!("http_{}", js::to_string(usage_res.get("status"))))
        },
    );
    obj_insert_all(&mut out, &parsed);
    let pick = |k: &str| {
        let o = official
            .as_ref()
            .and_then(|o| o.get(k))
            .filter(|v| truthy(Some(v)));
        o.cloned()
            .unwrap_or_else(|| parsed.get(k).cloned().unwrap_or(Value::Null))
    };
    out.insert("five_hour".into(), pick("five_hour"));
    out.insert("seven_day".into(), pick("seven_day"));
    out.insert("seven_day_sonnet".into(), pick("seven_day_sonnet"));
    out.insert("seven_day_oi".into(), seven_day_oi);
    out.insert("extra_usage".into(), pick("extra_usage"));
    out.insert(
        "interpretations".into(),
        if usage_ok {
            compare_usage_interpretations(&raw_body)
        } else {
            Value::Null
        },
    );
    out.insert("fable".into(), fable);
    out.insert("probed_at".into(), json!(iso_now(ports)));
    Value::Object(out)
}

/// usage-probe.mjs `probeAccount({ exec, vm, includeFable, timeoutMs, identity })`: `probeVmUsage`, then a
/// separate profile read only when the result has neither `usage_scope_missing` nor `subscription_profile`
/// (only the CRS mock result lacks it).
pub async fn probe_account(
    ports: &dyn UsagePorts,
    exec: &ProbeExec,
    include_fable: bool,
    timeout_ms: Option<u64>,
    identity: Option<&Value>,
) -> Value {
    let result = probe_vm_usage(
        ports,
        exec,
        include_fable,
        timeout_ms.unwrap_or(20_000),
        identity,
    )
    .await;
    if truthy(result.get("usage_scope_missing")) || result.get("subscription_profile").is_some() {
        return result;
    }
    let started = ports.now_ms();
    let profile = ports
        .slot_oauth(
            exec,
            "profile",
            timeout_ms.filter(|t| *t != 0).unwrap_or(20_000),
        )
        .await;
    let ok = truthy(js::get(Some(&profile), "ok"));
    let body = js::get(Some(&profile), "body")
        .cloned()
        .unwrap_or(Value::Null);
    let identity = ok.then(|| flatten_oauth_identity(&body));
    let subscription = if ok {
        oauth_subscription_from_profile(&body, started)
    } else {
        Value::Null
    };
    let mut out = match result {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    out.insert(
        "subscription_type".into(),
        or_null(js::get(Some(&subscription), "subscription_type")),
    );
    out.insert(
        "rate_limit_tier".into(),
        or_null(js::get(Some(&subscription), "rate_limit_tier")),
    );
    out.insert("subscription_profile".into(), subscription);
    let s = |v: Option<String>| {
        v.filter(|s| !s.is_empty())
            .map(Value::String)
            .unwrap_or(Value::Null)
    };
    out.insert(
        "email".into(),
        s(identity.as_ref().and_then(|i| i.email.clone())),
    );
    out.insert(
        "account_uuid".into(),
        s(identity.as_ref().and_then(|i| i.account_uuid.clone())),
    );
    out.insert(
        "org_uuid".into(),
        s(identity.as_ref().and_then(|i| i.org_uuid.clone())),
    );
    let code = js::get(js::get(js::get(Some(&profile), "body"), "error"), "code");
    out.insert(
        "subscription_error".into(),
        if ok {
            Value::Null
        } else if truthy(code) {
            code.cloned().unwrap_or(Value::Null)
        } else {
            let st = js::get(Some(&profile), "status");
            json!(format!(
                "http_{}",
                if truthy(st) {
                    js::to_string(st)
                } else {
                    "0".into()
                }
            ))
        },
    );
    Value::Object(out)
}
