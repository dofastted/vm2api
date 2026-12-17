//! The 238 node gate and the live parts of `buildTelemetryBatch` (TOPO-V1 / V2 / quota):
//!
//! - [`claude_node_gate`]: scheduler/node-gates.mjs:107 `claudeNodeGate` with the
//!   pool/schedule-eligibility.mjs helpers it calls (`slotHasBoundProxy`, `evaluateProxySync`,
//!   `evaluateCredentialEligibility`, `isCredentialRuntimeBlocked`, `isGrantRevoked`, ...) and the
//!   transport/rust-kernel-client.mjs health predicates;
//! - [`gate_reason`]: scheduler-runtime.mjs:3909 `#claudeNodeGateReason` (health-cache freshness,
//!   `workerUnreachable`, `effectiveMaxConcurrency`) over [`GateLive`];
//! - [`quota_details`]: scheduler-runtime.mjs:657 `extractQuotaDetailsForVm` (Claude branch), the
//!   5h / 7d / Fable-7d utilisation and the reset times Node pushes when the data plane is not
//!   Rust-owned.
//!
//! Pure functions: the caller resolves every live input (raw vm.json, account row, runtime state,
//! cached worker health, `kernelFaults`, worker.json) and hands them in.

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

/// `String(v || '')`.
fn s_or(v: Js<'_>) -> String {
    if truthy(v) {
        to_js_string(v)
    } else {
        String::new()
    }
}

/// `String(v ?? '')`.
fn s_nullish(v: Js<'_>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        other => to_js_string(other),
    }
}

/// `Number(v)` with `undefined` → NaN.
fn num(v: Js<'_>) -> f64 {
    to_number(v)
}

/// `expiresAtToMs(v)` (oauth-credentials.mjs:316): `Number(v) || 0`, seconds → ms.
pub fn expires_at_to_ms(v: Js<'_>) -> f64 {
    let n = num(v);
    let n = if n.is_nan() { 0.0 } else { n };
    if n == 0.0 {
        return 0.0;
    }
    if n < 10_000_000_000.0 { n * 1000.0 } else { n }
}

/// `hasRefreshPresence(claude)`.
fn has_refresh_presence(c: Js<'_>) -> bool {
    ["has_refresh", "refresh_token", "refreshToken"]
        .iter()
        .any(|k| truthy(prop(c, k)))
}

/// `vmHasClaudeCredential(vm)` = `hasCredentialPresence(vm?.claude)` (a missing `claude` is the
/// `= {}` default: no credential).
fn vm_has_claude_credential(vm: &Value) -> bool {
    vm2_sched_helpers::oauth::has_credential_presence(vm.get("claude"))
}

// ------------------------------------------------------------------- rust-kernel-client.mjs

/// `rustKernelProcessUp(health)` (:1050).
pub fn kernel_process_up(h: Js<'_>) -> bool {
    vm2_sched_helpers::slotjobs::health::process_up(h)
}

/// `rustKernelBusy(health)` (:1079).
pub fn kernel_busy(h: Js<'_>) -> bool {
    vm2_sched_helpers::slotjobs::health::busy(h)
}

/// `rustKernelReachable(health)` (:1093).
pub fn kernel_reachable(h: Js<'_>) -> bool {
    kernel_process_up(h)
        && prop(h, "healthy") != Some(&Value::Bool(false))
        && prop(h, "recovering") != Some(&Value::Bool(true))
        && vm2_sched_helpers::slotjobs::health::cli_ready(h)
}

/// `ready_slots` of the wrap kernel as a whole number, when it reports one. `None` for
/// anything but a non-negative integer: a missing field, a string, or a negative number all
/// mean "not reported", which leaves admission to the seat estimate.
pub fn extract_kernel_ready_slots(h: Js<'_>) -> Option<u32> {
    let Value::Number(n) = prop(h, "ready_slots")? else {
        return None;
    };
    let n = n.as_f64()?;
    // Reject integers beyond `u32::MAX` (a saturating `as u32` cast would turn them into
    // misleading values) and keep the "not reported" fallback for them.
    (n.fract() == 0.0 && (0.0..=u32::MAX as f64).contains(&n)).then_some(n as u32)
}

/// The health gate still treats a live, full CLI as reachable. Only the scheduler's
/// all-request busy bit needs to exclude pure process-slot exhaustion.
pub fn kernel_admission_busy(h: Js<'_>) -> bool {
    kernel_busy(h)
        && (extract_kernel_ready_slots(h) != Some(0)
            || prop(h, "recovering") == Some(&Value::Bool(true))
            || prop(h, "ready") == Some(&Value::Bool(false))
            || num(prop(h, "closed_slots")) > 0.0
            || vm2_sched_helpers::slotjobs::health::crag_v2_active(h)
            || prop(h, "cli_pid")
                .and_then(Value::as_f64)
                .is_none_or(|pid| pid <= 0.0))
}

/// `extractKernelMaxConcurrency(health)` (pool-scheduler.mjs:131).
pub fn extract_kernel_max_concurrency(h: Js<'_>) -> Option<u32> {
    let Some(Value::Object(_)) = h else {
        return None;
    };
    let raw = coalesce(&[
        prop(h, "mode_b_effective_max_builders"),
        prop(h, "effective_max_builders"),
        prop(h, "max_builders"),
        prop(h, "max_concurrency"),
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

// --------------------------------------------------------------- schedule-eligibility.mjs

/// `slotHasBoundProxy(vm)`.
pub fn slot_has_bound_proxy(vm: &Value) -> bool {
    if !truthy(vm.get("proxy_cli_enabled")) || !truthy(vm.get("proxy")) {
        return false;
    }
    let p = vm
        .get("proxy")
        .map(vm2_sched_helpers::slot::json_bridge::from_serde);
    vm2_sched_helpers::slot::naming::has_bound_exit(p.as_ref())
}

/// What `readWorkerProxyEndpoint(projectRoot, vmId)` answered: `Unknown` (`undefined`: no
/// project root, worker.json missing / not an object / unreadable), `Empty` (`null`), or the
/// `host:port` endpoint.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum WorkerProxy {
    #[default]
    Unknown,
    Empty,
    Endpoint(String),
}

/// `evaluateProxySync({ vm, workerProxyEndpoint, egressMode })` → the failing reason.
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

/// `isRefreshFailure(workerStatus)`.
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

/// `isLiveDiskGrant(vm, extras)`.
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

/// `isLeftoverGrantRevokeRuntime(state, vm, extras={})`.
fn is_leftover_grant_revoke_runtime(state: Js<'_>, vm: &Value) -> bool {
    let empty = Value::Object(Default::default());
    if !truthy(state) || !is_live_disk_grant(vm, &empty) {
        return false;
    }
    let reason = s_or(prop(state, "cooldown_reason"));
    GRANT_REVOKED.is_match(&reason) || FATAL_CREDENTIAL_COOLDOWN.is_match(&reason)
}

/// `isCredentialRuntimeBlocked(state, now, vm)`.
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

/// `currentAccessOutlivesGrantError(vm = {}, extras, now)` — only called with `extras.vm`
/// missing from `evaluateCredentialEligibility`, i.e. `vm = {}`.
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

/// `probeOlderThanRefresh(extras, quota)`.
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

/// `TEST_PROBE_SOURCES.has(String(probe?.source || source || '').trim().toLowerCase())`.
fn is_test_probe_source(probe: Js<'_>) -> bool {
    let s = js_trim(&s_or(prop(probe, "source"))).to_lowercase();
    matches!(
        s.as_str(),
        "test-chat" | "kin-console-test" | "health-probe" | "kin-health-probe"
    )
}

/// `isGrantRevoked(extras, quota)` as `evaluateCredentialEligibility` calls it (no `extras.vm`).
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

/// `evaluateCredentialEligibility({ vm, workerStatus, now })` → `(ok, reason)`.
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
    // accessTtlMs(vm.claude.expires_at, cred) = expiresAtToMs(a) || expiresAtToMs(cred.expires_at)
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

// ------------------------------------------------------------------------ node-gates.mjs

/// `vmNodeDataPath(vm)` (cluster/placement.mjs:83).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DataPath {
    #[default]
    Local,
    Ssh,
    Direct,
    Offline,
}

/// `directWorkerAnswered(value)`.
fn direct_worker_answered(v: Js<'_>) -> bool {
    prop(v, "ok") == Some(&Value::Bool(true))
        || prop(v, "engine").and_then(Value::as_str) == Some("rust")
        || truthy(prop(v, "worker_version"))
}

/// The inputs of `claudeNodeGate({...})`.
#[derive(Clone, Copy, Debug)]
pub struct GateInput<'a> {
    /// Raw vm.json.
    pub vm: &'a Value,
    /// accounts row (`status`, `unified`), `None` = null.
    pub account: Option<&'a Value>,
    /// Merged runtime state (`status`, `cooldown_*`), `None` = null.
    pub state: Option<&'a Value>,
    /// Last worker health: `None` = never probed / too old (`undefined`), `Some(Null)` = null.
    pub health: Option<&'a Value>,
    pub unreachable: bool,
    pub kernel_faulted: bool,
    pub worker_proxy: &'a WorkerProxy,
    pub egress_mode: &'a str,
    /// Effective request concurrency (`None` = unknown).
    pub max_concurrency: Option<f64>,
    pub data_path: DataPath,
    pub now: f64,
}

/// `claudeNodeGate(...)` (node-gates.mjs:107): the 238 rejection reason, `None` when schedulable.
pub fn claude_node_gate(i: &GateInput<'_>) -> Option<String> {
    let vm = i.vm;
    if !truthy(Some(vm)) {
        return None;
    }
    // PS238 checkEligibility: accounts row disabled.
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
    // `health === undefined ? null : health`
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

/// `workerStatus?.status === 0` (strict: the number zero).
fn is_num_zero(v: &Value) -> bool {
    matches!(v, Value::Number(n) if n.as_f64() == Some(0.0))
}

// --------------------------------------------------------- scheduler-runtime.mjs gate context

/// One cached worker health reading (`poolScheduler.healthCache.get(vmId)`).
#[derive(Clone, Debug, PartialEq)]
pub struct CachedHealth {
    pub at_ms: f64,
    pub value: Value,
}

/// The per-slot live inputs `#claudeNodeGateReason` reads besides the records.
#[derive(Clone, Debug, Default)]
pub struct GateLive {
    /// `poolScheduler.healthCache.get(vmId)`.
    pub health: Option<CachedHealth>,
    /// `poolScheduler.workerUnreachable.get(vmId)?.at` (0 / `None` = not marked).
    pub unreachable_at_ms: Option<f64>,
    /// `kernelFaults.has(vmId)`.
    pub kernel_faulted: bool,
    /// `readWorkerProxyEndpoint(projectRoot, vmId)`.
    pub worker_proxy: WorkerProxy,
    /// `readWorkerEgressMode(projectRoot, vmId)`.
    pub egress_mode: String,
    /// `vmNodeDataPath(vm)`.
    pub data_path: DataPath,
}

/// The pool settings `#claudeNodeGateReason` reads (`poolScheduler.config`, `accountQuota`).
#[derive(Clone, Debug)]
pub struct PoolCfg {
    /// `config.worker_health_ttl_ms` (`{ ...DEFAULT_CONFIG, ...routing.pool }`, default 5000).
    pub worker_health_ttl_ms: Value,
    /// `config.default_max_per_account` (`Number(routing.concurrency?.default_max_per_account ?? 2)`).
    pub default_max_per_account: f64,
    /// AccountQuota `tiers` source (routing.tiers).
    pub tiers: Option<Value>,
}

impl PoolCfg {
    /// The pool as routing-runtime.mjs:1147 `poolSchedulerConfig()` and the AccountQuota built from
    /// routing.json see it.
    pub fn from_routing(routing: &Value) -> Self {
        let r = Some(routing);
        let pool = prop(r, "pool");
        let conc = prop(r, "concurrency");
        let dm = prop(conc, "default_max_per_account").filter(|v| !v.is_null());
        Self {
            worker_health_ttl_ms: prop(pool, "worker_health_ttl_ms")
                .filter(|v| !v.is_null())
                .cloned()
                .unwrap_or(Value::from(5000)),
            default_max_per_account: dm.map_or(2.0, |v| to_number(Some(v))),
            tiers: prop(r, "tiers").cloned(),
        }
    }

    /// `Math.max(5_000, Number(config.worker_health_ttl_ms) || 5_000)`.
    pub fn gate_ttl_ms(&self) -> f64 {
        let n = num(Some(&self.worker_health_ttl_ms));
        let n = if n.is_nan() || n == 0.0 { 5_000.0 } else { n };
        n.max(5_000.0)
    }
}

/// `parseConcurrency(value, fallback)` (pool-scheduler.mjs:280).
fn parse_concurrency(v: Js<'_>, fallback: f64) -> f64 {
    match v {
        None | Some(Value::Null) => fallback,
        Some(Value::String(s)) if s.is_empty() => fallback,
        _ => {
            let n = num(v);
            if n.is_finite() { n.max(0.0) } else { fallback }
        }
    }
}

/// `vmTierOf(vm)` (pool-scheduler.mjs:319).
fn vm_tier_of(vm: &Value) -> Option<String> {
    let v = Some(vm);
    let t = or(
        path(v, &["claude", "account_tier"]),
        prop(v, "account_tier"),
    );
    if truthy(t) {
        return Some(to_js_string(or(
            path(v, &["claude", "account_tier"]),
            prop(v, "account_tier"),
        )));
    }
    if truthy(path(v, &["claude", "has_access"])) || truthy(prop(v, "has_token")) {
        return Some("pro".into());
    }
    None
}

/// `accountQuota.limitFor(account, accountQuota.policyFor(account, { tier }))` (account-quota.mjs
/// :2649 / :1752); only `max_concurrency` of the policy matters here.
fn account_limit_for(acc: Option<&Value>, tier: Option<&str>, cfg: &PoolCfg) -> f64 {
    let a = acc;
    if truthy(prop(a, "concurrency_override")) {
        let n = num(prop(a, "max_concurrency"));
        if n.is_finite() && n >= 0.0 {
            return n;
        }
    }
    // policyFor: resolveTierPolicy({ tiers, quota, concurrency }, unified.account_tier || account_tier || tier)
    let tier_raw = [
        path(a, &["unified", "account_tier"]),
        prop(a, "account_tier"),
    ]
    .into_iter()
    .find(|v| truthy(*v))
    .flatten()
    .map(|v| to_js_string(Some(v)))
    .or_else(|| tier.map(str::to_owned))
    .unwrap_or_default();
    let mut policy =
        vm2_sched_helpers::panel::slots::quota::resolve_tier_policy(cfg.tiers.as_ref(), &tier_raw);
    // `applyVmQuotaPolicy` (the slot's quota override) never touches `max_concurrency`, and the
    // normalized tier policy always carries a finite one (`clampConcurrency`), so `limitFor` ends
    // here; its `acc.max_concurrency` / `defaultMax()` fallbacks are unreachable.
    policy = vm2_sched_helpers::panel::slots::quota::apply_vm_quota_policy(&policy, None);
    let from_policy = num(policy.get("max_concurrency"));
    if from_policy.is_finite() && from_policy >= 0.0 {
        return from_policy;
    }
    let n = num(prop(a, "max_concurrency"));
    if n.is_finite() && n >= 0.0 { n } else { 2.0 }
}

/// `poolScheduler.effectiveMaxConcurrency(vm, account, fallback)` (pool-scheduler.mjs:1480).
pub fn effective_max_concurrency(vm: &Value, account: Option<&Value>, cfg: &PoolCfg) -> f64 {
    let fallback = if cfg.default_max_per_account.is_finite() {
        cfg.default_max_per_account
    } else {
        2.0
    };
    let v = Some(vm);
    if truthy(path(v, &["policy", "concurrencyOverride"])) {
        return parse_concurrency(path(v, &["policy", "maxConcurrency"]), fallback);
    }
    let from_quota = account_limit_for(account, vm_tier_of(vm).as_deref(), cfg);
    if from_quota.is_finite() {
        return from_quota.max(0.0);
    }
    parse_concurrency(path(v, &["policy", "maxConcurrency"]), fallback)
}

/// Health samples remain usable across six probe intervals, including short misses.
pub fn worker_health_window_ms(ttl_ms: f64) -> f64 {
    ttl_ms.max(5_000.0) * 6.0
}

/// `#claudeNodeGateReason(vm, resolved, ctx, now)` (scheduler-runtime.mjs:3909).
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

// ----------------------------------------------------------- extractQuotaDetailsForVm (Claude)

/// `normalizeQuotaRatioToPct(val)` (scheduler-runtime.mjs:641).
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

/// The Claude quota figures of one slot (`extractQuotaDetailsForVm`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct QuotaDetails {
    pub u5: f64,
    pub u7: f64,
    pub u_fable_7d: f64,
    pub reset_5h_ms: Option<f64>,
    pub reset_7d_ms: Option<f64>,
}

/// `extractQuotaDetailsForVm(vm, acct, now)` (scheduler-runtime.mjs:657), Claude branch.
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

// ------------------------------------------------- #resolveClaudeGateInputs / worker.json

/// One scheduling-snapshot entry (`byAccountId` value): `{ account, state }`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SnapEntry {
    pub account: Option<Value>,
    pub state: Option<Value>,
}

/// `#resolveClaudeGateInputs(vm, ctx)` (scheduler-runtime.mjs:3895) on an authoritative snapshot:
/// the account id is `accountIdByVmId.get(vmId)` — `#buildSnapshotFromParts` (:2504) fills it with
/// `accountIdOf(vm, projectRoot)` (pool-scheduler.mjs:272: the slot credential file's
/// `account_uuid`, `slot_account_uuid` here), and `normalizeSchedulingSnapshot` (scheduler-cache
/// .mjs:68) with `claude.account_uuid || account_uuid || vmId` —, then the entry by account id,
/// else `byAccountVmId` (the first entry, in snapshot order, whose `state.vm_id ?? account.vm_id`
/// is this slot). Returns `(account, state)`.
pub fn resolve_gate_entry<'a>(
    vm_id: &str,
    raw: &Value,
    slot_account_uuid: Option<&str>,
    by_account: &'a [(String, SnapEntry)],
) -> (Option<&'a Value>, Option<&'a Value>) {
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

/// `readWorkerProxyEndpoint(projectRoot, vmId)` + `readWorkerEgressMode(projectRoot, vmId)`
/// (vm/vm-runtime.mjs:909/:920) over `workerPaths(projectRoot, vmId)`: the run dir is
/// `<KIN_SLOT_RUN_ROOT>/<id>` when set, else `<project>/vms/<id>/run` (the record's own
/// `runtime.worker_run_dir` is not consulted: Node passes `{ id }` as the vm).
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
    use super::extract_kernel_ready_slots;
    use serde_json::json;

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
        // Not reported: missing, null, string, fractional, negative.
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
        // Beyond `u32::MAX` must stay "not reported" (a saturating cast would lie).
        assert_eq!(
            extract_kernel_ready_slots(Some(&json!({
                "ready_slots": u32::MAX as i64 + 1
            }))),
            None
        );
        assert_eq!(extract_kernel_ready_slots(None), None);
    }
}
