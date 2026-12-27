//! Data-plane resolvers that shape a slot container — the parts of
//! `vm/slot-engine.mjs` (2.0.148.2) the container spec and the capacity rules
//! depend on: `normalizeKernelDataplane`/`resolveKernelDataplane` (:481-505),
//! `normalizeCragKernelVersion`/`resolveCragKernelVersion` (:507-526),
//! `normalizeCragShmProfile`/`resolveSlotShmProfile`/`isNativeMultisessionSlot`
//! (:528-627), `normalizeSessionSlots`/`resolveSessionSlots` (:399-413) and the
//! capability tests (:59-65); plus `isHeadlessBridgeSlot`
//! (`vm/slot-capacity.mjs:128`) and `usesKernelCpuLimit` (`vm/kernel-cpu.mjs`).
//!
//! A Codex record resolves to `None` everywhere (Node returns `null`); the
//! spec builder refuses such records.

use crate::jscompat_local::json::{JsValue, js_trim};
use crate::kind::is_codex_vm;

/// `KERNEL_NATIVE_SLOT_COUNT` / `SESSION_SLOT_MAX`.
pub const KERNEL_NATIVE_SLOT_COUNT: f64 = 20.0;
pub const SESSION_SLOT_MIN: f64 = 1.0;
pub const CO_LOCATED_SHM_PROFILE: &str = "co_located_256m";
pub const NATIVE_MULTISESSION_PROFILE: &str = "native_multisession";
pub const DEFAULT_CRAG_SHM_PROFILE: &str = NATIVE_MULTISESSION_PROFILE;

/// `String(v ?? '')` (`undefined`/`null` → `""`).
pub fn str_nullish(v: Option<&JsValue>) -> String {
    match v {
        None | Some(JsValue::Null) => String::new(),
        Some(v) => v.to_js_string(),
    }
}

fn get<'a>(v: Option<&'a JsValue>, key: &str) -> Option<&'a JsValue> {
    v.and_then(|v| v.get(key))
}

fn is_inherit_word(raw: &str) -> bool {
    matches!(raw, "" | "inherit" | "global" | "default" | "auto")
}

/// `normalizeKernelDataplane(value, { inherit })`.
pub fn normalize_kernel_dataplane(value: Option<&JsValue>, inherit: bool) -> &'static str {
    let raw = js_trim(&str_nullish(value))
        .to_lowercase()
        .replace('_', "-");
    let fallback = if inherit { "" } else { "wrap" };
    if is_inherit_word(&raw) {
        return fallback;
    }
    match raw.as_str() {
        "wrap" | "cli-node" | "native-messages" | "nativemessages" => "wrap",
        "cc" | "cc-node" => "cc",
        "crag" | "official-cli" | "official-cc" | "claude-code" => "crag",
        _ => fallback,
    }
}

/// `resolveKernelDataplane(vm, routing)`; `None` for a Codex record.
pub fn resolve_kernel_dataplane(vm: &JsValue, routing: &JsValue) -> Option<&'static str> {
    if is_codex_vm(vm) {
        return None;
    }
    let from_vm = normalize_kernel_dataplane(vm.get("dataplane"), true);
    if !from_vm.is_empty() {
        return Some(from_vm);
    }
    Some(normalize_kernel_dataplane(
        get(routing.get("inference"), "dataplane"),
        false,
    ))
}

/// `normalizeCragKernelVersion(value, { inherit })`: `Some("")` = inherit, `None` = invalid (`null`).
pub fn normalize_crag_kernel_version(
    value: Option<&JsValue>,
    inherit: bool,
) -> Option<&'static str> {
    let raw = js_trim(&str_nullish(value))
        .to_lowercase()
        .replace('_', "-");
    if is_inherit_word(&raw) {
        return Some(if inherit { "" } else { "v2" });
    }
    matches!(
        raw.as_str(),
        "legacy" | "crag-legacy" | "elf" | "v2" | "crag-v2"
    )
    .then_some("v2")
}

/// `resolveCragKernelVersion(vm, routing)`.
pub fn resolve_crag_kernel_version(vm: &JsValue, routing: &JsValue) -> Option<&'static str> {
    if is_codex_vm(vm) {
        return None;
    }
    // `fromVm` / `fromRouting` are used only when truthy (an invalid value is `null`).
    if let Some(v) = normalize_crag_kernel_version(vm.get("crag_kernel_version"), true) {
        if !v.is_empty() {
            return Some(v);
        }
    }
    if let Some(v) =
        normalize_crag_kernel_version(get(routing.get("inference"), "crag_kernel_version"), true)
    {
        if !v.is_empty() {
            return Some(v);
        }
    }
    Some("v2")
}

/// The dataplane is CRAG v2 (`dataplane === 'crag' && version === 'v2'`).
pub fn is_crag_v2(vm: &JsValue, routing: &JsValue) -> bool {
    resolve_kernel_dataplane(vm, routing) == Some("crag")
        && resolve_crag_kernel_version(vm, routing) == Some("v2")
}

/// Whether CRAG v2 is the slot's inference kernel. Such a slot executes the CRAG tree a login only
/// needs `claude` from.
///
/// The dataplane decides: the slot's own (or an alias), else the global one it inherits. The last
/// kernel install and the runtime variant count only when neither names one: a kernel switch
/// leaves both behind, so a slot moved back to `wrap` still carries its CRAG install.
pub fn is_active_crag_slot(vm: &JsValue, routing: &JsValue) -> bool {
    if is_codex_vm(vm) {
        return false;
    }
    let mut plane = normalize_kernel_dataplane(vm.get("dataplane"), true);
    if plane.is_empty() {
        plane = normalize_kernel_dataplane(get(routing.get("inference"), "dataplane"), true);
    }
    if !plane.is_empty() {
        return plane == "crag";
    }
    let word = |v: Option<&JsValue>| js_trim(&str_nullish(v)).to_lowercase();
    word(get(vm.get("kernel_installation"), "kernel")) == "crag"
        || word(get(vm.get("runtime"), "runtime_variant")) == "crag-v2"
}

/// `normalizeCragShmProfile(value, { inherit })`: `Some("")` = inherit, `None` = invalid.
pub fn normalize_crag_shm_profile(value: Option<&JsValue>, inherit: bool) -> Option<&'static str> {
    let raw = js_trim(&str_nullish(value))
        .to_lowercase()
        .replace('-', "_");
    if is_inherit_word(&raw) {
        return Some(if inherit {
            ""
        } else {
            DEFAULT_CRAG_SHM_PROFILE
        });
    }
    match raw.as_str() {
        "co_located_256m" | "co_located" => Some(CO_LOCATED_SHM_PROFILE),
        "native_multisession" | "multisession" => Some(NATIVE_MULTISESSION_PROFILE),
        _ => None,
    }
}

fn shm_truthy(v: Option<&JsValue>) -> Option<&'static str> {
    normalize_crag_shm_profile(v, true).filter(|p| !p.is_empty())
}

fn caps_include(caps: Option<&JsValue>, want: &str) -> bool {
    matches!(caps, Some(JsValue::Array(items)) if items.iter().any(|c| c.as_str() == Some(want)))
}

/// `isHeadlessBridgeCaps(caps)`.
pub fn is_headless_bridge_caps(caps: Option<&JsValue>) -> bool {
    caps_include(caps, "headless_claude_bridge_v1")
}

/// `isNativeMultisessionCaps(caps)`.
pub fn is_native_multisession_caps(caps: Option<&JsValue>) -> bool {
    caps_include(caps, "native_multisession_v51")
}

/// `isLegacyTuiCaps(caps)` (slot-capacity.mjs:330).
pub fn is_legacy_tui_caps(caps: Option<&JsValue>) -> bool {
    caps_include(caps, "linux_tui_native_queue")
        && !is_headless_bridge_caps(caps)
        && !is_native_multisession_caps(caps)
}

/// The subset of Node's loose `options` objects these call sites pass:
/// `{ capabilities }` (manifest of the installed CRAG) and, from
/// `effectiveSlotCount`, `headlessBridge: true`.
#[derive(Clone, Copy, Debug, Default)]
pub struct CragOpts<'a> {
    /// `options` was passed at all (`resolveSlotShmProfile`'s `if (options)`).
    pub present: bool,
    pub capabilities: Option<&'a JsValue>,
    pub headless_bridge: bool,
    /// `options.shmProfile` (writeKernelConfig's capacity options carry the
    /// slot's resolved profile into `wrapSlotCount`).
    pub shm_profile: Option<&'a str>,
}

impl<'a> CragOpts<'a> {
    pub fn none() -> Self {
        Self::default()
    }

    /// `{ capabilities: caps }` (caps may be `undefined`).
    pub fn caps(capabilities: Option<&'a JsValue>) -> Self {
        Self {
            present: true,
            capabilities,
            headless_bridge: false,
            shm_profile: None,
        }
    }
}

fn runtime_signal(vm: &JsValue, key: &str, want: &str) -> bool {
    ["runtime", "workerStatus", "kernel_installation"]
        .iter()
        .any(|holder| get(vm.get(holder), key).and_then(JsValue::as_str) == Some(want))
}

fn has_explicit_crag_runtime_signal(vm: &JsValue, opts: &CragOpts) -> bool {
    if is_native_multisession_caps(opts.capabilities)
        || is_native_multisession_caps(vm.get("capabilities"))
        || is_native_multisession_caps(get(vm.get("runtime"), "capabilities"))
        || is_native_multisession_caps(get(vm.get("workerStatus"), "capabilities"))
        || is_native_multisession_caps(get(vm.get("worker_status"), "capabilities"))
        || is_native_multisession_caps(get(vm.get("kernel_installation"), "capabilities"))
    {
        return true;
    }
    runtime_signal(vm, "transport", "native_shm")
        || get(vm.get("runtime"), "runtime_variant").and_then(JsValue::as_str) == Some("crag-v2")
        || get(vm.get("kernel_installation"), "kernel").and_then(JsValue::as_str) == Some("crag")
}

fn is_false(v: Option<&JsValue>) -> bool {
    v == Some(&JsValue::Bool(false))
}

fn is_true(v: Option<&JsValue>) -> bool {
    v == Some(&JsValue::Bool(true))
}

/// `resolveSlotShmProfile(vm, routing, options)`; `None` for a Codex record.
pub fn resolve_slot_shm_profile(
    vm: &JsValue,
    routing: &JsValue,
    opts: &CragOpts,
) -> Option<&'static str> {
    if is_codex_vm(vm) {
        return None;
    }
    let mut explicit_plane = normalize_kernel_dataplane(vm.get("dataplane"), true);
    if explicit_plane.is_empty() {
        explicit_plane =
            normalize_kernel_dataplane(get(routing.get("inference"), "dataplane"), true);
    }
    if !explicit_plane.is_empty() && explicit_plane != "crag" {
        return Some(CO_LOCATED_SHM_PROFILE);
    }
    // `if (options) { … }`: only `shmProfile` is ever passed by these call
    // sites (writeKernelConfig → wrapSlotCount); nativeMultisession never is.
    if opts.present {
        if let Some(p) = opts
            .shm_profile
            .and_then(|p| shm_truthy(Some(&JsValue::from(p))))
        {
            return Some(p);
        }
    }
    let policy = vm.get("policy");
    let runtime = vm.get("runtime");
    if is_false(vm.get("native_multisession"))
        || is_false(get(policy, "native_multisession"))
        || is_false(get(policy, "nativeMultisession"))
        || is_false(get(runtime, "native_multisession"))
    {
        return Some(CO_LOCATED_SHM_PROFILE);
    }
    for candidate in [
        vm.get("shm_profile"),
        get(policy, "shm_profile"),
        get(policy, "shmProfile"),
        get(runtime, "shm_profile"),
    ] {
        if let Some(p) = shm_truthy(candidate) {
            return Some(p);
        }
    }
    if is_true(vm.get("native_multisession"))
        || is_true(get(policy, "native_multisession"))
        || is_true(get(policy, "nativeMultisession"))
        || is_true(get(runtime, "native_multisession"))
    {
        return Some(NATIVE_MULTISESSION_PROFILE);
    }
    let from_routing = shm_truthy(get(routing.get("inference"), "shm_profile"));
    if from_routing == Some(CO_LOCATED_SHM_PROFILE) {
        return Some(CO_LOCATED_SHM_PROFILE);
    }
    let is_crag_slot = explicit_plane == "crag" || has_explicit_crag_runtime_signal(vm, opts);
    if let Some(p) = from_routing {
        if is_crag_slot {
            return Some(p);
        }
    }
    Some(if is_crag_slot {
        DEFAULT_CRAG_SHM_PROFILE
    } else {
        CO_LOCATED_SHM_PROFILE
    })
}

/// `isNativeMultisessionSlot(vm, routing, options)`.
pub fn is_native_multisession_slot(vm: &JsValue, routing: &JsValue, opts: &CragOpts) -> bool {
    resolve_slot_shm_profile(vm, routing, opts) == Some(NATIVE_MULTISESSION_PROFILE)
}

/// `Number(v)` for a JSON value (`undefined` → NaN, `null` → 0).
pub fn js_number(v: Option<&JsValue>) -> f64 {
    match v {
        None => f64::NAN,
        Some(JsValue::Null) => 0.0,
        Some(JsValue::Bool(b)) => f64::from(u8::from(*b)),
        Some(JsValue::Number(n)) => *n,
        Some(JsValue::String(s)) => crate::jscompat_local::json::js_string_to_number(s),
        Some(JsValue::Array(_)) => crate::jscompat_local::json::js_string_to_number(
            &v.map(JsValue::to_js_string).unwrap_or_default(),
        ),
        Some(JsValue::Object(_)) => f64::NAN,
    }
}

/// `Math.round(x)`: ties go towards +∞.
pub fn js_round(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let f = x.floor();
    if x - f >= 0.5 { f + 1.0 } else { f }
}

/// `normalizeSessionSlots(value, fallback)`.
pub fn normalize_session_slots(value: Option<&JsValue>, fallback: Option<&JsValue>) -> f64 {
    let fb = js_number(fallback);
    let safe_fallback =
        if fb.is_finite() && (SESSION_SLOT_MIN..=KERNEL_NATIVE_SLOT_COUNT).contains(&fb) {
            js_round(fb)
        } else {
            KERNEL_NATIVE_SLOT_COUNT
        };
    match value {
        None | Some(JsValue::Null) => return safe_fallback,
        Some(JsValue::String(s)) if s.is_empty() => return safe_fallback,
        _ => {}
    }
    let n = js_number(value);
    if !n.is_finite() {
        return safe_fallback;
    }
    KERNEL_NATIVE_SLOT_COUNT.min(SESSION_SLOT_MIN.max(js_round(n)))
}

/// `resolveSessionSlots(vm, routing)`.
pub fn resolve_session_slots(vm: &JsValue, routing: &JsValue) -> f64 {
    let raw = super::json_bridge::to_serde(vm);
    let key = vm2_core::routing::capacity::claude_key(&raw, None);
    let table = routing
        .get("capacity_defaults")
        .map(super::json_bridge::to_serde);
    let row = vm2_core::routing::capacity::plan_row(table.as_ref(), key);
    let defaults = super::json_bridge::from_serde(&row["session_slots"]);
    let slots =
        vm2_core::routing::capacity::claude_sessions(&raw).map(super::json_bridge::from_serde);
    normalize_session_slots(slots.as_ref(), Some(&defaults))
}

/// Requests that sessions returning to this slot may run above its own limit.
pub fn sticky_overflow(vm: &JsValue, routing: &JsValue) -> f64 {
    let key = vm2_core::routing::capacity::claude_key(&super::json_bridge::to_serde(vm), None);
    let table = routing
        .get("capacity_defaults")
        .map(super::json_bridge::to_serde);
    let row = vm2_core::routing::capacity::plan_row(table.as_ref(), key);
    f64::from(vm2_core::routing::capacity::overflow(&row))
}

/// `isHeadlessBridgeSlot(vm, options)` (slot-capacity.mjs:128).
pub fn is_headless_bridge_slot(vm: Option<&JsValue>, opts: &CragOpts) -> bool {
    if opts.headless_bridge || is_headless_bridge_caps(opts.capabilities) {
        return true;
    }
    let Some(vm @ JsValue::Object(_)) = vm else {
        return false;
    };
    if is_headless_bridge_caps(vm.get("capabilities"))
        || is_headless_bridge_caps(get(vm.get("runtime"), "capabilities"))
        || is_headless_bridge_caps(get(vm.get("workerStatus"), "capabilities"))
        || is_headless_bridge_caps(get(vm.get("worker_status"), "capabilities"))
        || is_headless_bridge_caps(get(vm.get("kernel_installation"), "capabilities"))
    {
        return true;
    }
    for holder in ["workerStatus", "runtime", "kernel_installation"] {
        let t = get(vm.get(holder), "transport").and_then(JsValue::as_str);
        if t == Some("headless_bridge") || t == Some("native_shm") {
            return true;
        }
    }
    js_number(get(vm.get("kernel_installation"), "kernel_generation")) >= 4.0
}

/// `usesKernelCpuLimit(vm, routing)`: the kin-kernel CPU wrapper for non-CRAG Claude slots.
pub fn uses_kernel_cpu_limit(vm: &JsValue, routing: &JsValue) -> bool {
    !is_codex_vm(vm) && resolve_kernel_dataplane(vm, routing) != Some("crag")
}
