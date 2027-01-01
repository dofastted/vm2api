use crate::js::{Js, coalesce, or, path, prop, to_js_string, to_number, truthy};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;
use vm2_core::jscompat_local::string::js_trim;

fn re(p: &str) -> Regex {
    Regex::new(p).unwrap_or_else(|e| panic!("gate regex {p}: {e}"))
}

static FATAL_CREDENTIAL_COOLDOWN: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)oauth_invalid_grant|invalid_grant|refresh_token_missing|organization_disabled|oauth_revoked|token has been revoked|token_revoked|invalidated oauth token",
    )
});
static REFRESH_FAILURE: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)credential_refresh_failed|oauth_refresh|refresh_token_missing|refresh_token_invalid|invalid_grant|token has been revoked|token_revoked|invalidated oauth token|worker_output_invalid|refresh_rejected|refresh_denied",
    )
});
static GRANT_REVOKED: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)access token has been revoked|token has been revoked|token_revoked|invalidated oauth token|oauth_revoked",
    )
});
static INVALID_GRANT: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)oauth_invalid_grant|invalid_grant"));

fn s_or(v: Js<'_>) -> String {
    if truthy(v) {
        to_js_string(v)
    } else {
        String::new()
    }
}

fn s_nullish(v: Js<'_>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        other => to_js_string(other),
    }
}

fn num(v: Js<'_>) -> f64 {
    to_number(v)
}

pub fn expires_at_to_ms(v: Js<'_>) -> f64 {
    let n = num(v);
    let n = if n.is_nan() { 0.0 } else { n };
    if n == 0.0 {
        return 0.0;
    }
    if n < 10_000_000_000.0 { n * 1000.0 } else { n }
}

fn has_refresh_presence(c: Js<'_>) -> bool {
    ["has_refresh", "refresh_token", "refreshToken"]
        .iter()
        .any(|k| truthy(prop(c, k)))
}

fn vm_has_claude_credential(vm: &Value) -> bool {
    vm2_sched_helpers::oauth::has_credential_presence(vm.get("claude"))
}

pub fn kernel_process_up(h: Js<'_>) -> bool {
    vm2_sched_helpers::slotjobs::health::process_up(h)
}

pub fn kernel_busy(h: Js<'_>) -> bool {
    vm2_sched_helpers::slotjobs::health::busy(h)
}

pub fn kernel_reachable(h: Js<'_>) -> bool {
    kernel_process_up(h)
        && prop(h, "healthy") != Some(&Value::Bool(false))
        && prop(h, "recovering") != Some(&Value::Bool(true))
        && vm2_sched_helpers::slotjobs::health::cli_ready(h)
}

pub fn extract_kernel_ready_slots(h: Js<'_>) -> Option<u32> {
    let Value::Number(n) = prop(h, "ready_slots")? else {
        return None;
    };
    let n = n.as_f64()?;
    // Reject > u32::MAX instead of saturating; fall back to "not reported".
    (n.fract() == 0.0 && (0.0..=u32::MAX as f64).contains(&n)).then_some(n as u32)
}

/// Exclude pure process-slot exhaustion from admission busy: cleared on request end, unlike health busy.
pub fn kernel_admission_busy(h: Js<'_>) -> bool {
    kernel_busy(h)
        && (extract_kernel_ready_slots(h) != Some(0)
            || prop(h, "recovering") == Some(&Value::Bool(true))
            || prop(h, "ready") == Some(&Value::Bool(false))
            || num(prop(h, "closed_slots")) > 0.0
            || prop(h, "cli_pid")
                .and_then(Value::as_f64)
                .is_none_or(|pid| pid <= 0.0))
}

pub fn extract_kernel_max_concurrency(h: Js<'_>) -> Option<u32> {
    let Some(Value::Object(_)) = h else {
        return None;
    };
    let raw = coalesce(&[
        prop(h, "mode_b_effective_max_builders"),
        prop(h, "effective_max_builders"),
        prop(h, "max_builders"),
        prop(h, "max_concurrency"),
        prop(h, "runnable_capacity"),
        path(h, &["memory", "native_host", "slots"]),
    ]);
    match raw {
        None | Some(Value::Null) => return None,
        Some(Value::String(s)) if s.is_empty() => return None,
        _ => {}
    }
    let n = num(raw);
    if !n.is_finite() {
        return None;
    }
    let r = n.floor();
    (1.0..=256.0).contains(&r).then_some(r as u32)
}

pub fn slot_has_bound_proxy(vm: &Value) -> bool {
    if !truthy(vm.get("proxy_cli_enabled")) || !truthy(vm.get("proxy")) {
        return false;
    }
    let p = vm
        .get("proxy")
        .map(vm2_sched_helpers::slot::json_bridge::from_serde);
    vm2_sched_helpers::slot::naming::has_bound_exit(p.as_ref())
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum WorkerProxy {
    #[default]
    Unknown,
    Empty,
    Endpoint(String),
}

pub fn evaluate_proxy_sync(
    vm: &Value,
    worker: &WorkerProxy,
    egress_mode: &str,
) -> Option<&'static str> {
    let p = vm
        .get("proxy")
        .map(vm2_sched_helpers::slot::json_bridge::from_serde);
    if vm2_sched_helpers::slot::naming::is_local_egress_proxy(p.as_ref()) {
        return None;
    }
    if js_trim(egress_mode) == "transparent" {
        return None;
    }
    let want = vm2_sched_helpers::slot::socks::socks_proxy_endpoint(p.as_ref())?;
    match worker {
        WorkerProxy::Unknown => None,
        WorkerProxy::Empty => Some("worker_proxy_missing"),
        WorkerProxy::Endpoint(have) if have.is_empty() => Some("worker_proxy_missing"),
        WorkerProxy::Endpoint(have) if *have != want => Some("proxy_desynced"),
        WorkerProxy::Endpoint(_) => None,
    }
}

fn is_refresh_failure(ws: Js<'_>) -> bool {
    let class = s_or(or(prop(ws, "last_error_class"), prop(ws, "refresh_class")));
    if class.to_lowercase() == "retryable" {
        return false;
    }
    let cred = prop(ws, "credential");
    let err = [
        prop(ws, "last_error"),
        prop(ws, "error"),
        prop(ws, "code"),
        prop(cred, "last_error"),
        prop(cred, "refresh_error"),
        prop(cred, "credential_state"),
    ]
    .into_iter()
    .find(|v| truthy(*v))
    .map(|v| to_js_string(v))
    .unwrap_or_default();
    REFRESH_FAILURE.is_match(&err)
}

fn is_live_disk_grant(vm: &Value, ex: &Value) -> bool {
    let v = Some(vm);
    let e = Some(ex);
    let refresh_error = coalesce(&[
        prop(e, "refresh_error"),
        prop(v, "refresh_error"),
        path(v, &["claude", "refresh_error"]),
    ]);
    let reason = coalesce(&[
        prop(e, "schedule_disabled_reason"),
        prop(v, "schedule_disabled_reason"),
    ]);
    let blob = format!("{} {}", s_or(refresh_error), s_or(reason));
    if GRANT_REVOKED.is_match(&blob) || INVALID_GRANT.is_match(&blob) {
        return false;
    }
    truthy(prop(e, "has_token"))
        || truthy(prop(e, "has_refresh"))
        || truthy(prop(v, "has_token"))
        || truthy(prop(v, "has_access"))
        || truthy(prop(v, "has_refresh"))
        || truthy(path(v, &["claude", "has_access"]))
        || truthy(path(v, &["claude", "has_refresh"]))
}

fn is_leftover_grant_revoke_runtime(state: Js<'_>, vm: &Value) -> bool {
    let empty = Value::Object(Default::default());
    if !truthy(state) || !is_live_disk_grant(vm, &empty) {
        return false;
    }
    let reason = s_or(prop(state, "cooldown_reason"));
    GRANT_REVOKED.is_match(&reason) || FATAL_CREDENTIAL_COOLDOWN.is_match(&reason)
}

pub fn is_credential_runtime_blocked(state: Js<'_>, now: f64, vm: &Value) -> bool {
    if !truthy(state) {
        return false;
    }
    if is_leftover_grant_revoke_runtime(state, vm) {
        return false;
    }
    if s_or(prop(state, "status")) == "disabled" {
        return true;
    }
    let until = num(prop(state, "cooldown_until"));
    let until = if until.is_nan() { 0.0 } else { until };
    until > now && FATAL_CREDENTIAL_COOLDOWN.is_match(&s_or(prop(state, "cooldown_reason")))
}

fn current_access_outlives_grant_error_empty_vm(ex: &Value, now: f64) -> bool {
    let e = Some(ex);
    let reason = s_nullish(prop(e, "schedule_disabled_reason"));
    if GRANT_REVOKED.is_match(&reason) || INVALID_GRANT.is_match(&reason) {
        return false;
    }
    let exp = expires_at_to_ms(coalesce(&[prop(e, "expiresAt"), prop(e, "expires_at")]));
    if exp == 0.0 || exp <= now {
        return false;
    }
    truthy(prop(e, "has_token")) || truthy(prop(e, "has_access"))
}

fn probe_older_than_refresh(ex: &Value, quota: &Value) -> bool {
    let e = Some(ex);
    let q = Some(quota);
    let probe = s_or(
        [
            path(e, &["last_probe", "at"]),
            path(e, &["fable", "probed_at"]),
            path(q, &["last_probe", "at"]),
            path(q, &["fable", "probed_at"]),
        ]
        .into_iter()
        .find(|v| truthy(*v))
        .flatten(),
    );
    let refreshed = s_or(or(prop(e, "refreshed_at"), prop(e, "oauth_refreshed_at")));
    match (
        vm2_core::jscompat_local::time::date_parse(&probe),
        vm2_core::jscompat_local::time::date_parse(&refreshed),
    ) {
        (Some(p), Some(r)) => p < r,
        _ => false,
    }
}

fn is_test_probe_source(probe: Js<'_>) -> bool {
    let s = js_trim(&s_or(prop(probe, "source"))).to_lowercase();
    matches!(
        s.as_str(),
        "test-chat" | "kin-console-test" | "health-probe" | "kin-health-probe"
    )
}

fn is_grant_revoked(ex: &Value, quota: &Value, now: f64) -> bool {
    let e = Some(ex);
    let q = Some(quota);
    let empty_vm = Value::Object(Default::default());
    let live_disk = is_live_disk_grant(&empty_vm, ex);
    let stale = probe_older_than_refresh(ex, quota);
    let test_probe =
        is_test_probe_source(prop(e, "last_probe")) || is_test_probe_source(prop(q, "last_probe"));
    let mut bits: Vec<Js<'_>> = vec![prop(e, "schedule_disabled_reason")];
    if !current_access_outlives_grant_error_empty_vm(ex, now) {
        bits.push(prop(e, "refresh_error"));
    }
    if !live_disk {
        bits.push(path(e, &["runtime", "cooldown_reason"]));
        bits.push(prop(e, "cooldown_reason"));
    }
    if !stale {
        if !test_probe {
            bits.push(path(e, &["last_probe", "error"]));
            bits.push(path(e, &["last_probe", "message"]));
            bits.push(path(q, &["last_probe", "error"]));
        }
        bits.push(path(q, &["fable", "error"]));
        bits.push(path(e, &["fable", "error"]));
        bits.push(path(e, &["worker_credential", "last_error"]));
        bits.push(path(e, &["runtime", "worker_status", "last_error"]));
        bits.push(path(e, &["runtime", "worker_status", "error"]));
    }
    let joined: Vec<String> = bits
        .into_iter()
        .filter(|b| truthy(*b))
        .map(|b| to_js_string(b))
        .collect();
    GRANT_REVOKED.is_match(&joined.join(" "))
}

pub fn evaluate_credential_eligibility(
    vm: &Value,
    ws: Js<'_>,
    now: f64,
) -> (bool, Option<&'static str>) {
    let v = Some(vm);
    let ws = ws.filter(|w| !w.is_null());
    let cred = prop(ws, "credential");
    let vm_credential = vm_has_claude_credential(vm);
    let worker_credential = truthy(prop(cred, "has_access")) || truthy(prop(cred, "has_refresh"));
    if !vm_credential && !worker_credential {
        return (false, Some("no_credential"));
    }
    let exp_ms = {
        let a = expires_at_to_ms(path(v, &["claude", "expires_at"]));
        if a != 0.0 {
            a
        } else {
            expires_at_to_ms(prop(cred, "expires_at"))
        }
    };
    let refresh_present =
        has_refresh_presence(prop(v, "claude")) || truthy(prop(cred, "has_refresh"));
    let access_fresh = truthy(prop(cred, "has_access"))
        && prop(cred, "needs_refresh") != Some(&Value::Bool(true))
        && exp_ms != 0.0
        && exp_ms > now;
    let worker_live =
        prop(ws, "ok") == Some(&Value::Bool(true)) && (access_fresh || refresh_present);
    // Leftover last_error / refresh_error must not eject a worker that already rotated.
    let last_error = or(prop(ws, "last_error"), prop(ws, "error"));
    let mut ex = serde_json::Map::new();
    let mut wc = serde_json::Map::new();
    if let Some(le) = last_error {
        wc.insert("last_error".into(), le.clone());
    }
    ex.insert("worker_credential".into(), Value::Object(wc));
    if let Some(r) = prop(v, "schedule_disabled_reason") {
        ex.insert("schedule_disabled_reason".into(), r.clone());
    }
    ex.insert(
        "refreshed_at".into(),
        or(path(v, &["claude", "refreshed_at"]), None)
            .cloned()
            .unwrap_or(Value::Null),
    );
    let mut fable = serde_json::Map::new();
    if let Some(e) = path(v, &["claude", "refresh_error"]) {
        fable.insert("error".into(), e.clone());
    }
    let quota = serde_json::json!({ "fable": Value::Object(fable) });
    let leftover_revoke = is_grant_revoked(&Value::Object(ex), &quota, now);
    if leftover_revoke && !access_fresh && !worker_live {
        return (false, Some("oauth_revoked"));
    }
    let refresh_failure = is_refresh_failure(ws) || {
        let mut m = serde_json::Map::new();
        if let Some(e) = path(v, &["claude", "refresh_error"]) {
            m.insert("last_error".into(), e.clone());
        }
        is_refresh_failure(Some(&Value::Object(m)))
    };
    if exp_ms != 0.0 && exp_ms <= now && refresh_failure {
        return (false, Some("oauth_invalid_grant"));
    }
    if !worker_live && refresh_failure {
        return (false, Some("oauth_invalid_grant"));
    }
    if exp_ms != 0.0 && exp_ms <= now && !refresh_present {
        return (false, Some("oauth_expired"));
    }
    if exp_ms == 0.0 && ws.is_some() && !truthy(prop(cred, "has_access")) && !refresh_present {
        return (false, Some("oauth_unconfirmed"));
    }
    if kernel_busy(ws) {
        return (true, Some("slot_busy"));
    }
    if ws.is_some() && prop(ws, "ok") != Some(&Value::Bool(true)) && !refresh_present {
        return (false, Some("worker_unhealthy"));
    }
    if exp_ms != 0.0 && exp_ms <= now && refresh_present {
        return (true, Some("refresh_pending"));
    }
    (true, None)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DataPath {
    #[default]
    Local,
    Ssh,
    Direct,
    Offline,
}

fn direct_worker_answered(v: Js<'_>) -> bool {
    prop(v, "ok") == Some(&Value::Bool(true))
        || prop(v, "engine").and_then(Value::as_str) == Some("rust")
        || truthy(prop(v, "worker_version"))
}

#[derive(Clone, Copy, Debug)]
pub struct GateInput<'a> {
    pub vm: &'a Value,
    pub account: Option<&'a Value>,
    pub state: Option<&'a Value>,
    pub health: Option<&'a Value>,
    pub unreachable: bool,
    pub kernel_faulted: bool,
    pub worker_proxy: &'a WorkerProxy,
    pub egress_mode: &'a str,
    pub max_concurrency: Option<f64>,
    pub data_path: DataPath,
    pub now: f64,
}

pub fn claude_node_gate(i: &GateInput<'_>) -> Option<String> {
    let vm = i.vm;
    if !truthy(Some(vm)) {
        return None;
    }
    if let Some(a) = i.account.filter(|a| truthy(Some(a))) {
        let st = prop(Some(a), "status");
        if truthy(st) && st.and_then(Value::as_str) != Some("active") {
            return Some("account_disabled".into());
        }
    }
    if !slot_has_bound_proxy(vm) {
        return Some("proxy_required".into());
    }
    if let Some(r) = evaluate_proxy_sync(vm, i.worker_proxy, i.egress_mode) {
        return Some(r.into());
    }
    if i.kernel_faulted {
        return Some("kernel_faulted".into());
    }
    let ws = i.health.filter(|h| !h.is_null());
    let worker_unavailable = i.unreachable
        || (ws.is_some()
            && ((i.data_path == DataPath::Direct && !direct_worker_answered(ws))
                || (i.data_path == DataPath::Ssh
                    && prop(ws, "status")
                        .is_some_and(|s| to_number(Some(s)) == 0.0 && is_num_zero(s))
                    && prop(ws, "ok") != Some(&Value::Bool(true)))));
    if i.data_path == DataPath::Offline {
        return Some("node_offline".into());
    }
    let credential_known = ws.is_some() || worker_unavailable || vm_has_claude_credential(vm);
    if credential_known {
        let w = if worker_unavailable { None } else { ws };
        let (ok, reason) = evaluate_credential_eligibility(vm, w, i.now);
        if !ok {
            return reason.map(str::to_owned);
        }
    }
    if is_credential_runtime_blocked(i.state, i.now, vm) {
        return Some("credential_blocked".into());
    }
    if let Some(m) = i.max_concurrency {
        if m.is_finite() && m <= 0.0 {
            return Some("concurrency_disabled".into());
        }
    }
    if worker_unavailable {
        return Some("node_offline".into());
    }
    if ws.is_some() && !kernel_busy(ws) && kernel_process_up(ws) && !kernel_reachable(ws) {
        return Some("worker_unhealthy".into());
    }
    None
}

fn is_num_zero(v: &Value) -> bool {
    matches!(v, Value::Number(n) if n.as_f64() == Some(0.0))
}

#[derive(Clone, Debug, PartialEq)]
pub struct CachedHealth {
    pub at_ms: f64,
    pub value: Value,
}

#[derive(Clone, Debug, Default)]
pub struct GateLive {
    pub health: Option<CachedHealth>,
    pub unreachable_at_ms: Option<f64>,
    pub kernel_faulted: bool,
    pub worker_proxy: WorkerProxy,
    pub egress_mode: String,
    pub data_path: DataPath,
}

#[derive(Clone, Debug)]
pub struct PoolCfg {
    pub worker_health_ttl_ms: Value,
    pub capacity: Value,
}

impl PoolCfg {
    pub fn from_routing(routing: &Value) -> Self {
        let r = Some(routing);
        let pool = prop(r, "pool");
        Self {
            worker_health_ttl_ms: prop(pool, "worker_health_ttl_ms")
                .filter(|v| !v.is_null())
                .cloned()
                .unwrap_or(Value::from(5000)),
            capacity: serde_json::json!({"capacity_defaults":vm2_core::routing::capacity::table(routing)}),
        }
    }

    pub fn gate_ttl_ms(&self) -> f64 {
        let n = num(Some(&self.worker_health_ttl_ms));
        let n = if n.is_nan() || n == 0.0 { 5_000.0 } else { n };
        n.max(5_000.0)
    }
}

pub fn effective_max_concurrency(vm: &Value, account: Option<&Value>, cfg: &PoolCfg) -> f64 {
    vm2_core::routing::capacity::Capacity::resolve(&cfg.capacity, vm, account, false)
        .max_concurrency()
        .as_f64()
        .expect("validated concurrency")
}

pub fn worker_health_window_ms(ttl_ms: f64) -> f64 {
    ttl_ms.max(5_000.0) * 6.0
}

pub fn gate_reason(
    raw: &Value,
    account: Option<&Value>,
    state: Option<&Value>,
    live: &GateLive,
    pool: &PoolCfg,
    now: f64,
) -> Option<String> {
    let window = worker_health_window_ms(pool.gate_ttl_ms());
    let health = live
        .health
        .as_ref()
        .filter(|c| now - c.at_ms <= window)
        .map(|c| &c.value);
    let unreachable_at = live.unreachable_at_ms.unwrap_or(0.0);
    let unreachable = unreachable_at > 0.0 && now - unreachable_at <= window;
    let max_concurrency = Some(effective_max_concurrency(raw, account, pool));
    claude_node_gate(&GateInput {
        vm: raw,
        account,
        state,
        health,
        unreachable,
        kernel_faulted: live.kernel_faulted,
        worker_proxy: &live.worker_proxy,
        egress_mode: &live.egress_mode,
        max_concurrency,
        data_path: live.data_path,
        now,
    })
}

fn quota_ratio_to_pct(v: Js<'_>) -> Option<f64> {
    match v {
        None | Some(Value::Null) => return None,
        Some(Value::String(s)) if s.is_empty() => return None,
        _ => {}
    }
    let n = num(v);
    if !n.is_finite() || n < 0.0 {
        return None;
    }
    let pct = if n <= 1.5 { n * 100.0 } else { n };
    Some((vm2_core::jscompat_local::math_round(pct * 10.0) / 10.0).clamp(0.0, 100.0))
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct QuotaDetails {
    pub u5: f64,
    pub u7: f64,
    pub u_fable_7d: f64,
    pub reset_5h_ms: Option<f64>,
    pub reset_7d_ms: Option<f64>,
}

pub fn quota_details(vm: &Value, acct: Option<&Value>, now: f64) -> QuotaDetails {
    use vm2_sched_helpers::panel::slots::quota::{
        header_hard_blocked, list_quota_from_headers, parse_reset_ms,
    };
    let unified = or(prop(acct, "unified"), prop(Some(vm), "unified")).filter(|u| truthy(Some(u)));
    let empty = Value::Object(Default::default());
    let listed = list_quota_from_headers(Some(unified.unwrap_or(&empty)), now);
    let l = Some(&listed);
    let u5_raw = quota_ratio_to_pct(prop(l, "utilization_5h")).unwrap_or(0.0);
    let u7_raw = quota_ratio_to_pct(prop(l, "utilization_7d")).unwrap_or(0.0);
    let u5 = if header_hard_blocked(unified, "5h", now) {
        100.0
    } else {
        u5_raw
    };
    let u7 = if header_hard_blocked(unified, "7d", now) {
        100.0
    } else {
        u7_raw
    };
    let oi_reset = parse_reset_ms(coalesce(&[
        prop(l, "reset_7d_oi"),
        path(unified, &["7d_oi", "reset"]),
        prop(unified, "reset_7d_oi"),
    ]));
    let oi_status = s_or(
        [
            prop(l, "status_7d_oi"),
            path(unified, &["7d_oi", "status"]),
            prop(unified, "status_7d_oi"),
        ]
        .into_iter()
        .find(|v| truthy(*v))
        .flatten(),
    )
    .to_lowercase();
    let oi_rejected = (oi_status == "rejected" || oi_status == "rate_limited")
        && !(oi_reset.is_finite() && oi_reset <= now);
    let u_fable_raw = quota_ratio_to_pct(coalesce(&[
        prop(l, "utilization_7d_oi"),
        path(unified, &["7d_oi", "utilization"]),
    ]))
    .unwrap_or(0.0);
    let u_fable_7d = if oi_rejected { 100.0 } else { u_fable_raw };
    let r5 = parse_reset_ms(coalesce(&[
        prop(l, "reset_5h"),
        path(unified, &["5h", "resets_at"]),
        path(unified, &["5h", "reset"]),
        prop(Some(vm), "reset_5h"),
    ]));
    let r7 = parse_reset_ms(coalesce(&[
        prop(l, "reset_7d"),
        path(unified, &["7d", "resets_at"]),
        path(unified, &["7d", "reset"]),
        prop(Some(vm), "reset_7d"),
    ]));
    QuotaDetails {
        u5,
        u7,
        u_fable_7d,
        reset_5h_ms: (r5.is_finite() && r5 > 0.0).then(|| r5.floor()),
        reset_7d_ms: (r7.is_finite() && r7 > 0.0).then(|| r7.floor()),
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SnapEntry {
    pub account: Option<Value>,
    pub state: Option<Value>,
}

pub fn resolve_gate_entry<'a>(
    vm_id: &str,
    raw: &Value,
    slot_account_uuid: Option<&str>,
    by_account: &'a [(String, SnapEntry)],
) -> (Option<&'a Value>, Option<&'a Value>) {
    let key = crate::claude::resolve_account_session_key(raw);
    if let Some((uuid, org)) = vm2_sched_helpers::claude::scoped_identity(&key) {
        let find = |id: &str| by_account.iter().rev().find(|(k, _)| k == id);
        let entry = find(&key).or_else(|| {
            find(uuid).filter(|(_, e)| {
                e.account
                    .as_ref()
                    .and_then(Value::as_object)
                    .is_some_and(|row| vm2_sched_helpers::claude::legacy_matches(row, org, vm_id))
            })
        });
        return entry.map_or((None, None), |(_, e)| {
            (e.account.as_ref(), e.state.as_ref())
        });
    }
    let account_id = slot_account_uuid
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            [
                path(Some(raw), &["claude", "account_uuid"]),
                prop(Some(raw), "account_uuid"),
            ]
            .into_iter()
            .find(|v| truthy(*v))
            .flatten()
            .map(|v| to_js_string(Some(v)))
        })
        .unwrap_or_else(|| vm_id.to_owned());
    let by_id = by_account
        .iter()
        .rev()
        .find(|(k, _)| *k == account_id)
        .map(|(_, e)| e);
    let entry = by_id.or_else(|| {
        by_account.iter().map(|(_, e)| e).find(|e| {
            let vm = coalesce(&[
                prop(e.state.as_ref(), "vm_id"),
                prop(e.account.as_ref(), "vm_id"),
            ]);
            truthy(vm) && to_js_string(vm) == vm_id
        })
    });
    match entry {
        None => (None, None),
        Some(e) => (
            e.account.as_ref().filter(|a| truthy(Some(a))),
            e.state.as_ref().filter(|s| truthy(Some(s))),
        ),
    }
}

pub fn read_worker_files(project_root: &str, vm_id: &str, run_root: &str) -> (WorkerProxy, String) {
    if project_root.is_empty() {
        return (WorkerProxy::Unknown, String::new());
    }
    let file = if !run_root.is_empty() && !vm_id.is_empty() {
        std::path::Path::new(run_root)
            .join(vm_id)
            .join("worker.json")
    } else {
        std::path::Path::new(project_root)
            .join("vms")
            .join(vm_id)
            .join("run")
            .join("worker.json")
    };
    let doc: Option<Value> = std::fs::read(&file)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    let Some(doc) = doc.filter(|d| truthy(Some(d)) && (d.is_object() || d.is_array())) else {
        return (WorkerProxy::Unknown, String::new());
    };
    let url = doc.get("proxy_url").cloned();
    let mut p = serde_json::Map::new();
    if let Some(u) = url {
        p.insert("url".into(), u);
    }
    let pj = vm2_sched_helpers::slot::json_bridge::from_serde(&Value::Object(p));
    let proxy = match vm2_sched_helpers::slot::socks::socks_proxy_endpoint(Some(&pj)) {
        Some(e) if !e.is_empty() => WorkerProxy::Endpoint(e),
        _ => WorkerProxy::Empty,
    };
    let egress = js_trim(&s_or(doc.get("egress_mode"))).to_owned();
    (proxy, egress)
}

#[cfg(test)]
mod kernel_ready_slots_tests {
    use super::{extract_kernel_ready_slots, kernel_admission_busy};
    use serde_json::json;

    #[test]
    fn a_full_crag_kernel_is_not_busy_for_every_request() {
        let mut health = json!({"ok": true, "ready": true, "recovering": false, "closed_slots": 0,
            "cli_pid": 48, "ready_slots": 0, "active": 2, "dataplane": "crag", "kernel_version": "v2"});
        assert!(!kernel_admission_busy(Some(&health)));
        health["recovering"] = json!(true);
        assert!(kernel_admission_busy(Some(&health)));
    }

    #[test]
    fn extracts_a_whole_number_and_rejects_everything_else() {
        assert_eq!(
            extract_kernel_ready_slots(Some(&json!({"ready_slots": 12}))),
            Some(12)
        );
        assert_eq!(
            extract_kernel_ready_slots(Some(&json!({"ready_slots": 0}))),
            Some(0)
        );
        assert_eq!(extract_kernel_ready_slots(Some(&json!({}))), None);
        assert_eq!(
            extract_kernel_ready_slots(Some(&json!({"ready_slots": null}))),
            None
        );
        assert_eq!(
            extract_kernel_ready_slots(Some(&json!({"ready_slots": "12"}))),
            None
        );
        assert_eq!(
            extract_kernel_ready_slots(Some(&json!({"ready_slots": 1.5}))),
            None
        );
        assert_eq!(
            extract_kernel_ready_slots(Some(&json!({"ready_slots": -1}))),
            None
        );
        assert_eq!(
            extract_kernel_ready_slots(Some(&json!({
                "ready_slots": u32::MAX as i64 + 1
            }))),
            None
        );
        assert_eq!(extract_kernel_ready_slots(None), None);
    }
}
