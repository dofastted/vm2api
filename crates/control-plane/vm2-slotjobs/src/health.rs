//! Kernel health predicates over the kernel's `/health` JSON:
//! transport/rust-kernel-client.mjs `rustKernelProcessUp` :1058, `rustKernelCliReady` :1066,
//! `rustKernelBusy` :1079, `rustKernelNeedsRestart` :1103; protocol/crag-print-prompt.mjs
//! `namedKernel` :45 / `cragV2KernelActive` :67 (health only); transport/kernel-watchdog.mjs
//! `rustKernelPrincipalDrifted` :160; transport/rust-kernel-supervisor.mjs `kernelJobsRunning` :715.

use serde_json::Value;
use vm2_slot::engine::{normalize_crag_kernel_version, normalize_kernel_dataplane};
use vm2_slot::jscompat_local::json::{JsObject, JsValue, js_string_to_number, js_trim};
use vm2_slot::json_bridge::from_serde;

/// `WRAP_SLOT_MAX` (`KERNEL_NATIVE_SLOT_COUNT`).
pub const WRAP_SLOT_MAX: f64 = 20.0;

fn get<'a>(h: Option<&'a Value>, k: &str) -> Option<&'a Value> {
    h.and_then(|v| v.get(k))
}

/// JS truthiness of a JSON value (`undefined` = `None`).
pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0 && !x.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// `Number(v)` (`undefined` → NaN).
pub fn num(v: Option<&Value>) -> f64 {
    match v {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => js_string_to_number(s),
        Some(Value::Array(a)) if a.is_empty() => 0.0,
        Some(Value::Array(a)) if a.len() == 1 => num(a.first()),
        Some(_) => f64::NAN,
    }
}

/// `Number.isInteger(v)`.
fn is_integer(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::Number(n)) if n.as_f64().is_some_and(|x| x.is_finite() && x.fract() == 0.0))
}

fn is_true(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::Bool(true)))
}
fn is_false(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::Bool(false)))
}

/// `String(v ?? '')` for a truthy-or-not JSON value.
pub fn js_string(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => from_serde(other).to_js_string(),
    }
}

/// `rustKernelProcessUp(health)`.
pub fn process_up(h: Option<&Value>) -> bool {
    let Some(h) = h.filter(|h| !h.is_null()) else {
        return false;
    };
    if truthy(h.get("ok")) {
        return true;
    }
    if num(h.get("status")) == 200.0 {
        return true;
    }
    h.get("engine").and_then(Value::as_str) == Some("rust") || truthy(h.get("worker_version"))
}

/// `rustKernelCliReady(health)`.
pub fn cli_ready(h: Option<&Value>) -> bool {
    if is_false(get(h, "ready")) || is_false(get(h, "license_valid")) {
        return false;
    }
    match get(h, "ready_slots") {
        None | Some(Value::Null) => true,
        v => {
            let n = num(v);
            n.is_finite() && n > 0.0
        }
    }
}

/// `namedKernel(health)`: `"crag-v2"`, `"cli-node"` or `""`.
fn named_kernel(h: Option<&Value>) -> &'static str {
    let Some(h @ Value::Object(_)) = h else {
        return "";
    };
    let variant = js_trim(&js_string(h.get("runtime_variant")).to_string()).to_lowercase();
    if variant == "crag-v2" {
        return "crag-v2";
    }
    if !variant.is_empty() {
        return "cli-node";
    }
    let plane_v = h.get("dataplane").map(from_serde);
    let plane = normalize_kernel_dataplane(plane_v.as_ref(), true);
    if plane.is_empty() {
        return "";
    }
    let kv = match h.get("kernel_version") {
        Some(Value::Null) | None => h.get("crag_kernel_version"),
        some => some,
    }
    .map(from_serde);
    let version = normalize_crag_kernel_version(kv.as_ref(), true);
    if plane == "crag" && version == Some("v2") {
        "crag-v2"
    } else {
        "cli-node"
    }
}

/// `cragV2KernelActive({ health })`.
pub fn crag_v2_active(h: Option<&Value>) -> bool {
    named_kernel(h) == "crag-v2"
}

/// `rustKernelBusy(health)`.
pub fn busy(h: Option<&Value>) -> bool {
    if !process_up(h) {
        return false;
    }
    if is_false(get(h, "healthy")) || is_false(get(h, "license_valid")) {
        return false;
    }
    if is_true(get(h, "recovering")) {
        return true;
    }
    if cli_ready(h) {
        return false;
    }
    if crag_v2_active(h) {
        let pids = get(h, "pids").and_then(Value::as_array).map_or(0, Vec::len);
        return num(get(h, "active")) > 0.0
            || num(get(h, "waiting")) > 0.0
            || num(get(h, "queued")) > 0.0
            || pids > 0;
    }
    let pid = finite_number(get(h, "cli_pid"));
    pid.is_some_and(|p| p > 0.0)
}

fn finite_number(v: Option<&Value>) -> Option<f64> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        v => Some(num(v)).filter(|n| n.is_finite()),
    }
}

/// `rustKernelNeedsRestart(health)`.
pub fn needs_restart(h: Option<&Value>) -> bool {
    if !process_up(h) || is_false(get(h, "healthy")) {
        return true;
    }
    matches!(get(h, "ready_slots"), Some(Value::Number(n)) if n.as_f64() == Some(0.0))
        && num(get(h, "closed_slots")) > 0.0
}

/// `rustKernelPrincipalDrifted(vm, health)`.
pub fn principal_drifted(vm: &JsObject, h: Option<&Value>) -> bool {
    if !process_up(h) {
        return false;
    }
    let expected = vm
        .get("claude")
        .and_then(|c| c.get("account_uuid"))
        .filter(|v| v.truthy())
        .or_else(|| vm.get("account_uuid").filter(|v| v.truthy()))
        .map(JsValue::to_js_string)
        .unwrap_or_default();
    let expected = js_trim(&expected).to_lowercase();
    let locked = get(h, "principal_account_uuid")
        .filter(|v| truthy(Some(v)))
        .or_else(|| get(get(h, "principal"), "principal_account_uuid").filter(|v| truthy(Some(v))));
    let locked = js_trim(&js_string(locked)).to_lowercase();
    !expected.is_empty() && !locked.is_empty() && expected != locked
}

/// The locked principal for the drift reason text (`'unknown'` when absent).
pub fn locked_principal(h: Option<&Value>) -> String {
    let v = get(h, "principal_account_uuid")
        .filter(|v| truthy(Some(v)))
        .or_else(|| get(get(h, "principal"), "principal_account_uuid").filter(|v| truthy(Some(v))));
    if v.is_some() {
        js_string(v)
    } else {
        "unknown".into()
    }
}

/// The slot count the running kernel reports: `capacity` (crag) or its native host's `slots` (wrap).
pub fn running_slots(h: Option<&Value>) -> Option<f64> {
    let slots = num(match get(h, "capacity") {
        None | Some(Value::Null) => h?.pointer("/memory/native_host/slots"),
        some => some,
    });
    (process_up(h) && slots > 0.0 && slots.fract() == 0.0).then_some(slots)
}

/// `kernelJobsRunning(exec, health)`; `configured` = kernel.json `slots_per_worker`, for a kernel
/// that does not report its own count (the file may already hold the count of the next start).
pub fn jobs_running(h: Option<&Value>, configured: Option<f64>) -> f64 {
    if !process_up(h) {
        return 0.0;
    }
    if is_true(get(h, "recovering")) {
        return 1.0;
    }
    if get(h, "runtime_variant").and_then(Value::as_str) == Some("crag-v2") {
        let keys = ["active", "waiting", "active_requests", "queued", "cleaning"];
        if matches!(get(h, "prewarm_enabled"), Some(Value::Bool(_)))
            && keys.iter().all(|k| is_integer(get(h, k)))
        {
            let n = |k| num(get(h, k));
            return (n("active") + n("waiting")).max(n("active_requests"))
                + n("queued")
                + n("cleaning");
        }
        let or0 = |k| {
            let v = get(h, k);
            if truthy(v) { num(v) } else { 0.0 }
        };
        let pids = get(h, "pids")
            .and_then(Value::as_array)
            .map_or(0.0, |a| a.len() as f64);
        return (or0("active") + or0("waiting")).max(pids) + or0("queued");
    }
    let ready = num(get(h, "ready_slots"));
    if !ready.is_finite() {
        return 0.0;
    }
    let total = running_slots(h)
        .or(configured.filter(|t| *t != 0.0 && !t.is_nan()))
        .unwrap_or(WRAP_SLOT_MAX);
    let closed = num(get(h, "closed_slots"));
    let closed = if closed.is_nan() { 0.0 } else { closed };
    (total - ready - closed).max(0.0)
}

/// `Number(current?.active || 0) + Number(current?.waiting || 0) + Number(current?.active_requests || 0)`.
pub fn active_jobs(h: Option<&Value>) -> f64 {
    ["active", "waiting", "active_requests"]
        .iter()
        .map(|k| {
            let v = get(h, k);
            if truthy(v) { num(v) } else { 0.0 }
        })
        .sum()
}

/// The kernel answered, so a missing explanation is not evidence that it exited.
pub fn unhealthy_reason(h: Option<&Value>) -> String {
    for k in ["unhealthy_reason", "error"] {
        let v = get(h, k);
        if truthy(v) {
            return js_string(v);
        }
    }
    if is_false(get(h, "healthy")) {
        return "kernel reported unhealthy (healthy=false)".into();
    }
    if process_up(h) {
        return "kernel has closed slots and no ready slots".into();
    }
    "invalid kernel health response".into()
}
