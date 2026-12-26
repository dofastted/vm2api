//! The field values of `run/kernel.json` and `run/worker.json` (plan §6.2
//! item 2): every resolver `writeKernelConfig` / `writeWorkerFiles` consult,
//! and the two writers themselves.
//!
//! [`crate::runfiles`] already guarantees "same resolved values → same bytes";
//! this module computes those values the way Node 2.0.148.2 does, so a slot
//! managed by vm2d gets a kernel.json identical to the one Node would write.
//! Any field that differs makes CRAG restart into the new config at its next
//! idle reload — the reason every resolver here is golden-tested end to end
//! (`tests/golden_s6_kernel.rs`: Node writes the files for synthetic slots of
//! every production shape, Rust writes them from the same inputs, bytes equal).
//!
//! Ported (file:line in the 2.0.148.2 tree):
//! * `writeKernelConfig` — transport/rust-kernel-supervisor.mjs:1460-1823
//!   (`normalizeAutoCompactWindow` :105, `modelEffortTable` :112,
//!   `wrapSlotCount` :160, `requestedCragSessionSlots` :203);
//! * `writeWorkerFiles` — vm/vm-runtime.mjs:1109-1209;
//! * vm/slot-engine.mjs: `supportsModeBAdaptiveBuildersKernel` :75,
//!   `supportsSlotMachineProfileKernel` :97, `resolveManifestClaudePath` :159,
//!   `cragClaudePathForHost` :197, `activeCragManifestForSlot` :218,
//!   `resolveActiveCragClaude` :282, `normalizeModeBBuilderProfile` :342,
//!   `normalizeModeBMaxBuilders` :363, `normalizeSessionIdleTtlSeconds` :386,
//!   `resolveSlotClaude` :629, `resolveSlotPersonaPreset` :756,
//!   `resolveCliSystemLayout` :772;
//! * identity: `parsePersonaPreset` (persona-template.mjs:440),
//!   `personaPresetFromLegacyMode` (:514), `resolveGlobalUnifiedPreset`
//!   (system-prompt-spec.mjs:79), `profileForPreset` (official-profiles.mjs:100),
//!   `ccEntrypointFromRouting` (crs-persona.mjs:463), `resolveWorkstationProfile`
//!   (workstation-profile.mjs:98), `distroVersionFromPretty` (telemetry-env.mjs:130);
//! * protocol: `normalizeCacheTtl`/`cacheTtlFromRouting` (cache-ttl.mjs:12/30),
//!   `thinkingDisplayMode` (thinking.mjs:29), `isTelemetryEnabled` /
//!   `defaultSeedPolicy` (seed-policy.mjs:19/153);
//! * core/config.mjs: `streamIdleTimeoutMs` :30, `maxRequestBytes` :79,
//!   `routingConfigFile` :95;
//! * vm/native-telemetry.mjs: `telemetryAuditRetentionDays` :17,
//!   `telemetryUploadInterval` :24, `buildNativeTelemetry` :84;
//! * vm/custom-os-runtime.mjs: `sharedClaudeGuestPath` :322,
//!   `sharedProfilesGuestDir` :330, `resolveHostSharedStoreDir` :297;
//! * side effects of the CRAG v2 branch: `ensureHostPrivateDir`
//!   (vm/private-dir.mjs:11) and `syncSlotClaudeProfileJson`
//!   (oauth/oauth-credentials.mjs:890).
//!
//! Inputs that live elsewhere in vm2d come in through [`KernelCtx`]: the
//! routing file (only read when the caller has no routing), the model policy's
//! `models` map (`getModelPolicy()`), the host CPU architecture, the
//! `/dev/kvm` + `/dev/vhost-vsock` probes, and the CRAG fallback CLI version
//! (`CLAUDE_CODE_SPEC_VERSION`). `repairClaudeConfigFromBackup` runs before
//! the plan for local slots ([`crate::claude_config_repair`]). Not ported: the
//! cluster/native host variants (`slotHost(...).slotPaths`, `bakedKernel`),
//! which take [`HostShape`] from the cluster package.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;

use crate::capacity::{kernel_slot_counts, resolve_native_multisession_capacity};
use crate::engine::{
    CO_LOCATED_SHM_PROFILE, CragOpts, NATIVE_MULTISESSION_PROFILE, is_headless_bridge_caps,
    js_number, js_round, resolve_crag_kernel_version, resolve_kernel_dataplane,
    resolve_session_slots, resolve_slot_shm_profile, str_nullish,
};
use crate::env::SlotEnv;
use crate::jscompat_local::json::{self as jsjson, JsObject, JsValue, js_trim};
use crate::jscompat_local::path as jspath;
use crate::kind::{
    ModeOpts, RuntimeKind, is_codex_vm, is_crag_debian13_kernel, is_custom_kvm_mode,
    is_custom_os_slot, runtime_kind, slot_claude_dir, slot_home,
};
use crate::machine_profile::{
    build_telemetry_identity_from_profile, to_public_slot_machine_profile,
};
use crate::machine_spec::normalize_computer_os;
use crate::naming::worker_run_dir;
use crate::owner::FileOwner;
use crate::runfiles::{
    CUSTOM_OS_BRIDGE_TMPFS_DIR, CUSTOM_OS_PROFILES_DIR, CragV2Block, KernelConfigInput, NodePaths,
    Privilege, RunFilesError, ShmBlock, TelemetryIdentity, WorkerEgress, build_kernel_config,
    chown_slot_runtime_file, config_text, decide_worker_egress, normalize_auto_compact_window,
    replace_slot_owned_file, session_policy_changed, write_config_if_changed,
};
use crate::util::{Clock, random_hex};

// ---------------------------------------------------------------------------
// Constants

pub const DEFAULT_CACHE_TTL: &str = "1h";
pub const DEFAULT_PERSONA_PRESET: &str = "official_full";
pub const OFFICIAL_303_PRESET: &str = "official_303";
/// `OFFICIAL_PROFILES['2.1.303'].cliVersion` (= bound official Claude Code `2.1.354`).
pub const OFFICIAL_PROFILE_CLI_VERSION: &str = "2.1.354";
/// `OFFICIAL_PROFILES['2.1.296'].cliVersion`.
pub const LEGACY_PROFILE_CLI_VERSION: &str = "2.1.296";
pub const DEFAULT_STREAM_IDLE_MS: f64 = 180_000.0;
pub const STREAM_IDLE_TIMEOUT_MIN_MS: f64 = 30_000.0;
pub const STREAM_IDLE_TIMEOUT_MAX_MS: f64 = 3_600_000.0;
pub const DEFAULT_MAX_REQUEST_BYTES: f64 = 32.0 * 1024.0 * 1024.0;
pub const SESSION_IDLE_TTL_DEFAULT: f64 = 600.0;
pub const TELEMETRY_UPLOAD_INTERVAL_DEFAULT: f64 = 600.0;
pub const DEFAULT_KVM_VSOCK_PORT: f64 = 7070.0;
pub const CUSTOM_OS_STORE_GUEST_DIR: &str = "/opt/kin/store";
pub const REMOTE_LIVE_DIR: &str = "/opt/kin-live";
/// `CONTAINER_CLI_NODE_BIN` / `CONTAINER_CC_NODE_BIN` (LOCAL_HOST.bins).
pub const CONTAINER_CLI_NODE_BIN: &str = "/home/kincli/.kin/cli-node";
pub const CONTAINER_CC_NODE_BIN: &str = "/home/kincli/.kin/cc-node";
/// `routing.json` under the project when `KIN_ROUTING_FILE` is unset.
pub const ROUTING_FILE_REL: &str = "config/routing.json";
/// Legacy `routing.json` fallback path for older mounts / checkouts.
pub const LEGACY_ROUTING_FILE_REL: &str = "src/config/routing.json";
const PANEL_EFFORTS: [&str; 6] = ["off", "low", "medium", "high", "xhigh", "max"];
const MODE_B_BUILDER_PROFILES: [&str; 4] = ["auto", "eco", "balanced", "performance"];

// ---------------------------------------------------------------------------
// Small JS helpers

fn get<'a>(v: Option<&'a JsValue>, key: &str) -> Option<&'a JsValue> {
    v.and_then(|v| v.get(key))
}

fn is_true(v: Option<&JsValue>) -> bool {
    v == Some(&JsValue::Bool(true))
}

fn is_false(v: Option<&JsValue>) -> bool {
    v == Some(&JsValue::Bool(false))
}

/// `a || b || …` over JSON values: the first truthy one.
fn first_truthy<'a>(vals: impl IntoIterator<Item = Option<&'a JsValue>>) -> Option<&'a JsValue> {
    vals.into_iter().flatten().find(|v| v.truthy())
}

fn lower_trim(v: Option<&JsValue>) -> String {
    js_trim(&str_nullish(v)).to_lowercase()
}

fn plain_object(v: Option<&JsValue>) -> Option<&JsObject> {
    match v {
        Some(JsValue::Object(o)) => Some(o),
        _ => None,
    }
}

fn is_int_number(v: Option<&JsValue>) -> Option<f64> {
    match v {
        Some(JsValue::Number(n)) if n.is_finite() && n.fract() == 0.0 => Some(*n),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Routing-derived values

/// `normalizeCacheTtl(value)` (fallback `1h`).
pub fn normalize_cache_ttl(value: Option<&JsValue>) -> &'static str {
    match lower_trim(value).as_str() {
        "1h" | "1hr" | "60m" | "3600" | "hour" | "1hour" | "default" => "1h",
        "5m" | "5min" | "300" => "5m",
        _ => DEFAULT_CACHE_TTL,
    }
}

/// `cacheTtlFromRouting(routing)`.
pub fn cache_ttl_from_routing(routing: &JsValue) -> &'static str {
    normalize_cache_ttl(get(routing.get("compatibility"), "cache_ttl"))
}

/// `thinkingDisplayMode(routing)`.
pub fn thinking_display_mode(routing: &JsValue) -> &'static str {
    if lower_trim(get(routing.get("compatibility"), "thinking_display")) == "passthrough" {
        "passthrough"
    } else {
        "summarized"
    }
}

/// `ccEntrypointFromRouting(routing)`.
pub fn cc_entrypoint_from_routing(routing: &JsValue) -> &'static str {
    if get(routing.get("compatibility"), "cc_entrypoint").and_then(JsValue::as_str)
        == Some("sdk-cli")
    {
        "sdk-cli"
    } else {
        "cli"
    }
}

pub fn prewarm_enabled(routing: &JsValue) -> bool {
    is_true(get(routing.get("inference"), "prewarm_enabled"))
}

/// `streamIdleTimeoutMs(routing)` with the default fallback
/// `Number(process.env.KIN_STREAM_IDLE_TIMEOUT) || 180_000`.
pub fn stream_idle_timeout_ms(routing: Option<&JsValue>, env: &SlotEnv) -> f64 {
    let env_ms = match env.get("KIN_STREAM_IDLE_TIMEOUT") {
        Some(s) => jsjson::js_string_to_number(s),
        None => f64::NAN,
    };
    let fallback = if env_ms.is_nan() || env_ms == 0.0 {
        DEFAULT_STREAM_IDLE_MS
    } else {
        env_ms
    };
    let ms = js_number(get(routing, "failover").and_then(|f| f.get("stream_idle_timeout_ms")));
    if !ms.is_finite() || ms <= 0.0 {
        return fallback;
    }
    STREAM_IDLE_TIMEOUT_MAX_MS.min(STREAM_IDLE_TIMEOUT_MIN_MS.max(js_round(ms)))
}

/// `maxRequestBytes(routing)`.
pub fn max_request_bytes(routing: Option<&JsValue>) -> f64 {
    let mib = js_number(get(routing, "failover").and_then(|f| f.get("max_request_mib")));
    if !mib.is_finite() || mib <= 0.0 {
        return DEFAULT_MAX_REQUEST_BYTES;
    }
    128f64.min(8f64.max(js_round(mib))) * 1024.0 * 1024.0
}

/// `inboundBodyLimit(routing, KIN_MAX_BODY)`: caps `failover.max_request_mib` by `KIN_MAX_BODY`
/// (defaulting to 128 MiB when unset/invalid), matching `gateway-bin`.
pub fn max_request_bytes_with_env(routing: Option<&JsValue>, env: &SlotEnv) -> f64 {
    const DEFAULT_CEILING: f64 = 128.0 * 1024.0 * 1024.0;
    let ceiling = env
        .get("KIN_MAX_BODY")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(DEFAULT_CEILING);
    ceiling.min(max_request_bytes(routing))
}

/// `normalizeSessionIdleTtlSeconds(value)` (fallback 600).
pub fn normalize_session_idle_ttl_seconds(value: Option<&JsValue>) -> f64 {
    match value {
        None | Some(JsValue::Null) => SESSION_IDLE_TTL_DEFAULT,
        Some(JsValue::String(s)) if s.is_empty() => SESSION_IDLE_TTL_DEFAULT,
        v => match is_int_number(v) {
            Some(n) if (1.0..=86_400.0).contains(&n) => n,
            _ => SESSION_IDLE_TTL_DEFAULT,
        },
    }
}

/// `normalizeModeBBuilderProfile(value)` (fallback `auto`).
pub fn normalize_mode_b_builder_profile(value: Option<&JsValue>) -> &'static str {
    match value {
        None | Some(JsValue::Null) => "auto",
        Some(JsValue::String(s)) if s.is_empty() => "auto",
        v => {
            let raw = lower_trim(v);
            MODE_B_BUILDER_PROFILES
                .iter()
                .find(|p| **p == raw)
                .copied()
                .unwrap_or("auto")
        }
    }
}

/// `normalizeModeBMaxBuilders(value)`.
pub fn normalize_mode_b_max_builders(value: Option<&JsValue>) -> Option<f64> {
    match value {
        None | Some(JsValue::Null) => None,
        Some(JsValue::String(s)) if s.is_empty() => None,
        v => {
            let n = js_number(v);
            (n.is_finite() && n.fract() == 0.0 && (1.0..=20.0).contains(&n)).then_some(n)
        }
    }
}

/// `modelEffortTable(routing, previous)`; `models` = `getModelPolicy().models`.
pub fn model_effort_table(
    routing: Option<&JsValue>,
    previous: Option<&JsValue>,
    models: Option<&JsObject>,
) -> JsValue {
    if routing.is_none() {
        return match previous {
            Some(v @ JsValue::Object(_)) => v.clone(),
            _ => JsValue::Object(JsObject::new()),
        };
    }
    let mut out = JsObject::new();
    if let Some(models) = models {
        for (id, row) in models.iter() {
            let effort = row
                .get("params")
                .and_then(|p| p.get("default_effort"))
                .and_then(JsValue::as_str);
            if let Some(e) = effort.filter(|e| PANEL_EFFORTS.contains(e)) {
                out.set(id.to_lowercase(), e);
            }
        }
    }
    JsValue::Object(out)
}

// ---------------------------------------------------------------------------
// Persona preset

/// `parsePersonaPreset(value, { fallback, allowCustom })`; `fallback = None` is JS `null`.
pub fn parse_persona_preset(
    value: Option<&JsValue>,
    fallback: Option<&'static str>,
    allow_custom: bool,
) -> Option<&'static str> {
    let raw = lower_trim(value);
    match raw.as_str() {
        "" | "inherit" | "global" | "default" => fallback,
        "official_full" | "full" | "agent_official" | OFFICIAL_303_PRESET | "303"
        | "official-303" => Some("official_full"),
        "official" | "official_prompt" | "prompt" | "agent_prompt" | "cc_prompt" => {
            Some("official")
        }
        "zero" | "zero_inject" | "0" | "0inject" | "0-inject" => Some("zero"),
        "custom" | "diy" | "manual" if allow_custom => Some("custom"),
        _ => fallback,
    }
}

/// `personaPresetFromLegacyMode(mode)`.
pub fn persona_preset_from_legacy_mode(mode: &str) -> &'static str {
    match js_trim(mode).to_lowercase().as_str() {
        "" => DEFAULT_PERSONA_PRESET,
        "official_prompt" | "prompt" | "agent_prompt" | "cc_prompt" => "official",
        "zero" | "zero_inject" | "0inject" | "0-inject" => "zero",
        _ => "custom",
    }
}

fn unified(raw: &str) -> &'static str {
    parse_persona_preset(
        Some(&JsValue::from(raw)),
        Some(DEFAULT_PERSONA_PRESET),
        true,
    )
    .unwrap_or(DEFAULT_PERSONA_PRESET)
}

/// `resolveGlobalUnifiedPreset(routing)`.
pub fn resolve_global_unified_preset(routing: &JsValue) -> &'static str {
    let compat = plain_object(routing.get("compatibility"));
    let field = |k: &str| js_trim(&str_nullish(compat.and_then(|c| c.get(k)))).to_string();
    // canonicalPersonaCompat maps official_303 / 303 / official-303 to official_full;
    // parsePersonaPreset gives the same answer for those, so no separate step.
    let persona = field("persona_preset");
    if !persona.is_empty() {
        return unified(&persona);
    }
    let inject = field("persona_inject");
    if !inject.is_empty() {
        return unified(persona_preset_from_legacy_mode(&inject));
    }
    let legacy = field("crag_persona_preset");
    if !legacy.is_empty() {
        return unified(&legacy);
    }
    DEFAULT_PERSONA_PRESET
}

/// `resolveSlotPersonaPreset(vm, routing)`.
pub fn resolve_slot_persona_preset(vm: &JsValue, routing: &JsValue) -> &'static str {
    match parse_persona_preset(vm.get("persona_preset"), Some(""), false) {
        Some(p) if !p.is_empty() => p,
        _ => resolve_global_unified_preset(routing),
    }
}

fn truthy_env(v: Option<&str>) -> bool {
    matches!(
        js_trim(v.unwrap_or("")).to_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// `resolveCliSystemLayout(vm, routing)`.
pub fn resolve_cli_system_layout(vm: &JsValue, routing: &JsValue, env: &SlotEnv) -> &'static str {
    let preset = resolve_slot_persona_preset(vm, routing);
    if truthy_env(env.get("KIN_WRAP_CLI_LEGACY_LAYOUT")) {
        return if preset == "zero" { "zero" } else { "identity" };
    }
    preset
}

/// `profileForPreset(preset).cliVersion`.
pub fn profile_cli_version(preset: &str) -> &'static str {
    match js_trim(preset).to_lowercase().as_str() {
        "official" | "official_full" | OFFICIAL_303_PRESET | "303" | "official-303" | "zero" => {
            OFFICIAL_PROFILE_CLI_VERSION
        }
        _ => LEGACY_PROFILE_CLI_VERSION,
    }
}

// ---------------------------------------------------------------------------
// Telemetry

/// `telemetryUploadInterval(routing)`.
pub fn telemetry_upload_interval(routing: Option<&JsValue>) -> f64 {
    match is_int_number(get(get(routing, "telemetry"), "upload_interval_seconds")) {
        Some(n) if n % 60.0 == 0.0 && (60.0..=86_400.0).contains(&n) => n,
        _ => TELEMETRY_UPLOAD_INTERVAL_DEFAULT,
    }
}

/// `telemetryAuditRetentionDays(routing, projectRoot)` with the routing already
/// chosen (`routing ?? routingFile`).
pub fn telemetry_audit_retention_days(routing: Option<&JsValue>) -> f64 {
    match get(get(routing, "telemetry"), "audit_retention_days") {
        Some(JsValue::Number(n)) if [1.0, 7.0, 30.0].contains(n) => *n,
        _ => 7.0,
    }
}

/// `buildNativeTelemetry(vm, projectRoot, routing)` with the routing already chosen.
pub fn build_native_telemetry(vm: &JsValue, routing: Option<&JsValue>) -> JsObject {
    let proxy_id = match first_truthy([get(vm.get("proxy"), "id")]) {
        Some(v) => js_trim(&v.to_js_string()).to_string(),
        None => String::new(),
    };
    let mut t = JsObject::new();
    t.set(
        "upload_interval_seconds",
        telemetry_upload_interval(routing),
    );
    t.set(
        "proxy_id",
        if proxy_id.is_empty() {
            JsValue::Null
        } else {
            JsValue::from(proxy_id)
        },
    );
    t.set("proxy_url", "");
    t.set("proxy_required", false);
    t
}

/// `isTelemetryEnabled(defaultSeedPolicy(vm.seed_policy || {}))`.
pub fn slot_telemetry_enabled(vm: &JsValue) -> bool {
    is_false(get(
        vm.get("seed_policy").filter(|v| v.truthy()),
        "telemetry_disabled",
    ))
}

/// `distroVersionFromPretty(pretty)`.
pub fn distro_version_from_pretty(pretty: &str) -> String {
    let b = pretty.as_bytes();
    let Some(start) = b.iter().position(u8::is_ascii_digit) else {
        return String::new();
    };
    let mut end = start;
    while end < b.len() && b[end].is_ascii_digit() {
        end += 1;
    }
    for _ in 0..2 {
        if end + 1 < b.len() && b[end] == b'.' && b[end + 1].is_ascii_digit() {
            end += 1;
            while end < b.len() && b[end].is_ascii_digit() {
                end += 1;
            }
        } else {
            break;
        }
    }
    pretty[start..end].to_string()
}

fn workstation_slot_index(vm: &JsValue) -> f64 {
    let raw = first_truthy([vm.get("id"), vm.get("vmId")])
        .map(|v| js_trim(&v.to_js_string()).to_string())
        .unwrap_or_default();
    let digits = |s: &str| -> Option<f64> {
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse::<f64>().ok())?
    };
    let lower = raw.to_lowercase();
    if let Some(rest) = lower.strip_prefix("vm-") {
        if let Some(n) = digits(rest) {
            return n;
        }
    }
    let trimmed = raw.trim_start_matches('0');
    if raw.bytes().all(|b| b.is_ascii_digit()) && !raw.is_empty() {
        // /^0*(\d+)$/ — at least one digit stays in the group.
        let group = if trimmed.is_empty() { "0" } else { trimmed };
        return digits(group).unwrap_or(0.0);
    }
    0.0
}

fn workstation_family(vm: &JsValue) -> &'static str {
    let fp = vm.get("fingerprint");
    let os_id = str_nullish(get(fp, "os_id")).to_lowercase();
    let kernel = first_truthy([vm.get("kernel"), get(fp, "os_pretty")])
        .map(|v| v.to_js_string().to_lowercase())
        .unwrap_or_default();
    for fam in ["ubuntu", "debian", "arch", "fedora"] {
        if os_id == fam || kernel.contains(fam) {
            return fam;
        }
    }
    "ubuntu"
}

/// The six fields of `resolveWorkstationProfile(vm)` the CRAG telemetry identity copies.
pub fn workstation_identity(vm: &JsValue) -> JsObject {
    let family = workstation_family(vm);
    let kernels: &[&str] = match family {
        "debian" => &["6.1.0-25-amd64", "6.1.0-28-amd64", "6.1.0-31-amd64"],
        "arch" => &["6.12.8-arch1-1", "6.12.10-arch1-1", "6.13.1-arch1-1"],
        "fedora" => &["6.11.8-300.fc41.x86_64", "6.11.10-300.fc41.x86_64"],
        _ => &[
            "6.8.0-47-generic",
            "6.8.0-51-generic",
            "6.8.0-52-generic",
            "6.8.0-54-generic",
        ],
    };
    let n = workstation_slot_index(vm);
    let idx = if n == 0.0 { 1.0 } else { n };
    let linux_kernel = kernels[(idx % kernels.len() as f64) as usize];
    let pretty = match get(vm.get("fingerprint"), "os_pretty") {
        Some(v) if v.truthy() => v.to_js_string(),
        _ => String::new(),
    };
    let version = distro_version_from_pretty(&pretty);
    let version = if version.is_empty() {
        match family {
            "ubuntu" => "24.04",
            "debian" => "12",
            "fedora" => "41",
            _ => "",
        }
        .to_string()
    } else {
        version
    };
    let mut o = JsObject::new();
    o.set("linux_kernel", linux_kernel);
    o.set("linux_distro_id", family);
    o.set("linux_distro_version", version);
    o.set("shell", "/bin/bash");
    o.set("terminal", "xterm-256color");
    o.set(
        "package_managers",
        match family {
            "arch" => "pacman",
            "fedora" => "dnf",
            _ => "apt",
        },
    );
    o
}

// ---------------------------------------------------------------------------
// CRAG manifest and the Claude CLI path

fn caps_include(caps: Option<&JsValue>, want: &str) -> bool {
    matches!(caps, Some(JsValue::Array(a)) if a.iter().any(|c| c.as_str() == Some(want)))
}

fn caps_of<'a>(
    manifest: Option<&'a JsObject>,
    capabilities: Option<&'a JsValue>,
) -> Option<&'a JsValue> {
    match capabilities {
        Some(c @ JsValue::Array(_)) => Some(c),
        _ => match manifest.and_then(|m| m.get("capabilities")) {
            Some(c @ JsValue::Array(_)) => Some(c),
            _ => None,
        },
    }
}

/// Capability advertised by CRAG kernels running companion PTY native TUI telemetry
/// (native CC follows its natural cadence without an artificial 600s batching override).
pub const CAP_CRAG_NATIVE_TUI_TELEMETRY_V1: &str = "crag_native_tui_telemetry_v1";

/// Capability advertised by CRAG kernels running zero-PTY single-process in-memory SHM telemetry
/// (native CC follows its natural cadence without an artificial 600s batching override).
pub const CAP_CRAG_SHM_INMEM_TELEMETRY_V1: &str = "crag_shm_inmem_telemetry_v1";

fn caps_support_native_telemetry(caps: Option<&JsValue>) -> bool {
    caps_include(caps, CAP_CRAG_NATIVE_TUI_TELEMETRY_V1)
        || caps_include(caps, CAP_CRAG_SHM_INMEM_TELEMETRY_V1)
}

/// `supportsModeBAdaptiveBuildersKernel({ manifest, capabilities })`.
pub fn supports_mode_b_adaptive_builders_kernel(
    manifest: Option<&JsObject>,
    capabilities: Option<&JsValue>,
) -> bool {
    caps_include(
        caps_of(manifest, capabilities),
        "mode_b_adaptive_builders_v1",
    )
}

/// True when the target CRAG kernel advertises native CC telemetry
/// (`crag_native_tui_telemetry_v1` or `crag_shm_inmem_telemetry_v1`) so `kernel.json` omits the
/// artificial 600s batching override.
pub fn supports_crag_native_tui_telemetry_kernel(
    manifest: Option<&JsObject>,
    capabilities: Option<&JsValue>,
) -> bool {
    caps_support_native_telemetry(caps_of(manifest, capabilities))
}

fn non_empty_caps_array(v: Option<&JsValue>) -> Option<&JsValue> {
    match v {
        Some(c @ JsValue::Array(arr)) if !arr.is_empty() => Some(c),
        _ => None,
    }
}

/// Resolves whether a CRAG kernel supports native telemetry (`crag_native_tui_telemetry_v1` or
/// `crag_shm_inmem_telemetry_v1`) with manifest precedence:
/// - Explicit non-empty `caps_arg` or an installed `manifest.capabilities` array is authoritative
///   and MUST NOT be overridden by stale persisted capabilities on `target`.
/// - Only when neither is present does lookup fall back across `target` (`capabilities`,
///   `worker_status`, `workerStatus`, `runtime`, `kernel_installation`), skipping `null`,
///   non-arrays, and empty arrays.
pub fn resolve_crag_native_tui_telemetry_capability(
    manifest: Option<&JsObject>,
    caps_arg: Option<&JsValue>,
    target: &JsValue,
) -> bool {
    if let Some(explicit) = non_empty_caps_array(caps_arg) {
        return caps_support_native_telemetry(Some(explicit));
    }
    if let Some(manifest_caps @ JsValue::Array(_)) = manifest.and_then(|m| m.get("capabilities")) {
        return caps_support_native_telemetry(Some(manifest_caps));
    }
    let fallback = [
        target.get("capabilities"),
        get(target.get("worker_status"), "capabilities"),
        get(target.get("workerStatus"), "capabilities"),
        get(target.get("runtime"), "capabilities"),
        get(target.get("kernel_installation"), "capabilities"),
    ]
    .into_iter()
    .find_map(non_empty_caps_array);
    caps_support_native_telemetry(fallback)
}

fn parse_semver_tuple(raw: &str) -> Option<(f64, f64, f64)> {
    let s = js_trim(raw);
    let s = s.strip_prefix('v').unwrap_or(s);
    let mut parts = [0f64; 3];
    let mut rest = s;
    for (i, part) in parts.iter_mut().enumerate() {
        let end = rest
            .bytes()
            .position(|b| !b.is_ascii_digit())
            .unwrap_or(rest.len());
        if end == 0 {
            return None;
        }
        *part = rest[..end].parse().ok()?;
        rest = &rest[end..];
        if i < 2 {
            rest = rest.strip_prefix('.')?;
        }
    }
    Some((parts[0], parts[1], parts[2]))
}

/// `supportsSlotMachineProfileKernel({ manifest, capabilities, version })`.
pub fn supports_slot_machine_profile_kernel(
    manifest: Option<&JsObject>,
    capabilities: Option<&JsValue>,
    version: Option<&JsValue>,
) -> bool {
    if caps_include(caps_of(manifest, capabilities), "slot_machine_profile_v1") {
        return true;
    }
    fn nn(v: Option<&JsValue>) -> Option<&JsValue> {
        v.filter(|v| !v.is_null())
    }
    let raw = nn(version)
        .or_else(|| {
            [
                "software_version",
                "version",
                "crag_version",
                "kernel_version",
                "release_version",
            ]
            .iter()
            .find_map(|k| nn(manifest.and_then(|m| m.get(k))))
        })
        .map(|v| v.to_js_string())
        .unwrap_or_default();
    match parse_semver_tuple(&raw) {
        Some((maj, min, pat)) => maj > 5.0 || (maj == 5.0 && (min > 0.0 || pat >= 2.0)),
        None => false,
    }
}

fn is_crag_semver(v: &str) -> bool {
    // ^\d+\.\d+\.\d+(?:-[A-Za-z0-9.]+)?$
    let (core, pre) = match v.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (v, None),
    };
    let nums: Vec<&str> = core.split('.').collect();
    nums.len() == 3
        && nums
            .iter()
            .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        && pre.is_none_or(|p| {
            !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.')
        })
}

/// `CRAG_CLAUDE_PATH_RE.exec(rel)` → version.
fn crag_claude_path_version(rel: &str) -> Option<&str> {
    let v = rel.strip_prefix("claude-code-")?.strip_suffix("/claude")?;
    is_crag_semver(v).then_some(v)
}

/// `resolveManifestClaudePath(manifest)` → `(path, version)`.
pub fn resolve_manifest_claude_path(manifest: Option<&JsValue>) -> Option<(String, String)> {
    let m = plain_object(manifest)?;
    if let Some(official) = m.get("officialClaude").filter(|v| !v.is_null()) {
        let o = plain_object(Some(official))?;
        let path = o.get("path")?.as_str()?;
        let version = crag_claude_path_version(path)?;
        if let Some(v) = o.get("version").filter(|v| !v.is_null()) {
            if v.as_str() != Some(version) {
                return None;
            }
        }
        return Some((path.to_string(), version.to_string()));
    }
    let sha = plain_object(m.get("sha256"))?;
    let hits: Vec<(String, String)> = sha
        .keys()
        .filter_map(|rel| crag_claude_path_version(rel).map(|v| (rel.to_string(), v.to_string())))
        .collect();
    (hits.len() == 1).then(|| hits.into_iter().next())?
}

/// `readManifestJsonFromDir(dir)`: regular file ≤ 64 KiB, a JSON object.
pub fn read_manifest_json_from_dir(dir: &str) -> Option<JsObject> {
    if dir.is_empty() {
        return None;
    }
    let file = jspath::join(&[dir, "manifest.json"]);
    let st = fs::symlink_metadata(&file).ok()?;
    if st.file_type().is_symlink() || !st.is_file() || st.len() > 64 * 1024 {
        return None;
    }
    match jsjson::parse(&fs::read_to_string(&file).ok()?).ok()? {
        JsValue::Object(o) => Some(o),
        _ => None,
    }
}

fn is_package_pointer(value: &str, arch: &str) -> bool {
    // ^packages/<arch>-[a-f0-9-]{36}$
    let Some(rest) = value.strip_prefix(&format!("packages/{arch}-")) else {
        return false;
    };
    rest.len() == 36
        && rest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-')
}

pub fn slot_crag_arch(vm: &JsValue, env: &SlotEnv, process_arch: &str) -> &'static str {
    let arch_raw = first_truthy([
        get(vm.get("runtime"), "arch"),
        vm.get("node_arch"),
        vm.get("arch"),
    ])
    .map(|v| js_trim(&v.to_js_string()).to_lowercase())
    .unwrap_or_default();
    let remote = vm.get("node_id").is_some_and(JsValue::truthy) || crate::kind::is_kvm_runtime(vm);
    vm2_core::crag_target::slot_arch(
        process_arch,
        env.get_or_empty("DOCKER_DEFAULT_PLATFORM"),
        &arch_raw,
        remote,
    )
}

/// `activeCragManifestForSlot(projectRoot, vm, homeDir)`. `process_arch` is
/// Node's `process.arch` of the control plane (`arm64` / `x64`).
pub fn active_crag_manifest_for_slot(
    project_root: &str,
    vm: &JsValue,
    home_dir: &str,
    env: &SlotEnv,
    process_arch: &str,
) -> Option<JsObject> {
    let mut dirs: Vec<String> = Vec::new();
    let vm_id = str_nullish(vm.get("id"));
    if !home_dir.is_empty() {
        dirs.push(jspath::join(&[home_dir, ".kin", "crag-v2"]));
    } else if !project_root.is_empty() && vm.get("id").is_some_and(JsValue::truthy) {
        dirs.push(jspath::join(&[
            project_root,
            "vms",
            &vm_id,
            "cli-home",
            ".kin",
            "crag-v2",
        ]));
    }
    let env_root = env.trimmed("KIN_CRAG_V2_ROOT");
    if !env_root.is_empty() {
        dirs.push(env_root);
    }
    if !project_root.is_empty() {
        let arch = slot_crag_arch(vm, env, process_arch);
        let base = jspath::join(&[project_root, "share", "crag", "kernels", "v2"]);
        let ptr = jspath::join(&[&base, &format!("current-{arch}.json")]);
        if let Ok(st) = fs::symlink_metadata(&ptr) {
            if st.is_file() && st.len() <= 4096 {
                if let Some(pkg) = fs::read_to_string(&ptr)
                    .ok()
                    .and_then(|t| jsjson::parse(&t).ok())
                    .and_then(|v| {
                        v.get("package")
                            .and_then(JsValue::as_str)
                            .map(str::to_string)
                    })
                {
                    if is_package_pointer(&pkg, arch) {
                        dirs.push(jspath::join(&[&base, &pkg]));
                    }
                }
            }
        }
        dirs.push(jspath::join(&[&base, arch]));
    }
    for dir in dirs {
        if let Some(m) = read_manifest_json_from_dir(&dir) {
            if resolve_manifest_claude_path(Some(&JsValue::Object(m.clone()))).is_some() {
                return Some(m);
            }
        }
    }
    None
}

/// The parts of Node's `slotHost(record)` the config writers read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostShape {
    /// macOS native node: no container, no telemetry block.
    pub native: bool,
    /// Cluster node with the kernel and CLI baked into its image.
    pub baked_kernel: bool,
    /// `host.slotPaths(record)` (cluster / native nodes).
    pub node_paths: Option<NodePaths>,
    /// `host.bins.{cli, cc}` when they differ from the local slot home (cluster nodes bake
    /// the CLIs at `/opt/kin-live`); `None` = `slotCliNodeBin(vm)` / `slotCcNodeBin(vm)`.
    pub bins: Option<(String, String)>,
}

/// Per-call options of `writeKernelConfig` (the ones that change values).
#[derive(Clone, Debug, Default)]
pub struct KernelOpts {
    pub token: Option<String>,
    /// `timezone` / `locale` arguments (falsy = absent).
    pub timezone: Option<String>,
    pub locale: Option<String>,
    /// `routing`: `None` is Node's `routing == null` (idle reloads re-use the previous file).
    pub routing: Option<JsValue>,
    pub runtime_mode: Option<String>,
    pub kvm_mode: Option<String>,
    pub accel: Option<String>,
    pub shared_claude_bin: Option<String>,
    pub wire_profile_readonly_dir: Option<String>,
    pub bridge_socket_dir: Option<String>,
    pub vsock_enabled: Option<bool>,
    pub listen_vsock_port: Option<JsValue>,
    pub capabilities: Option<JsValue>,
    pub crag_version: Option<JsValue>,
    /// `publish` (default true): the caller queues a sync run when the file changed.
    pub publish: bool,
}

/// Host-side facts the writers read (vm2d supplies them once).
#[derive(Clone, Debug)]
pub struct KernelCtx<'a> {
    pub project_root: &'a str,
    pub env: &'a SlotEnv,
    /// Parsed routing file, consulted only when the caller passes no routing
    /// (Node reads `KIN_ROUTING_FILE` / `config/routing.json` with legacy `src/config/routing.json` fallback).
    pub routing_file: Option<&'a JsValue>,
    /// `getModelPolicy().models`.
    pub model_policy_models: Option<&'a JsObject>,
    /// Node `process.arch` (`x64` on the production host).
    pub process_arch: &'a str,
    /// `fs.existsSync('/dev/kvm')` and `isVhostVsockUsable()`.
    pub dev_kvm: bool,
    pub vhost_vsock_usable: bool,
    /// `CRAG_CLAUDE_VERSION` (`CLAUDE_CODE_SPEC_VERSION || '2.1.354'`).
    pub crag_claude_version: &'a str,
    pub host: HostShape,
    pub privilege: Privilege,
}

/// Read the routing file the way `readRoutingConfigFile(projectRoot)` does
/// (`None` on any error, like `routingFor`'s catch).
pub fn read_routing_file(project_root: &str, env: &SlotEnv) -> Option<JsValue> {
    let over = env.trimmed("KIN_ROUTING_FILE");
    if !over.is_empty() {
        return jsjson::parse(&fs::read_to_string(over).ok()?).ok();
    }
    let primary = jspath::join(&[project_root, ROUTING_FILE_REL]);
    if let Ok(raw) = fs::read_to_string(&primary) {
        return jsjson::parse(&raw).ok();
    }
    let legacy = jspath::join(&[project_root, LEGACY_ROUTING_FILE_REL]);
    jsjson::parse(&fs::read_to_string(legacy).ok()?).ok()
}

/// Result of `resolveSlotClaude`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedClaude {
    pub bin: String,
    pub native: bool,
    pub headless_bridge: bool,
    pub custom_os: bool,
    pub shared_store: bool,
    pub wire_profile_readonly_dir: String,
}

fn shared_claude_guest_path(version: &str, store_guest_dir: &str) -> String {
    let base = store_guest_dir.trim_end_matches('/');
    let base = if base.is_empty() && store_guest_dir.is_empty() {
        CUSTOM_OS_STORE_GUEST_DIR
    } else {
        base
    };
    if is_crag_semver(version) {
        format!("{base}/claude/versions/{version}/claude")
    } else {
        format!("{base}/claude/current")
    }
}

fn read_shared_store_claude_version(project_root: &str, env: &SlotEnv, vm: &JsValue) -> String {
    let explicit = env.trimmed("KIN_SHARED_STORE_DIR");
    let root = if !explicit.is_empty() {
        jspath::resolve("/", &[&explicit])
    } else if !project_root.is_empty() {
        jspath::resolve("/", &[project_root, "store"])
    } else {
        return String::new();
    };
    let root = if crate::kind::is_kvm_runtime(vm) {
        root
    } else {
        vm2_core::crag_target::store_dir(root, slot_crag_arch(vm, env, std::env::consts::ARCH))
    };
    let Ok(target) = fs::read_link(jspath::join(&[&root, "claude", "current"])) else {
        return String::new();
    };
    let t = target.to_string_lossy().replace('\\', "/");
    t.strip_prefix("versions/")
        .and_then(|r| r.strip_suffix("/claude"))
        .filter(|v| is_crag_semver(v))
        .map(str::to_string)
        .unwrap_or_default()
}

/// `resolveSlotClaude(vm, routing, host)` for a local (non-baked) or baked host.
#[allow(clippy::too_many_arguments)]
pub fn resolve_slot_claude(
    vm: &JsValue,
    routing: &JsValue,
    ctx: &KernelCtx<'_>,
    home_dir: &str,
    manifest: Option<&JsObject>,
    mode: &ModeOpts,
    shared_claude_bin: Option<&str>,
    wire_profile_readonly_dir: Option<&str>,
) -> ResolvedClaude {
    let env = ctx.env;
    let dataplane = resolve_kernel_dataplane(vm, routing);
    let native =
        dataplane == Some("crag") && resolve_crag_kernel_version(vm, routing) == Some("v2");
    if !native {
        let wrap = dataplane == Some("wrap");
        return ResolvedClaude {
            bin: match &ctx.host.bins {
                Some((cli, cc)) => {
                    if wrap {
                        cli.clone()
                    } else {
                        cc.clone()
                    }
                }
                // Docker (bind) and KVM (9p) mount cli-home at the slot user's home, which can
                // differ from /home/kincli.
                None if matches!(dataplane, Some("wrap" | "cc"))
                    && matches!(runtime_kind(vm), RuntimeKind::Docker | RuntimeKind::Kvm) =>
                {
                    let bin = if wrap { "cli-node" } else { "cc-node" };
                    format!("{}/.kin/{bin}", slot_home(vm, mode, env))
                }
                None => if wrap {
                    CONTAINER_CLI_NODE_BIN
                } else {
                    CONTAINER_CC_NODE_BIN
                }
                .to_string(),
            },
            native: false,
            headless_bridge: false,
            custom_os: false,
            shared_store: false,
            wire_profile_readonly_dir: String::new(),
        };
    }
    // resolveActiveCragClaude('', vm, host) — LOCAL_HOST has no projectRoot.
    let baked = ctx.host.baked_kernel;
    let home = if baked { "" } else { home_dir };
    let manifest_v: Option<JsValue> = manifest
        .map(|m| JsValue::Object(m.clone()))
        .or_else(|| {
            get(vm.get("kernel_installation"), "manifest")
                .filter(|v| v.truthy())
                .cloned()
        })
        .or_else(|| {
            (!home.is_empty())
                .then(|| read_manifest_json_from_dir(&jspath::join(&[home, ".kin", "crag-v2"])))
                .flatten()
                .map(JsValue::Object)
        })
        .or_else(|| {
            let env_root = env.trimmed("KIN_CRAG_V2_ROOT");
            if env_root.is_empty() {
                return None;
            }
            let probe = if baked {
                let mut o = vm.as_object().cloned().unwrap_or_default();
                o.set("id", "");
                JsValue::Object(o)
            } else {
                vm.clone()
            };
            active_crag_manifest_for_slot("", &probe, "", env, ctx.process_arch)
                .map(JsValue::Object)
        });
    let from_manifest = resolve_manifest_claude_path(manifest_v.as_ref());
    let custom_os = !baked && is_custom_os_slot(vm, mode, env);
    let store_version = if custom_os {
        read_shared_store_claude_version("", env, vm)
    } else {
        String::new()
    };
    let version = from_manifest
        .as_ref()
        .map(|(_, v)| v.clone())
        .or_else(|| (!store_version.is_empty()).then(|| store_version.clone()))
        .unwrap_or_else(|| ctx.crag_claude_version.to_string());
    let rel = from_manifest
        .as_ref()
        .map(|(p, _)| p.clone())
        .unwrap_or_else(|| format!("claude-code-{version}/claude"));
    let mobj = manifest_v.as_ref().and_then(JsValue::as_object);
    let caps = first_truthy([
        mobj.and_then(|m| m.get("capabilities")),
        get(vm.get("workerStatus"), "capabilities"),
        get(vm.get("worker_status"), "capabilities"),
        get(vm.get("runtime"), "capabilities"),
        get(vm.get("kernel_installation"), "capabilities"),
    ]);
    let headless = is_headless_bridge_caps(caps);
    let custom_os2 = is_custom_os_slot(vm, mode, env);
    let unbundled = is_false(get(mobj.and_then(|m| m.get("officialClaude")), "bundled"));
    let resolved_bin = if baked {
        format!("{REMOTE_LIVE_DIR}/crag-v2/{rel}")
    } else {
        format!(
            "{}/.kin/crag-v2/{rel}",
            slot_home(vm, &ModeOpts::default(), env)
        )
    };
    let explicit_shared = shared_claude_bin
        .map(|s| js_trim(s).to_string())
        .unwrap_or_default();
    if headless {
        if custom_os2 {
            let wire = wire_profile_readonly_dir
                .map(|s| js_trim(s).to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("{CUSTOM_OS_STORE_GUEST_DIR}/profiles"));
            let use_shared = unbundled || !explicit_shared.is_empty();
            let shared_bin = if use_shared {
                if explicit_shared.is_empty() {
                    shared_claude_guest_path(&version, CUSTOM_OS_STORE_GUEST_DIR)
                } else {
                    explicit_shared
                }
            } else {
                String::new()
            };
            return ResolvedClaude {
                bin: shared_bin,
                native: true,
                headless_bridge: true,
                custom_os: true,
                shared_store: use_shared,
                wire_profile_readonly_dir: wire,
            };
        }
        return ResolvedClaude {
            bin: String::new(),
            native: true,
            headless_bridge: true,
            custom_os: false,
            shared_store: false,
            wire_profile_readonly_dir: String::new(),
        };
    }
    if custom_os2 && unbundled {
        let bin = if explicit_shared.is_empty() {
            shared_claude_guest_path(&version, CUSTOM_OS_STORE_GUEST_DIR)
        } else {
            explicit_shared
        };
        return ResolvedClaude {
            bin,
            native: true,
            headless_bridge: false,
            custom_os: false,
            shared_store: true,
            wire_profile_readonly_dir: String::new(),
        };
    }
    ResolvedClaude {
        bin: resolved_bin,
        native: true,
        headless_bridge: false,
        custom_os: false,
        shared_store: false,
        wire_profile_readonly_dir: String::new(),
    }
}

/// `requestedCragSessionSlots(vm, routing, fallback)`, with the extra requests of
/// returning sessions.
pub fn requested_crag_session_slots(
    vm: &JsValue,
    routing: Option<&JsValue>,
    fallback: &JsValue,
) -> f64 {
    let routing = routing.unwrap_or(fallback);
    resolve_session_slots(vm, routing) + crate::engine::sticky_overflow(vm, routing)
}

// ---------------------------------------------------------------------------
// The computed kernel.json

/// Everything `writeKernelConfig` decides before writing.
#[derive(Clone, Debug)]
pub struct KernelPlan {
    pub input: KernelConfigInput,
    pub config: JsObject,
    pub dataplane: &'static str,
    pub crag_v2: bool,
    pub claude: ResolvedClaude,
    /// CRAG v2 on a non-baked host: `run/crag-native-assets` and `run/work`
    /// are made private, and (unless headless bridge) `.claude.json` is synced
    /// for this target record.
    pub private_dirs: bool,
    pub accept_native_setup: Option<JsValue>,
    /// Whether telemetry would report the guest's own identity, and from which kernel.
    pub guest_identity: GuestIdentity,
}

/// A baked KVM node slot with no machine profile its kernel reads reports its guest's own
/// identity. Kernels before 6.0.17 report a built-in Ubuntu identity instead, so a live apply
/// may only turn such a slot on once its running kernel is known to be current.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GuestIdentity {
    /// Every other slot: no extra condition.
    #[default]
    NotUsed,
    /// 9p guest: the current kernel is pushed to the node before any `kernel.json`.
    PushedKernel,
    /// custom-erofs guest: boots the node's shared-store kernel, which nothing here updates.
    SharedStoreKernel,
}

fn obj_or_empty(v: &JsValue) -> JsObject {
    v.as_object().cloned().unwrap_or_default()
}

/// Compute the kernel.json object of `writeKernelConfig(projectRoot, vm, opts)`.
/// `record` = `getVm(projectRoot, vm.id) || vm`; `previous` = the current
/// kernel.json (`{}` when unreadable); `secret` = the resolved token.
pub fn plan_kernel_config(
    ctx: &KernelCtx<'_>,
    record: &JsValue,
    vm: &JsValue,
    previous: &JsObject,
    secret: &str,
    opts: &KernelOpts,
) -> KernelPlan {
    let env = ctx.env;
    let vm_id = str_nullish(vm.get("id"));
    let home_dir = jspath::join(&[ctx.project_root, "vms", &vm_id, "cli-home"]);
    let mut target = obj_or_empty(record);
    target.assign(&obj_or_empty(vm));
    let target = JsValue::Object(target);
    let prev = JsValue::Object(previous.clone());
    let routing = opts.routing.as_ref();
    let kernel_routing = routing.cloned().unwrap_or_else(|| {
        let mut o = JsObject::new();
        o.set("inference", prev.clone());
        JsValue::Object(o)
    });
    let dataplane = resolve_kernel_dataplane(&target, &kernel_routing)
        .filter(|d| !d.is_empty())
        .unwrap_or("wrap");
    let codex = is_codex_vm(record);
    let manifest = (dataplane == "crag")
        .then(|| {
            active_crag_manifest_for_slot(
                ctx.project_root,
                &target,
                &home_dir,
                env,
                ctx.process_arch,
            )
        })
        .flatten();
    let mode = ModeOpts {
        runtime_mode: opts.runtime_mode.clone(),
        kvm_mode: opts.kvm_mode.clone(),
        ..ModeOpts::default()
    };
    let claude = resolve_slot_claude(
        &target,
        &kernel_routing,
        ctx,
        &home_dir,
        manifest.as_ref(),
        &mode,
        opts.shared_claude_bin.as_deref(),
        opts.wire_profile_readonly_dir.as_deref(),
    );
    let shm = resolve_slot_shm_profile(&target, &kernel_routing, &CragOpts::none());
    let manifest_caps = manifest
        .as_ref()
        .and_then(|m| m.get("capabilities"))
        .filter(|c| c.truthy());
    let capacity_opts = CragOpts {
        present: true,
        capabilities: manifest_caps,
        headless_bridge: false,
        shm_profile: shm,
    };
    let active_mp = (!ctx.host.native && !codex)
        .then(|| plain_object(target.get("machine_profile")).cloned())
        .flatten();
    let caps_arg: Option<JsValue> = first_truthy([
        opts.capabilities.as_ref(),
        get(target.get("workerStatus"), "capabilities"),
    ])
    .cloned();
    // A slot created with a computer system choice runs a kernel that reads the profile
    // (`slot_machine_profile_v1`), even before `host_ready` reports its capabilities.
    let chose_computer_os = ["target_computer_os", "computer_os"]
        .iter()
        .any(|k| normalize_computer_os(target.get(k).and_then(JsValue::as_str)).is_some());
    let supports_mp = chose_computer_os
        || supports_slot_machine_profile_kernel(
            manifest.as_ref(),
            caps_arg.as_ref(),
            opts.crag_version.as_ref().filter(|v| v.truthy()),
        );
    let emit_mp = active_mp.is_some() && supports_mp;
    // A baked KVM node keeps the guest's own identity, except for a slot whose profile
    // the kernel reads (the computer system it was created as must reach telemetry).
    let guest_identity =
        if !ctx.host.baked_kernel || runtime_kind(record) != RuntimeKind::Kvm || emit_mp {
            GuestIdentity::NotUsed
        } else if is_custom_kvm_mode(record, &ModeOpts::default(), env) {
            GuestIdentity::SharedStoreKernel
        } else {
            GuestIdentity::PushedKernel
        };
    let pick = |explicit: &Option<String>, key: &str| -> String {
        let explicit = explicit
            .as_ref()
            .filter(|s| !s.is_empty())
            .map(|s| JsValue::from(s.as_str()));
        let mp_val = active_mp.as_ref().and_then(|m| m.get(key)).cloned();
        let chosen = first_truthy([
            explicit.as_ref(),
            target.get(key),
            get(target.get("fingerprint"), key),
            previous.get(key),
            mp_val.as_ref(),
        ]);
        js_trim(&chosen.map(JsValue::to_js_string).unwrap_or_default()).to_string()
    };
    let tz = pick(&opts.timezone, "timezone");
    let loc = pick(&opts.locale, "locale");
    let default_cache_ttl = match routing {
        Some(r) => cache_ttl_from_routing(r),
        None => normalize_cache_ttl(previous.get("default_cache_ttl")),
    };
    let thinking = match routing {
        Some(r) => thinking_display_mode(r),
        None if previous.get("thinking_display").and_then(JsValue::as_str)
            == Some("passthrough") =>
        {
            "passthrough"
        }
        None => "summarized",
    };
    let prev_idle = js_number(previous.get("idle_timeout_seconds"));
    let idle_ms = if routing.is_none() && prev_idle > 0.0 {
        prev_idle * 1000.0
    } else {
        stream_idle_timeout_ms(routing, env)
    };
    let prev_max = js_number(previous.get("max_request_bytes"));
    let request_bytes = if routing.is_none() && prev_max > 0.0 {
        prev_max
    } else {
        max_request_bytes_with_env(routing, env)
    };
    let cch = match routing {
        None => !is_false(previous.get("cch_enabled")),
        Some(r) => !is_false(get(r.get("compatibility"), "cch_enabled")),
    };
    let auto_compact = match routing {
        None => normalize_auto_compact_window(
            previous
                .get("auto_compact_window")
                .unwrap_or(&JsValue::Null),
        ),
        Some(r) => normalize_auto_compact_window(
            get(r.get("compatibility"), "auto_compact_window").unwrap_or(&JsValue::Null),
        ),
    };
    let session_idle = match routing {
        None => normalize_session_idle_ttl_seconds(previous.get("session_idle_ttl_seconds")),
        Some(r) => {
            normalize_session_idle_ttl_seconds(get(r.get("inference"), "session_idle_ttl_seconds"))
        }
    };
    let model_effort = model_effort_table(
        routing,
        previous.get("model_effort"),
        ctx.model_policy_models,
    );
    let kind = runtime_kind(record);
    let (socket_path, credential_path) = match &ctx.host.node_paths {
        Some(n) => (
            format!("{}/kernel.sock", n.run),
            format!("{}/credentials.json", n.claude),
        ),
        None => (
            if kind == RuntimeKind::Kvm {
                "/run/kin-guest/kernel.sock"
            } else {
                "/run/kin/kernel.sock"
            }
            .to_string(),
            format!("{}/credentials.json", slot_claude_dir(&target, &mode, env)),
        ),
    };
    let routing_or_empty = routing.cloned().unwrap_or_else(JsValue::object);
    let (_, slots_per_worker) = kernel_slot_counts(
        vm,
        &routing_or_empty,
        &capacity_opts,
        env,
        dataplane == "crag",
    );
    let persona = resolve_slot_persona_preset(vm, &routing_or_empty);
    let routing_for_telemetry: Option<&JsValue> = match routing {
        Some(r) if r.truthy() => Some(r),
        _ => ctx.routing_file,
    };
    let telemetry = (!ctx.host.native && !is_codex_vm(&target))
        .then(|| build_native_telemetry(&target, routing_for_telemetry));
    let test_endpoints = env.get("KIN_KERNEL_TEST_ENDPOINTS") == Some("1");

    let crag_v2 = dataplane == "crag"
        && resolve_crag_kernel_version(&target, &kernel_routing) == Some("v2")
        && !ctx.host.native;
    let mut private_dirs = false;
    let mut accept_native_setup = None;
    let crag_block = crag_v2.then(|| {
        let audit_routing = routing.or(ctx.routing_file);
        let shm_block = match shm {
            Some(p) if p == NATIVE_MULTISESSION_PROFILE => ShmBlock::NativeMultisession {
                memory_high_mib: JsValue::from(
                    resolve_native_multisession_capacity(&target, &kernel_routing)
                        .memory_high_mib(),
                ),
            },
            Some(p) if p == CO_LOCATED_SHM_PROFILE => ShmBlock::CoLocated,
            _ => ShmBlock::None,
        };
        let (b_profile, b_max) = match routing {
            None => (
                normalize_mode_b_builder_profile(previous.get("mode_b_builder_profile")),
                normalize_mode_b_max_builders(previous.get("mode_b_max_builders")),
            ),
            Some(r) => (
                normalize_mode_b_builder_profile(get(r.get("inference"), "mode_b_builder_profile")),
                normalize_mode_b_max_builders(get(r.get("inference"), "mode_b_max_builders")),
            ),
        };
        let supports_b =
            supports_mode_b_adaptive_builders_kernel(manifest.as_ref(), caps_arg.as_ref());
        let native_tui_telemetry = resolve_crag_native_tui_telemetry_capability(
            manifest.as_ref(),
            caps_arg.as_ref(),
            &target,
        );
        let slot_custom_os = claude.custom_os
            || claude.shared_store
            || (is_crag_debian13_kernel(&str_nullish(target.get("kernel")))
                && is_custom_os_slot(
                    &target,
                    &ModeOpts {
                        runtime_mode: opts.runtime_mode.clone(),
                        ..ModeOpts::default()
                    },
                    env,
                ));
        let custom_os = slot_custom_os.then(|| {
            let wire = if claude.wire_profile_readonly_dir.is_empty() {
                CUSTOM_OS_PROFILES_DIR.to_string()
            } else {
                claude.wire_profile_readonly_dir.clone()
            };
            let bridge = opts
                .bridge_socket_dir
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| CUSTOM_OS_BRIDGE_TMPFS_DIR.to_string());
            (wire, js_trim(&bridge).to_string())
        });
        let custom_kvm = (kind == RuntimeKind::Kvm && is_custom_kvm_mode(&target, &mode, env))
            .then(|| {
                let accel = first_truthy([
                    opts.accel
                        .as_ref()
                        .map(|s| JsValue::from(s.as_str()))
                        .as_ref(),
                    get(target.get("runtime"), "accel"),
                ])
                .map(|v| js_trim(&v.to_js_string()).to_lowercase())
                .unwrap_or_default();
                let use_vsock = opts.vsock_enabled == Some(true)
                    || (opts.vsock_enabled != Some(false)
                        && accel != "tcg"
                        && ctx.dev_kvm
                        && ctx.vhost_vsock_usable);
                if !use_vsock {
                    return None;
                }
                let port = match opts.listen_vsock_port.as_ref().filter(|v| !v.is_null()) {
                    Some(v) => js_number(Some(v)),
                    None => DEFAULT_KVM_VSOCK_PORT,
                };
                (port.is_finite() && port.fract() == 0.0 && (1.0..=65535.0).contains(&port))
                    .then_some(port)
            });
        if !ctx.host.baked_kernel {
            private_dirs = true;
            if !claude.headless_bridge {
                let mut t = obj_or_empty(&target);
                if let Some(mp) = &active_mp {
                    t.set("machine_profile", mp.clone());
                }
                accept_native_setup = Some(JsValue::Object(t));
            }
        }
        let telemetry_identity = if telemetry.is_some() && slot_telemetry_enabled(&target) {
            match (guest_identity, &active_mp, emit_mp) {
                (GuestIdentity::NotUsed, Some(mp), true) => {
                    TelemetryIdentity::FromProfile(build_telemetry_identity_from_profile(mp))
                }
                (GuestIdentity::NotUsed, ..) => {
                    TelemetryIdentity::Workstation(workstation_identity(&target))
                }
                (GuestIdentity::PushedKernel, ..) => TelemetryIdentity::GuestOwn,
                // Its shared-store kernel may be too old: only a live apply turns it on.
                (GuestIdentity::SharedStoreKernel, ..) => TelemetryIdentity::Untouched,
            }
        } else {
            TelemetryIdentity::Untouched
        };
        CragV2Block {
            audit_retention_days: JsValue::from(telemetry_audit_retention_days(audit_routing)),
            requested_session_slots: requested_crag_session_slots(
                &target,
                routing,
                &kernel_routing,
            ),
            prewarm_enabled: prewarm_enabled(&kernel_routing),
            shm: shm_block,
            mode_b_builder_profile: b_profile.to_string(),
            kernel_supports_mode_b_adaptive: supports_b,
            mode_b_max_builders: b_max,
            custom_os,
            custom_kvm,
            telemetry_identity,
            native_tui_telemetry,
        }
    });

    let input = KernelConfigInput {
        vm_id: vm.get("id").cloned().unwrap_or(JsValue::Null),
        socket_path,
        credential_path,
        internal_token: secret.to_string(),
        idle_timeout_seconds: (idle_ms / 1000.0).ceil(),
        session_idle_ttl_seconds: JsValue::from(session_idle),
        max_request_bytes: request_bytes,
        runtime_kind: kind.as_str().to_string(),
        test_endpoints,
        dataplane: dataplane.to_string(),
        claude_bin: JsValue::from(claude.bin.clone()),
        slots_per_worker,
        persona_preset: JsValue::from(persona),
        system_layout: JsValue::from(resolve_cli_system_layout(vm, &routing_or_empty, env)),
        cli_version: JsValue::from(profile_cli_version(persona)),
        default_cache_ttl: JsValue::from(default_cache_ttl),
        thinking_display: JsValue::from(thinking),
        cc_entrypoint: JsValue::from(match routing {
            None if previous.get("cc_entrypoint").and_then(JsValue::as_str) == Some("sdk-cli") => {
                "sdk-cli"
            }
            None => "cli",
            Some(r) => cc_entrypoint_from_routing(r),
        }),
        cch_enabled: cch,
        auto_compact_window: auto_compact,
        model_effort,
        telemetry,
        crag_v2: crag_block,
        machine_profile: active_mp.as_ref().filter(|_| emit_mp).map(|mp| {
            (
                to_public_slot_machine_profile(mp),
                build_telemetry_identity_from_profile(mp),
            )
        }),
        timezone: tz,
        locale: loc,
        anthropic_base_url: if test_endpoints {
            env.trimmed("KIN_ANTHROPIC_BASE_URL")
        } else {
            String::new()
        },
        oauth_token_url: if test_endpoints {
            env.trimmed("KIN_OAUTH_TOKEN_URL")
        } else {
            String::new()
        },
    };
    let config = build_kernel_config(&input);
    KernelPlan {
        input,
        config,
        dataplane,
        crag_v2,
        claude,
        private_dirs,
        accept_native_setup,
        guest_identity,
    }
}

// ---------------------------------------------------------------------------
// Side effects of the CRAG v2 branch

/// `ensureHostPrivateDir(dir, { uid, gid, privileged })`.
pub fn ensure_host_private_dir(
    dir: &str,
    owner: FileOwner,
    privilege: Privilege,
) -> std::io::Result<()> {
    let existing = match fs::symlink_metadata(dir) {
        Ok(m) => Some(m),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let existing = match existing {
        Some(m) if m.file_type().is_symlink() || !m.is_dir() => {
            fs::remove_file(dir)?;
            None
        }
        other => other,
    };
    if existing.is_none() {
        fs::DirBuilder::new().mode(0o700).create(dir)?;
    }
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    if privilege.root {
        let (u, g) = owner.chown_ids();
        std::os::unix::fs::chown(dir, u, g)?;
    }
    Ok(())
}

fn is_hex_device_id(v: Option<&JsValue>) -> bool {
    let s = js_trim(&str_nullish(v.filter(|v| v.truthy()))).to_string();
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// `syncSlotClaudeProfileJson(homeDir, vm, { workDir, containerHome })`:
/// make both `.claude.json` files say onboarding done, dark theme, the slot's
/// device/machine ids, the account (no email) and trusted work dirs.
pub fn sync_slot_claude_profile_json(
    home_dir: &str,
    vm: &JsValue,
    work_dir: &str,
    container_home: &str,
    owner: FileOwner,
    privilege: Privilege,
    clock: &dyn Clock,
) -> std::io::Result<bool> {
    if home_dir.is_empty() {
        return Ok(false);
    }
    // assertSafeSlotCredentialPaths: refuse symlinked homes / .claude dirs.
    for p in [home_dir.to_string(), jspath::join(&[home_dir, ".claude"])] {
        if let Ok(m) = fs::symlink_metadata(&p) {
            if m.file_type().is_symlink() || !m.is_dir() {
                return Err(std::io::Error::other("unsafe_credential_path"));
            }
        }
    }
    let config_dir = jspath::join(&[home_dir, ".claude"]);
    let created = !Path::new(home_dir).exists();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(home_dir)?;
    let (u, g) = owner.chown_ids();
    if created && privilege.root {
        let _ = std::os::unix::fs::chown(home_dir, u, g);
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&config_dir)?;
    if privilege.root {
        let _ = std::os::unix::fs::chown(&config_dir, u, g);
    }
    let mp = plain_object(vm.get("machine_profile"));
    let mp_dev = mp.and_then(|m| m.get("device_id"));
    let fp_dev = get(vm.get("fingerprint"), "device_id");
    let device_id = if is_hex_device_id(mp_dev) {
        mp_dev.map(JsValue::to_js_string).unwrap_or_default()
    } else if is_hex_device_id(fp_dev) && mp.is_some() {
        fp_dev.map(JsValue::to_js_string).unwrap_or_default()
    } else {
        String::new()
    };
    let mp_mid = mp.and_then(|m| m.get("machine_id"));
    let machine_id = if is_hex_device_id(mp_mid) {
        mp_mid.map(JsValue::to_js_string).unwrap_or_default()
    } else {
        device_id.clone()
    };
    let str_of = |v: Option<&JsValue>| {
        js_trim(
            &v.filter(|v| v.truthy())
                .map(JsValue::to_js_string)
                .unwrap_or_default(),
        )
        .to_string()
    };
    let account = {
        let a = str_of(get(vm.get("claude"), "account_uuid"));
        if a.is_empty() {
            str_of(vm.get("account_uuid"))
        } else {
            a
        }
    };
    let org = {
        let o = str_of(get(vm.get("claude"), "org_uuid"));
        if o.is_empty() {
            str_of(vm.get("org_uuid"))
        } else {
            o
        }
    };
    let mut wrote = false;
    for file in [
        jspath::join(&[&config_dir, ".claude.json"]),
        jspath::join(&[home_dir, ".claude.json"]),
    ] {
        let mut doc = JsObject::new();
        let mut mode = 0o600;
        let mut ids = if privilege.root { (u, g) } else { (None, None) };
        let mut existed = false;
        match fs::symlink_metadata(&file) {
            Ok(st) => {
                if st.file_type().is_symlink() || !st.is_file() {
                    continue;
                }
                existed = true;
                mode = st.mode() & 0o777;
                ids = (Some(st.uid()), Some(st.gid()));
                match fs::read_to_string(&file)
                    .ok()
                    .and_then(|t| jsjson::parse(&t).ok())
                {
                    Some(JsValue::Object(o)) => doc = o,
                    _ => continue,
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => continue,
        }
        let mut changed = !existed;
        if !is_true(doc.get("hasCompletedOnboarding")) {
            doc.set("hasCompletedOnboarding", true);
            changed = true;
        }
        if !matches!(doc.get("theme"), Some(JsValue::String(s)) if !s.is_empty()) {
            doc.set("theme", "dark");
            changed = true;
        }
        if !device_id.is_empty()
            && doc.get("userID").and_then(JsValue::as_str) != Some(device_id.as_str())
        {
            doc.set("userID", device_id.clone());
            changed = true;
        }
        if !machine_id.is_empty()
            && doc.get("machineID").and_then(JsValue::as_str) != Some(machine_id.as_str())
        {
            doc.set("machineID", machine_id.clone());
            changed = true;
        }
        if !account.is_empty() {
            let prev = plain_object(doc.get("oauthAccount"))
                .cloned()
                .unwrap_or_default();
            let mut next = JsObject::new();
            next.set("accountUuid", account.clone());
            if !org.is_empty() {
                next.set("organizationUuid", org.clone());
            }
            let prev_org = prev
                .get("organizationUuid")
                .filter(|v| v.truthy())
                .map(JsValue::to_js_string)
                .unwrap_or_default();
            if prev.get("accountUuid").and_then(JsValue::as_str) != Some(account.as_str())
                || org != prev_org
                || prev.contains_key("emailAddress")
                || prev.contains_key("email")
            {
                doc.set("oauthAccount", next);
                changed = true;
            }
        }
        for k in ["email", "emailAddress", "email_address"] {
            if doc.remove(k).is_some() {
                changed = true;
            }
        }
        if plain_object(doc.get("projects")).is_none() {
            doc.set("projects", JsObject::new());
            changed = true;
        }
        for folder in [work_dir, container_home]
            .into_iter()
            .filter(|f| !f.is_empty())
        {
            let mut projects = plain_object(doc.get("projects"))
                .cloned()
                .unwrap_or_default();
            let mut project = plain_object(projects.get(folder))
                .cloned()
                .unwrap_or_default();
            if is_true(project.get("hasTrustDialogAccepted")) {
                continue;
            }
            project.set("hasTrustDialogAccepted", true);
            projects.set(folder, project);
            doc.set("projects", projects);
            changed = true;
        }
        if !changed {
            continue;
        }
        let tmp = format!("{file}.{}.{}.tmp", std::process::id(), clock.now_ms());
        let body = format!("{}\n", jsjson::stringify(&JsValue::Object(doc)));
        {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(mode)
                .open(&tmp)?;
            f.write_all(body.as_bytes())?;
        }
        if ids.0.is_some() || ids.1.is_some() {
            let _ = std::os::unix::fs::chown(&tmp, ids.0, ids.1);
        }
        fs::rename(&tmp, &file)?;
        wrote = true;
    }
    Ok(wrote)
}

/// `ensureSlotClaudeOwnership(homeDir, uid, gid)` (oauth-credentials.mjs:761):
/// `cli-home/.claude` exists (0700) and the home, `.claude` and the
/// credential files belong to the slot uid:gid (best effort, like Node).
pub fn ensure_slot_claude_ownership(home_dir: &str, uid: u32, gid: u32) -> std::io::Result<()> {
    for p in [home_dir.to_string(), jspath::join(&[home_dir, ".claude"])] {
        if let Ok(m) = fs::symlink_metadata(&p) {
            if m.file_type().is_symlink() || !m.is_dir() {
                return Err(std::io::Error::other("unsafe_credential_path"));
            }
        }
    }
    let claude_dir = jspath::join(&[home_dir, ".claude"]);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&claude_dir)?;
    let mut paths = vec![home_dir.to_string(), claude_dir.clone()];
    for name in [
        "credentials.json",
        "credentials.json.lock",
        ".credentials.json",
    ] {
        paths.push(jspath::join(&[&claude_dir, name]));
    }
    for p in paths {
        match fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_symlink() => {
                let _ = std::os::unix::fs::lchown(&p, Some(uid), Some(gid));
            }
            Ok(_) => {
                let _ = std::os::unix::fs::chown(&p, Some(uid), Some(gid));
            }
            Err(_) => {}
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The writers

/// What `writeKernelConfig` returns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KernelWritten {
    pub run_dir: String,
    pub config_path: String,
    pub changed: bool,
    pub session_policy_changed: bool,
    pub persona_preset: String,
    /// The caller should queue a sync run (`changed && publish`).
    pub queue_sync: bool,
}

fn chmod_quiet(path: &str, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
}

fn prepare_run_dir(run_dir: &str, owner: FileOwner, privilege: Privilege) -> std::io::Result<()> {
    crate::runfiles::ensure_run_dir(run_dir, owner, privilege)
}

/// Whether this host can serve the guest kernel over vhost-vsock. A local custom-erofs
/// KVM slot written without `listen_vsock_port` is unreachable after its next restart.
pub fn host_vhost_vsock_usable() -> bool {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(concat!("/dev", "/vhost-vsock"))
        .is_ok()
}

/// `writeKernelConfig(projectRoot, vm, opts)` for a local slot.
pub fn write_kernel_config(
    ctx: &KernelCtx<'_>,
    vm: &JsValue,
    record_on_disk: Option<&JsValue>,
    opts: &KernelOpts,
    owner: FileOwner,
    clock: &dyn Clock,
) -> std::io::Result<KernelWritten> {
    let record = record_on_disk.unwrap_or(vm);
    let vm_id = str_nullish(vm.get("id"));
    let home_dir = jspath::join(&[ctx.project_root, "vms", &vm_id, "cli-home"]);
    let run_dir = worker_run_dir(
        record,
        Some(&home_dir),
        &ctx.env.trimmed("KIN_SLOT_RUN_ROOT"),
    )
    .unwrap_or_default();
    prepare_run_dir(&run_dir, owner, ctx.privilege)?;
    let config_path = jspath::join(&[&run_dir, "kernel.json"]);
    let token_path = jspath::join(&[&run_dir, "internal.token"]);
    let previous = fs::read_to_string(&config_path)
        .ok()
        .and_then(|t| jsjson::parse(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let mut secret = js_trim(opts.token.as_deref().unwrap_or("")).to_string();
    if secret.is_empty() {
        secret = fs::read_to_string(&token_path)
            .map(|t| js_trim(&t).to_string())
            .unwrap_or_default();
    }
    if secret.is_empty() {
        secret = js_trim(&str_nullish(
            previous.get("internal_token").filter(|v| v.truthy()),
        ))
        .to_string();
    }
    if !secret.is_empty() {
        replace_slot_owned_file(&token_path, &format!("{secret}\n"), owner, clock)?;
    }
    // Before any kernel (cli-node or CRAG) starts the CLI: an empty
    // .claude/.claude.json crash-loops it (local slots only, like Node).
    if js_trim(&str_nullish(record.get("node_id"))).is_empty() && !is_codex_vm(record) {
        let _ = crate::claude_config_repair::repair_claude_config_from_backup(
            Path::new(&home_dir),
            clock.now_ms() as f64,
            crate::claude_config_repair::SETTLE_MS,
        );
    }
    let plan = plan_kernel_config(ctx, record, vm, &previous, &secret, opts);
    if plan.private_dirs {
        for name in ["crag-native-assets", "work"] {
            ensure_host_private_dir(&jspath::join(&[&run_dir, name]), owner, ctx.privilege)?;
        }
        if let Some(t) = &plan.accept_native_setup {
            sync_slot_claude_profile_json(
                &home_dir,
                t,
                "/run/kin/work",
                &slot_home(vm, &ModeOpts::default(), ctx.env),
                owner,
                ctx.privilege,
                clock,
            )?;
        }
    }
    let changed = write_config_if_changed(&config_path, &config_text(&plan.config), owner, clock)?;
    chmod_quiet(&config_path, ctx.privilege.file_mode());
    let spc = changed && session_policy_changed(&previous, &plan.config);
    Ok(KernelWritten {
        run_dir,
        config_path,
        changed,
        session_policy_changed: spc,
        persona_preset: plan
            .config
            .get("persona_preset")
            .map(JsValue::to_js_string)
            .unwrap_or_default(),
        queue_sync: changed && opts.publish,
    })
}

/// Inputs of `writeWorkerFiles(vm, projectRoot, { transparent, routing, accel })`.
#[derive(Clone, Debug, Default)]
pub struct WorkerOpts {
    pub transparent: Option<bool>,
    /// `None` = `resolveSlotRouting(projectRoot, undefined)` (the routing file, else `{}`).
    pub routing: Option<JsValue>,
    pub accel: Option<String>,
    /// `inspectContainer(kin-<id>).networkMode` (driver supplies).
    pub live_network_mode: Option<String>,
    /// `proxy_pool_config.ipv6_enabled`.
    pub ipv6_enabled: bool,
}

/// What `writeWorkerFiles` returns (paths + the kernel result).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerWritten {
    pub run_dir: String,
    pub token: String,
    pub egress: WorkerEgress,
    pub worker_changed: bool,
    pub kernel: KernelWritten,
}

/// `writeWorkerFiles(vm, projectRoot, opts)` for a local slot (the CRAG
/// custom-erofs agent sync and `ensureSlotClaudeOwnership` stay with the
/// driver; DIFFERENCES.md S6-4).
pub fn write_worker_files(
    ctx: &KernelCtx<'_>,
    vm: &JsValue,
    record_on_disk: Option<&JsValue>,
    opts: &WorkerOpts,
    owner: FileOwner,
    clock: &dyn Clock,
) -> Result<WorkerWritten, RunFilesError> {
    let env = ctx.env;
    let vm_id = str_nullish(vm.get("id"));
    let home_dir = jspath::join(&[ctx.project_root, "vms", &vm_id, "cli-home"]);
    let run_dir =
        worker_run_dir(vm, Some(&home_dir), &env.trimmed("KIN_SLOT_RUN_ROOT")).unwrap_or_default();
    // assertProxyAllowed first (decide_worker_egress checks it as well, but
    // Node throws before touching the run dir).
    if crate::socks::proxy_blocked_reason(vm.get("proxy"), opts.ipv6_enabled).is_some() {
        return Err(crate::socks::ProxyUrlError::Ipv6Disabled.into());
    }
    prepare_run_dir(&run_dir, owner, ctx.privilege)?;
    let token_path = jspath::join(&[&run_dir, "internal.token"]);
    let worker_path = jspath::join(&[&run_dir, "worker.json"]);
    let file_mode = ctx.privilege.file_mode();
    let mut token = fs::read_to_string(&token_path)
        .map(|t| js_trim(&t).to_string())
        .unwrap_or_default();
    if token.is_empty() {
        token = random_hex(32)?;
    }
    replace_slot_owned_file(&token_path, &format!("{token}\n"), owner, clock)?;
    chmod_quiet(&token_path, file_mode);
    let resolved_routing = match &opts.routing {
        Some(r) => r.clone(),
        None => ctx.routing_file.cloned().unwrap_or_else(JsValue::object),
    };
    let preset = resolve_slot_persona_preset(vm, &resolved_routing);
    let input = crate::runfiles::WorkerConfigInput {
        transparent: opts.transparent,
        live_network_mode: opts.live_network_mode.clone(),
        node_paths: ctx.host.node_paths.clone(),
        idle_timeout_ms: stream_idle_timeout_ms(Some(&resolved_routing), env),
        max_request_bytes: max_request_bytes(Some(&resolved_routing)),
        cli_version: JsValue::from(profile_cli_version(preset)),
        ipv6_enabled: opts.ipv6_enabled,
    };
    let egress = decide_worker_egress(vm, &input)?;
    let worker = crate::runfiles::build_worker_config(vm, &token, &egress, &input, env);
    let body = config_text(&worker);
    let worker_changed = if fs::read_to_string(&worker_path).is_ok_and(|cur| cur == body) {
        chown_slot_runtime_file(&worker_path, owner);
        false
    } else {
        replace_slot_owned_file(&worker_path, &body, owner, clock)?;
        true
    };
    chmod_quiet(&worker_path, file_mode);
    let timezone = first_truthy([vm.get("timezone")]).map(JsValue::to_js_string);
    let accel = opts
        .accel
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| first_truthy([get(vm.get("runtime"), "accel")]).map(JsValue::to_js_string));
    let kopts = KernelOpts {
        token: Some(token.clone()),
        timezone,
        routing: Some(resolved_routing),
        accel,
        publish: true,
        ..KernelOpts::default()
    };
    let kernel = write_kernel_config(ctx, vm, record_on_disk, &kopts, owner, clock)?;
    chmod_quiet(&token_path, 0o600);
    chmod_quiet(&worker_path, file_mode);
    chmod_quiet(&kernel.config_path, file_mode);
    let slot = crate::owner::slot_runtime_owner(vm, env);
    let conv =
        |x: f64| (x.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(&x)).then_some(x as u32);
    if let (Some(u), Some(g)) = (conv(slot.uid), conv(slot.gid)) {
        ensure_slot_claude_ownership(&home_dir, u, g)?;
    }
    Ok(WorkerWritten {
        run_dir,
        token,
        egress,
        worker_changed,
        kernel,
    })
}

/// The kernel.json `vm2d` would write for this slot, without touching disk
/// (V3 dry-run: compare with the live file byte for byte).
pub fn kernel_json_text(
    ctx: &KernelCtx<'_>,
    record: &JsValue,
    vm: &JsValue,
    previous: &JsObject,
    secret: &str,
    opts: &KernelOpts,
) -> String {
    config_text(&plan_kernel_config(ctx, record, vm, previous, secret, opts).config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docker_and_kvm_use_mounted_home_unless_host_supplies_bins() {
        let env = SlotEnv::default();
        let mut ctx = KernelCtx {
            project_root: "",
            env: &env,
            routing_file: None,
            model_policy_models: None,
            process_arch: "x64",
            dev_kvm: false,
            vhost_vsock_usable: false,
            crag_claude_version: "",
            host: HostShape::default(),
            privilege: Privilege {
                root: false,
                gid: 0,
            },
        };
        let resolve = |vm: &JsValue, ctx: &KernelCtx<'_>| {
            resolve_slot_claude(
                vm,
                &JsValue::Null,
                ctx,
                "",
                None,
                &ModeOpts::default(),
                None,
                None,
            )
            .bin
        };
        let default_vm = jsjson::parse(r#"{"runtime_type":"docker","dataplane":"wrap"}"#).unwrap();
        let custom_vm = jsjson::parse(
            r#"{"runtime_type":"docker","dataplane":"wrap","fingerprint":{"username":"demo_user"}}"#,
        )
        .unwrap();
        assert_eq!(resolve(&default_vm, &ctx), "/home/kincli/.kin/cli-node");
        assert_eq!(resolve(&custom_vm, &ctx), "/home/demo_user/.kin/cli-node");

        let cc_vm = jsjson::parse(
            r#"{"runtime_type":"docker","dataplane":"cc","fingerprint":{"username":"demo_user"}}"#,
        )
        .unwrap();
        assert_eq!(resolve(&cc_vm, &ctx), "/home/demo_user/.kin/cc-node");

        // KVM guests mount the same cli-home over 9p at `/home/$KIN_SLOT_USER`; a macOS persona's
        // `/Users/...` never becomes a guest path.
        let kvm = |dataplane: &str, fingerprint: &str| {
            jsjson::parse(&format!(
                r#"{{"runtime_type":"kvm","kernel":"ubuntu-24.04","target_computer_os":"macos","dataplane":"{dataplane}","fingerprint":{fingerprint}}}"#
            ))
            .unwrap()
        };
        let persona = r#"{"username":"demo_user","kvm_custom_user":true}"#;
        let kvm_custom = kvm("wrap", persona);
        assert_eq!(resolve(&kvm_custom, &ctx), "/home/demo_user/.kin/cli-node");
        assert_eq!(
            resolve(&kvm("cc", persona), &ctx),
            "/home/demo_user/.kin/cc-node"
        );
        // Guests from before persona users keep `kincli` whatever the fingerprint names.
        for fingerprint in ["{}", r#"{"username":"demo_user"}"#] {
            assert_eq!(
                resolve(&kvm("wrap", fingerprint), &ctx),
                "/home/kincli/.kin/cli-node"
            );
        }

        ctx.host.bins = Some((
            "/opt/kin-live/cli-node".into(),
            "/opt/kin-live/cc-node".into(),
        ));
        assert_eq!(resolve(&custom_vm, &ctx), "/opt/kin-live/cli-node");
        assert_eq!(resolve(&kvm_custom, &ctx), "/opt/kin-live/cli-node");
    }

    fn darwin_profile() -> JsObject {
        crate::machine_profile::derive_slot_machine_profile(&crate::machine_profile::ProfileInput {
            fallback_seed: "vm-07".into(),
            os_family: "darwin".into(),
            ..Default::default()
        })
    }

    fn plan_for(vm: &JsValue, baked_kernel: bool) -> JsObject {
        kernel_plan_for(vm, baked_kernel).config
    }

    fn kernel_plan_for(vm: &JsValue, baked_kernel: bool) -> KernelPlan {
        let env = SlotEnv::default();
        let ctx = KernelCtx {
            project_root: "/nonexistent-vm2-kernel-config",
            env: &env,
            routing_file: None,
            model_policy_models: None,
            process_arch: "x64",
            dev_kvm: false,
            vhost_vsock_usable: false,
            crag_claude_version: "",
            host: HostShape {
                baked_kernel,
                ..HostShape::default()
            },
            privilege: Privilege {
                root: false,
                gid: 0,
            },
        };
        let opts = KernelOpts {
            routing: Some(JsValue::Object(JsObject::new())),
            ..KernelOpts::default()
        };
        plan_kernel_config(&ctx, vm, vm, &JsObject::new(), "tok", &opts)
    }

    fn slot(extra: &[(&str, JsValue)]) -> JsValue {
        let mut o = JsObject::new()
            .with("id", "vm-07")
            .with("dataplane", "wrap")
            .with("machine_profile", darwin_profile())
            .with(
                "seed_policy",
                JsObject::new().with("telemetry_disabled", false),
            );
        for (k, v) in extra {
            o.set(*k, v.clone());
        }
        JsValue::Object(o)
    }

    /// A cli-node slot created as a macOS computer gets its profile in the first
    /// kernel.json, before `host_ready` reports `slot_machine_profile_v1`.
    #[test]
    fn wrap_slot_with_a_computer_system_emits_profile_before_capabilities() {
        let c = plan_for(&slot(&[("target_computer_os", "macos".into())]), false);
        let mp = c.get("machine_profile").expect("machine_profile");
        assert_eq!(mp.get("os_family"), Some(&JsValue::from("darwin")));
        let id = c
            .get("telemetry")
            .and_then(|t| t.get("identity"))
            .expect("telemetry.identity");
        assert_eq!(id.get("platform"), Some(&JsValue::from("macos")));
        assert_eq!(id.get("platform_raw"), Some(&JsValue::from("darwin")));

        // Legacy slot (no computer system, no capability): unchanged, no profile.
        let legacy = plan_for(&slot(&[]), false);
        assert!(legacy.get("machine_profile").is_none());
        assert!(
            legacy
                .get("telemetry")
                .and_then(|t| t.get("identity"))
                .is_none()
        );
    }

    /// A baked-kernel KVM CRAG slot with a profile its kernel reads still passes the
    /// profile identity to telemetry; without one the guest keeps its own identity, and only
    /// a 9p guest boots with telemetry on.
    #[test]
    fn baked_kvm_crag_slot_keeps_the_profile_identity() {
        let crag = |extra: &[(&str, JsValue)]| {
            let mut all: Vec<(&str, JsValue)> = vec![
                ("dataplane", "crag".into()),
                ("crag_kernel_version", "v2".into()),
                ("runtime", JsObject::new().with("type", "kvm").into()),
            ];
            all.extend(extra.iter().cloned());
            slot(&all)
        };
        let c = plan_for(&crag(&[("computer_os", "macos".into())]), true);
        let id = c
            .get("telemetry")
            .and_then(|t| t.get("identity"))
            .expect("telemetry.identity");
        assert_eq!(id.get("platform_raw"), Some(&JsValue::from("darwin")));
        assert!(c.get("machine_profile").is_some());

        let switch = |on: bool| {
            let policy = JsObject::new().with("telemetry_disabled", !on);
            ("seed_policy", JsValue::from(policy))
        };
        let bare = |extra: &[(&str, JsValue)]| {
            let mut all = vec![("machine_profile", JsValue::Null)];
            all.extend(extra.iter().cloned());
            crag(&all)
        };
        let telemetry = |vm: &JsValue, baked: bool| {
            let c = plan_for(vm, baked);
            c.get("telemetry").cloned().expect("telemetry")
        };

        // 9p guest: enabled and nothing of ours; the kernel reads the guest's identity.
        let on = telemetry(&bare(&[switch(true)]), true);
        assert_eq!(on.get("enabled"), Some(&JsValue::Bool(true)));
        assert!(on.get("identity").is_none());
        assert!(on.get("dmi_dir").is_none());
        let off = telemetry(&bare(&[switch(false)]), true);
        assert!(off.get("enabled").is_none());

        // custom-erofs guest: its kernel may be too old, so boot stays off.
        let erofs = bare(&[switch(true), ("kernel", "crag-debian13".into())]);
        assert!(telemetry(&erofs, true).get("enabled").is_none());

        // Not a baked node host: the workstation identity as before.
        let local = telemetry(&bare(&[switch(true)]), false);
        assert!(local.get("identity").is_some());

        let kind = |vm: &JsValue, baked: bool| kernel_plan_for(vm, baked).guest_identity;
        assert_eq!(kind(&bare(&[]), true), GuestIdentity::PushedKernel);
        assert_eq!(kind(&erofs, true), GuestIdentity::SharedStoreKernel);
        assert_eq!(
            kind(&crag(&[("computer_os", "macos".into())]), true),
            GuestIdentity::NotUsed
        );
        assert_eq!(kind(&bare(&[]), false), GuestIdentity::NotUsed);
    }
}
