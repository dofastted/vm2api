//! Container sizing — ports of `vm/machine-spec.mjs` (`slotMemory` :428,
//! `slotDiskGb` :435, `memoryMiB` :441, `slotDockerCpus` :330, `isMaxTierVm`
//! :341, `tierMinDiskGb` :354, the memory/disk/vcpus parts of
//! `normalizeVmConfig` :202, `VM_CONFIG_DEFAULTS` :48) and
//! `vm/slot-capacity.mjs` (`slotCreationLimits` :371, `effectiveSlotCount`
//! :339, `slotCapacityTarget` :357, `resolveNativeMultisessionCapacity` :196,
//! `normalizeSlotCapacityConfig` :214, `slotCapacityConfig` :254,
//! `slotPlanOf` :266, `planSlots` :288, `resourcesForSlots` :297,
//! `slotsForLimits` :318, `recordedPidsLimit` :312).
//!
//! Module state in Node: `slot-capacity.mjs` keeps the last
//! `configureSlotCapacity(routing.slot_capacity)` and uses it when a caller
//! passes no `slot_capacity`. Here the routing handed in *is* the loaded
//! routing, so that state equals `routing.slot_capacity` and is not modelled
//! separately. `KIN_SLOT_CAPACITY_DEFAULT_ENABLED` (read at module load; `0`
//! in the production image) comes from [`SlotEnv`].

use crate::engine::{
    CragOpts, KERNEL_NATIVE_SLOT_COUNT, NATIVE_MULTISESSION_PROFILE, is_headless_bridge_slot,
    is_legacy_tui_caps, is_native_multisession_slot, js_number, js_round, resolve_session_slots,
};
use crate::env::SlotEnv;
use crate::jscompat_local::json::{JsValue, js_trim};
use crate::kind::{is_codex_vm, is_kvm_runtime, str_or_empty};

pub const VM_MEMORY_SIZING_STEPS: [&str; 8] =
    ["256m", "512m", "1g", "1536m", "2g", "4g", "8g", "16g"];
pub const VM_MEMORY_OPTIONS: [&str; 9] =
    ["256m", "512m", "1g", "1536m", "2g", "3g", "4g", "8g", "16g"];
pub const VM_DISK_GB_MIN: f64 = 1.0;
pub const VM_DISK_GB_MAX: f64 = 200.0;
pub const VM_DISK_GB_DEFAULT: f64 = 1.0;
pub const VM_DISK_GB_MAX_TIER: f64 = 2.0;
/// `VM_CONFIG_DEFAULTS` fields the runner uses.
pub const DEFAULT_MEMORY: &str = "512m";
pub const DEFAULT_VCPUS: f64 = 2.0;
pub const DEFAULT_CPU_MODEL: &str = "host";
pub const DEFAULT_SMBIOS: [(&str, &str); 4] = [
    ("manufacturer", "Dell Inc."),
    ("product", "OptiPlex 7090"),
    ("version", "1.0"),
    ("family", "OptiPlex"),
];
pub const LEGACY_PIDS_LIMIT: f64 = 256.0;
pub const MAX_PIDS_LIMIT: f64 = 8192.0;
pub const NATIVE_MULTISESSION_SOFT_MEMORY_RATIO: f64 = 0.83;

fn get<'a>(v: Option<&'a JsValue>, key: &str) -> Option<&'a JsValue> {
    v.and_then(|v| v.get(key))
}

fn lower_trim(v: Option<&JsValue>) -> String {
    js_trim(&str_or_empty(v)).to_lowercase()
}

/// `typeof v === 'number' && Number.isInteger(v) && min <= v <= max`.
pub fn is_int_in_range(v: Option<&JsValue>, min: f64, max: f64) -> Option<f64> {
    match v {
        Some(JsValue::Number(n)) if n.is_finite() && n.fract() == 0.0 && *n >= min && *n <= max => {
            Some(*n)
        }
        _ => None,
    }
}

/// `memoryOk(value)`.
pub fn memory_ok(v: Option<&JsValue>) -> Option<String> {
    let m = lower_trim(v);
    VM_MEMORY_OPTIONS.contains(&m.as_str()).then_some(m)
}

fn routing_vm(routing: &JsValue) -> Option<&JsValue> {
    match routing.get("vm") {
        Some(v @ JsValue::Object(_)) => Some(v),
        _ => None,
    }
}

/// `normalizeVmConfig(routing?.vm).memory`.
pub fn config_memory(routing: &JsValue) -> String {
    memory_ok(get(routing_vm(routing), "memory")).unwrap_or_else(|| DEFAULT_MEMORY.to_string())
}

/// `normalizeVmConfig(routing?.vm).disk_gb`.
pub fn config_disk_gb(routing: &JsValue) -> f64 {
    is_int_in_range(
        get(routing_vm(routing), "disk_gb"),
        VM_DISK_GB_MIN,
        VM_DISK_GB_MAX,
    )
    .unwrap_or(VM_DISK_GB_DEFAULT)
}

/// `slotMemory(vm, routing)`.
pub fn slot_memory(vm: &JsValue, routing: &JsValue) -> String {
    memory_ok(get(vm.get("machine"), "memory")).unwrap_or_else(|| config_memory(routing))
}

/// `isMaxTierVm(vm)`.
pub fn is_max_tier_vm(vm: &JsValue) -> bool {
    if !matches!(vm, JsValue::Object(_)) {
        return false;
    }
    let c = match vm.get("claude") {
        Some(c @ JsValue::Object(_)) => Some(c),
        _ => None,
    };
    let tier = {
        let a = get(c, "account_tier");
        lower_trim(if a.is_some_and(JsValue::truthy) {
            a
        } else {
            vm.get("account_tier")
        })
    };
    if tier == "max" {
        return true;
    }
    let rlt = {
        let a = get(c, "rate_limit_tier");
        lower_trim(if a.is_some_and(JsValue::truthy) {
            a
        } else {
            vm.get("rate_limit_tier")
        })
    };
    ["max_20x", "max_5x", "20x", "5x"]
        .iter()
        .any(|m| rlt.contains(m))
}

/// `slotDiskGb(vm, routing)`.
pub fn slot_disk_gb(vm: &JsValue, routing: &JsValue) -> f64 {
    let base = is_int_in_range(
        get(vm.get("machine"), "disk_gb"),
        VM_DISK_GB_MIN,
        VM_DISK_GB_MAX,
    )
    .unwrap_or_else(|| config_disk_gb(routing));
    let min = if is_max_tier_vm(vm) {
        VM_DISK_GB_MAX_TIER
    } else {
        VM_DISK_GB_DEFAULT
    };
    base.max(min)
}

/// `memoryMiB(str)`: `^(\d+(?:\.\d+)?)\s*([kmg]?)b?$` (case-insensitive), rounded.
pub fn memory_mib(raw: &str) -> f64 {
    let s = js_trim(raw);
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 {
        return 0.0;
    }
    if i < b.len() && b[i] == b'.' {
        let start = i + 1;
        let mut j = start;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j == start {
            return 0.0;
        }
        i = j;
    }
    let num = &s[..i];
    let mut k = i;
    // `\s*` uses the JS whitespace class.
    while let Some(c) = s[k..].chars().next() {
        if crate::jscompat_local::json::is_js_whitespace(c) {
            k += c.len_utf8();
        } else {
            break;
        }
    }
    let rest = s[k..].to_ascii_lowercase();
    let (unit, tail) = match rest.chars().next() {
        Some(c @ ('k' | 'm' | 'g')) => (Some(c), &rest[1..]),
        _ => (None, rest.as_str()),
    };
    if !(tail.is_empty() || tail == "b") {
        return 0.0;
    }
    let n: f64 = num.parse().unwrap_or(f64::NAN);
    if !n.is_finite() || n < 0.0 {
        return 0.0;
    }
    let mult = match unit {
        None | Some('k') => 1.0 / 1024.0,
        Some('m') => 1.0,
        _ => 1024.0,
    };
    js_round(n * mult)
}

/// `invalid_machine` (400) from `slotDockerCpus`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("docker_cpus must be 0 (unlimited) or a number from 0.01 to 16")]
pub struct InvalidMachine;

/// `slotDockerCpus(vm)`: explicit Docker CPU quota, 0 = unlimited.
pub fn slot_docker_cpus(vm: &JsValue) -> Result<f64, InvalidMachine> {
    let Some(machine) = vm.get("machine").filter(|m| m.truthy()) else {
        return Ok(0.0);
    };
    let Some(obj) = machine.as_object() else {
        return Ok(0.0);
    };
    if !obj.contains_key("docker_cpus") {
        return Ok(0.0);
    }
    match obj.get("docker_cpus") {
        Some(JsValue::Number(n)) if n.is_finite() && (*n == 0.0 || (0.01..=16.0).contains(n)) => {
            Ok(*n)
        }
        _ => Err(InvalidMachine),
    }
}

/// `recordedPidsLimit(vm)`.
pub fn recorded_pids_limit(vm: &JsValue) -> f64 {
    let n = js_number(get(vm.get("machine"), "pids_limit"));
    if n.is_finite() && n.fract() == 0.0 && n > 0.0 {
        n
    } else {
        LEGACY_PIDS_LIMIT
    }
}

/// `softMemoryHighMiB(memOrMiB)` for a memory string.
pub fn soft_memory_high_mib(memory: &str) -> f64 {
    let mib = memory_mib(memory);
    if !mib.is_finite() || mib <= 0.0 {
        return 0.0;
    }
    js_round(mib * NATIVE_MULTISESSION_SOFT_MEMORY_RATIO)
}

/// One `NATIVE_MULTISESSION_TIER_SPECS` row.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TierSpec {
    pub memory: &'static str,
    pub pids: f64,
}

impl TierSpec {
    /// `NATIVE_MULTISESSION_TIER_SPECS[tier].memoryHighMiB` (slot-capacity.mjs:55-80).
    pub fn memory_high_mib(&self) -> f64 {
        match self.memory {
            "2g" => 1700.0,
            "3g" => 2550.0,
            _ => 850.0,
        }
    }
}

fn tier_spec(tier: &str) -> TierSpec {
    match tier {
        "2g" => TierSpec {
            memory: "2g",
            pids: 1024.0,
        },
        "3g" => TierSpec {
            memory: "3g",
            pids: 1536.0,
        },
        _ => TierSpec {
            memory: "1g",
            pids: 512.0,
        },
    }
}

/// `normalizeNativeMultisessionMemory(value)`.
pub fn normalize_native_multisession_memory(v: Option<&JsValue>) -> Option<&'static str> {
    match v {
        None | Some(JsValue::Null) => None,
        Some(JsValue::String(s)) if s.is_empty() => None,
        Some(JsValue::Number(n)) if n.is_finite() => match js_round(*n) as i64 {
            1024 => Some("1g"),
            2048 => Some("2g"),
            3072 => Some("3g"),
            _ => None,
        },
        Some(v) => match js_trim(&v.to_js_string()).to_lowercase().as_str() {
            "1g" | "1024m" | "1024mb" | "1gb" => Some("1g"),
            "2g" | "2048m" | "2048mb" | "2gb" => Some("2g"),
            "3g" | "3072m" | "3072mb" | "3gb" => Some("3g"),
            _ => None,
        },
    }
}

fn explicit_native_multisession_memory(vm: &JsValue, routing: &JsValue) -> Option<&'static str> {
    let policy = vm.get("policy");
    [
        vm.get("native_multisession_memory"),
        get(policy, "native_multisession_memory"),
        get(policy, "nativeMultisessionMemory"),
        get(vm.get("runtime"), "native_multisession_memory"),
        get(
            get(routing.get("slot_capacity"), "native_multisession"),
            "memory",
        ),
    ]
    .into_iter()
    .find_map(normalize_native_multisession_memory)
}

/// `slotPlanOf(vm)`: `pro` / `max_5x` / `max_20x` / `default`.
pub fn slot_plan_of(vm: &JsValue) -> &'static str {
    let c = vm.get("claude");
    let rlt = {
        let a = get(c, "rate_limit_tier");
        lower_trim(if a.is_some_and(JsValue::truthy) {
            a
        } else {
            vm.get("rate_limit_tier")
        })
    };
    if rlt.contains("max_20x") || rlt.contains("20x") {
        return "max_20x";
    }
    if rlt.contains("max_5x") || rlt.contains("5x") {
        return "max_5x";
    }
    if rlt == "default_claude_ai" {
        return "pro";
    }
    let tier = {
        let a = get(c, "account_tier");
        lower_trim(if a.is_some_and(JsValue::truthy) {
            a
        } else {
            vm.get("account_tier")
        })
    };
    match tier.as_str() {
        "max" => "max_5x",
        "pro" => "pro",
        _ => "default",
    }
}

/// `resolveNativeMultisessionCapacity(vm, routing, options)` → tier spec.
pub fn resolve_native_multisession_capacity(vm: &JsValue, routing: &JsValue) -> TierSpec {
    let plan = slot_plan_of(vm);
    let explicit = explicit_native_multisession_memory(vm, routing);
    let tier_map = get(
        get(routing.get("slot_capacity"), "native_multisession"),
        "tiers",
    );
    let plan_tier = explicit
        .or_else(|| normalize_native_multisession_memory(get(tier_map, plan)))
        .unwrap_or(match plan {
            "max_5x" => "2g",
            "max_20x" => "3g",
            _ => "1g",
        });
    tier_spec(plan_tier)
}

/// `normalizeSlotCapacityConfig(raw, { headlessBridge })`.
#[derive(Clone, Debug, PartialEq)]
pub struct SlotCapacityConfig {
    pub enabled: bool,
    pub per_session_mib: f64,
    pub base_mib: f64,
    pub per_session_pids: f64,
    pub base_pids: f64,
    pub host_memory_ratio: f64,
    /// pro, max_5x, max_20x, default
    pub plans: [f64; 4],
}

impl SlotCapacityConfig {
    pub fn plan(&self, key: &str) -> f64 {
        match key {
            "pro" => self.plans[0],
            "max_5x" => self.plans[1],
            "max_20x" => self.plans[2],
            _ => self.plans[3],
        }
    }
}

fn int_in(v: Option<&JsValue>, min: f64, max: f64, fallback: f64) -> f64 {
    let n = js_number(v);
    if !n.is_finite() {
        return fallback;
    }
    max.min(min.max(js_round(n)))
}

fn ratio_in(v: Option<&JsValue>, fallback: f64) -> f64 {
    let n = js_number(v);
    if !n.is_finite() {
        return fallback;
    }
    3.0f64.min(0.3f64.max(n))
}

/// `FORK_SLOT_CAPACITY_DEFAULT_ENABLED` (module load).
pub fn capacity_default_enabled(env: &SlotEnv) -> bool {
    let v = js_trim(env.get_or_empty("KIN_SLOT_CAPACITY_DEFAULT_ENABLED")).to_lowercase();
    !matches!(v.as_str(), "0" | "false" | "off")
}

pub fn normalize_slot_capacity_config(
    raw: Option<&JsValue>,
    headless: bool,
    env: &SlotEnv,
) -> SlotCapacityConfig {
    let src = match raw {
        Some(v @ JsValue::Object(_)) => Some(v),
        _ => None,
    };
    // `src.plans && typeof src.plans === 'object'` (arrays count too).
    let plans_src = match get(src, "plans") {
        Some(p @ (JsValue::Object(_) | JsValue::Array(_))) => Some(p),
        _ => None,
    };
    let plan = |k: &str, d: f64| int_in(get(plans_src, k), 1.0, KERNEL_NATIVE_SLOT_COUNT, d);
    let standard = |key: &str| {
        vm2_core::routing::capacity::STANDARD[key]["session_slots"]
            .as_f64()
            .expect("standard sessions")
    };
    let plans = [
        plan("pro", standard("anthropic_pro")),
        plan("max_5x", standard("anthropic_max")),
        plan("max_20x", standard("anthropic_ultra")),
        plan("default", standard("anthropic_pro")),
    ];
    let enabled = match get(src, "enabled") {
        Some(JsValue::Bool(b)) => *b,
        _ => capacity_default_enabled(env),
    };
    let host_memory_ratio = ratio_in(get(src, "host_memory_ratio"), 0.9);
    if headless {
        let h = match get(src, "headless") {
            Some(v @ JsValue::Object(_)) => Some(v),
            _ => None,
        };
        return SlotCapacityConfig {
            enabled,
            per_session_mib: int_in(get(h, "per_session_mib"), 4.0, 4096.0, 12.0),
            base_mib: int_in(get(h, "base_mib"), 32.0, 4096.0, 96.0),
            per_session_pids: int_in(get(h, "per_session_pids"), 1.0, 512.0, 2.0),
            base_pids: int_in(get(h, "base_pids"), 16.0, 2048.0, 48.0),
            host_memory_ratio,
            plans,
        };
    }
    SlotCapacityConfig {
        enabled,
        per_session_mib: int_in(get(src, "per_session_mib"), 64.0, 4096.0, 320.0),
        base_mib: int_in(get(src, "base_mib"), 64.0, 4096.0, 256.0),
        per_session_pids: int_in(get(src, "per_session_pids"), 8.0, 512.0, 64.0),
        base_pids: int_in(get(src, "base_pids"), 32.0, 2048.0, 128.0),
        host_memory_ratio,
        plans,
    }
}

/// `slotCapacityConfig(routing, options)` (options carry `vm`).
pub fn slot_capacity_config(
    routing: &JsValue,
    vm: Option<&JsValue>,
    opts: &CragOpts,
    env: &SlotEnv,
) -> SlotCapacityConfig {
    let headless = is_headless_bridge_slot(vm, opts);
    normalize_slot_capacity_config(routing.get("slot_capacity"), headless, env)
}

/// `planSlots(vm, routing)`.
pub fn plan_slots(vm: &JsValue, routing: &JsValue, env: &SlotEnv) -> f64 {
    // Older installations may have an explicit per-plan physical allocation.
    let plan = slot_plan_of(vm);
    if routing.get("capacity_defaults").is_none()
        && get(get(routing.get("slot_capacity"), "plans"), plan).is_some()
        && get(vm.get("policy"), "sessionSlotsOverride") != Some(&JsValue::Bool(true))
        && vm.get("session_slots_override") != Some(&JsValue::Bool(true))
    {
        return slot_capacity_config(routing, None, &CragOpts::none(), env).plan(plan);
    }
    resolve_session_slots(vm, routing)
}

/// `resourcesForSlots(slots, routing, options)` → (memory step, pids).
pub fn resources_for_slots(slots: f64, cfg: &SlotCapacityConfig) -> (String, f64) {
    let n = int_in(
        Some(&JsValue::Number(slots)),
        1.0,
        KERNEL_NATIVE_SLOT_COUNT,
        1.0,
    );
    let need = cfg.base_mib + n * cfg.per_session_mib;
    let memory = VM_MEMORY_SIZING_STEPS
        .iter()
        .find(|opt| memory_mib(opt) >= need)
        .unwrap_or(&VM_MEMORY_SIZING_STEPS[VM_MEMORY_SIZING_STEPS.len() - 1]);
    (
        memory.to_string(),
        MAX_PIDS_LIMIT.min(cfg.base_pids + n * cfg.per_session_pids),
    )
}

/// Limits of a new container (`slotCreationLimits`).
#[derive(Clone, Debug, PartialEq)]
pub struct CreationLimits {
    pub memory: String,
    pub pids: f64,
    /// Set on CRAG native-multisession slots (`memoryHighMiB` / `memoryHigh`).
    pub memory_high_mib: Option<f64>,
}

impl CreationLimits {
    /// `memoryHigh` (`${highMiB}m`).
    pub fn memory_high(&self) -> Option<String> {
        self.memory_high_mib
            .map(|m| format!("{}m", crate::jscompat_local::json::js_number_to_string(m)))
    }
}

/// `slotCreationLimits(vm, routing, options)`.
pub fn slot_creation_limits(
    vm: &JsValue,
    routing: &JsValue,
    opts: &CragOpts,
    env: &SlotEnv,
) -> CreationLimits {
    let recorded = slot_memory(vm, routing);
    let pids = recorded_pids_limit(vm);
    if is_codex_vm(vm) {
        return CreationLimits {
            memory: recorded,
            pids,
            memory_high_mib: None,
        };
    }
    // `resolvedOptions` is always an object here.
    let resolved = CragOpts {
        present: true,
        ..*opts
    };
    if is_native_multisession_slot(vm, routing, &resolved) {
        let target = resolve_native_multisession_capacity(vm, routing);
        let explicit = explicit_native_multisession_memory(vm, routing);
        let raw_vm_mem = lower_trim(get(vm.get("machine"), "memory"));
        let effective_recorded = if memory_mib(&raw_vm_mem) > 0.0 {
            raw_vm_mem
        } else {
            recorded
        };
        let memory =
            if explicit.is_some() || memory_mib(target.memory) > memory_mib(&effective_recorded) {
                target.memory.to_string()
            } else {
                effective_recorded
            };
        let high = soft_memory_high_mib(&memory);
        return CreationLimits {
            memory,
            pids: pids.max(target.pids),
            memory_high_mib: Some(high),
        };
    }
    let cfg = slot_capacity_config(routing, Some(vm), &resolved, env);
    if !cfg.enabled {
        return CreationLimits {
            memory: recorded,
            pids,
            memory_high_mib: None,
        };
    }
    let (target_memory, target_pids) = resources_for_slots(plan_slots(vm, routing, env), &cfg);
    CreationLimits {
        memory: if memory_mib(&target_memory) > memory_mib(&recorded) {
            target_memory
        } else {
            recorded
        },
        pids: pids.max(target_pids),
        memory_high_mib: None,
    }
}

/// `effectiveSlotCount(vm, routing, options)`: kernel slots / seats of a slot.
pub fn effective_slot_count(
    vm: &JsValue,
    routing: &JsValue,
    opts: &CragOpts,
    env: &SlotEnv,
) -> f64 {
    slot_count_and_fit(vm, routing, opts, env).0
}

/// The kernel's `slots_per_worker`: the slot's own count, and the same with the
/// extra requests of returning sessions. The extra ones must fit the memory and
/// pids the slot already has; they never enlarge it.
pub fn kernel_slot_counts(
    vm: &JsValue,
    routing: &JsValue,
    opts: &CragOpts,
    env: &SlotEnv,
    crag: bool,
) -> (f64, f64) {
    let (own, fits) = slot_count_and_fit(vm, routing, opts, env);
    // Only CRAG accepts more than `KERNEL_NATIVE_SLOT_COUNT`.
    let max = if crag {
        fits
    } else {
        fits.min(KERNEL_NATIVE_SLOT_COUNT)
    };
    let extra = crate::engine::sticky_overflow(vm, routing);
    (own, (own + extra).min(max).max(own))
}

fn slot_count_and_fit(
    vm: &JsValue,
    routing: &JsValue,
    opts: &CragOpts,
    env: &SlotEnv,
) -> (f64, f64) {
    let resolved = CragOpts {
        present: true,
        ..*opts
    };
    let effective = if is_native_multisession_slot(vm, routing, &resolved)
        && !is_legacy_tui_caps(resolved.capabilities)
    {
        CragOpts {
            headless_bridge: true,
            ..resolved
        }
    } else {
        resolved
    };
    let cfg = slot_capacity_config(routing, Some(vm), &effective, env);
    if !cfg.enabled {
        return (KERNEL_NATIVE_SLOT_COUNT, f64::INFINITY);
    }
    let target = plan_slots(vm, routing, env);
    let pids = if is_kvm_runtime(vm) {
        f64::INFINITY
    } else {
        recorded_pids_limit(vm)
    };
    let mib = memory_mib(&slot_memory(vm, routing));
    let by_memory = ((mib - cfg.base_mib) / cfg.per_session_mib).floor();
    let by_pids = ((pids - cfg.base_pids) / cfg.per_session_pids).floor();
    let fits = 0.0f64.max(by_memory.min(by_pids));
    (
        KERNEL_NATIVE_SLOT_COUNT.min(1.0f64.max(target.min(fits))),
        fits,
    )
}

/// `NATIVE_MULTISESSION_PROFILE` re-export for the env of runner specs.
pub const SHM_PROFILE_ENV_VALUE: &str = NATIVE_MULTISESSION_PROFILE;
