use std::fs;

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
    build_telemetry_identity_from_profile, coerce_legacy_profile_to_linux,
    to_public_slot_machine_profile,
};
use crate::machine_spec::coerce_legacy_computer_os;
use crate::naming::worker_run_dir;
use crate::owner::FileOwner;
use crate::runfiles::{
    CUSTOM_OS_BRIDGE_TMPFS_DIR, CUSTOM_OS_PROFILES_DIR, CragV2Block, KernelConfigInput, NodePaths,
    Privilege, RunFilesError, ShmBlock, TelemetryIdentity, WorkerEgress, build_kernel_config,
    chown_slot_runtime_file, config_text, decide_worker_egress, normalize_auto_compact_window,
    replace_slot_owned_file, session_policy_changed, write_config_if_changed,
};
use crate::util::{Clock, random_hex};

mod manifest;
mod profile;
mod runtime;

use manifest::is_crag_semver;
pub use manifest::{
    CAP_CRAG_NATIVE_TUI_TELEMETRY_V1, CAP_CRAG_SHM_INMEM_TELEMETRY_V1,
    active_crag_manifest_for_slot, read_manifest_json_from_dir,
    resolve_crag_native_tui_telemetry_capability, resolve_manifest_claude_path, slot_crag_arch,
    supports_crag_native_tui_telemetry_kernel, supports_mode_b_adaptive_builders_kernel,
    supports_slot_machine_profile_kernel,
};
pub use profile::{
    ensure_host_private_dir, ensure_slot_claude_ownership, sync_slot_claude_profile_json,
};
pub use runtime::{
    KernelWritten, WorkerOpts, WorkerWritten, host_vhost_vsock_usable, write_kernel_config,
    write_worker_files,
};

pub const DEFAULT_CACHE_TTL: &str = "1h";
pub const DEFAULT_PERSONA_PRESET: &str = "official_full";
pub const OFFICIAL_303_PRESET: &str = "official_303";
pub const OFFICIAL_PROFILE_CLI_VERSION: &str = "2.1.354";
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
pub const CONTAINER_CLI_NODE_BIN: &str = "/home/kincli/.kin/cli-node";
pub const CONTAINER_CC_NODE_BIN: &str = "/home/kincli/.kin/cc-node";
pub const ROUTING_FILE_REL: &str = "config/routing.json";
pub const LEGACY_ROUTING_FILE_REL: &str = "src/config/routing.json";
const PANEL_EFFORTS: [&str; 6] = ["off", "low", "medium", "high", "xhigh", "max"];
const MODE_B_BUILDER_PROFILES: [&str; 4] = ["auto", "eco", "balanced", "performance"];

fn get<'a>(v: Option<&'a JsValue>, key: &str) -> Option<&'a JsValue> {
    v.and_then(|v| v.get(key))
}

fn is_true(v: Option<&JsValue>) -> bool {
    v == Some(&JsValue::Bool(true))
}

fn is_false(v: Option<&JsValue>) -> bool {
    v == Some(&JsValue::Bool(false))
}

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

pub fn normalize_cache_ttl(value: Option<&JsValue>) -> &'static str {
    match lower_trim(value).as_str() {
        "1h" | "1hr" | "60m" | "3600" | "hour" | "1hour" | "default" => "1h",
        "5m" | "5min" | "300" => "5m",
        _ => DEFAULT_CACHE_TTL,
    }
}

pub fn cache_ttl_from_routing(routing: &JsValue) -> &'static str {
    normalize_cache_ttl(get(routing.get("compatibility"), "cache_ttl"))
}

pub fn thinking_display_mode(routing: &JsValue) -> &'static str {
    if lower_trim(get(routing.get("compatibility"), "thinking_display")) == "passthrough" {
        "passthrough"
    } else {
        "summarized"
    }
}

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

pub fn max_request_bytes(routing: Option<&JsValue>) -> f64 {
    let mib = js_number(get(routing, "failover").and_then(|f| f.get("max_request_mib")));
    if !mib.is_finite() || mib <= 0.0 {
        return DEFAULT_MAX_REQUEST_BYTES;
    }
    128f64.min(8f64.max(js_round(mib))) * 1024.0 * 1024.0
}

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

pub fn resolve_global_unified_preset(routing: &JsValue) -> &'static str {
    let compat = plain_object(routing.get("compatibility"));
    let field = |k: &str| js_trim(&str_nullish(compat.and_then(|c| c.get(k)))).to_string();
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

pub fn resolve_cli_system_layout(vm: &JsValue, routing: &JsValue, env: &SlotEnv) -> &'static str {
    let preset = resolve_slot_persona_preset(vm, routing);
    if truthy_env(env.get("KIN_WRAP_CLI_LEGACY_LAYOUT")) {
        return if preset == "zero" { "zero" } else { "identity" };
    }
    preset
}

pub fn profile_cli_version(preset: &str) -> &'static str {
    match js_trim(preset).to_lowercase().as_str() {
        "official" | "official_full" | OFFICIAL_303_PRESET | "303" | "official-303" | "zero" => {
            OFFICIAL_PROFILE_CLI_VERSION
        }
        _ => LEGACY_PROFILE_CLI_VERSION,
    }
}

pub fn telemetry_upload_interval(routing: Option<&JsValue>) -> f64 {
    match is_int_number(get(get(routing, "telemetry"), "upload_interval_seconds")) {
        Some(n) if n % 60.0 == 0.0 && (60.0..=86_400.0).contains(&n) => n,
        _ => TELEMETRY_UPLOAD_INTERVAL_DEFAULT,
    }
}

pub fn telemetry_audit_retention_days(routing: Option<&JsValue>) -> f64 {
    match get(get(routing, "telemetry"), "audit_retention_days") {
        Some(JsValue::Number(n)) if [1.0, 7.0, 30.0].contains(n) => *n,
        _ => 7.0,
    }
}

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

pub fn slot_telemetry_enabled(vm: &JsValue) -> bool {
    is_false(get(
        vm.get("seed_policy").filter(|v| v.truthy()),
        "telemetry_disabled",
    ))
}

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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostShape {
    pub native: bool,
    pub baked_kernel: bool,
    pub node_paths: Option<NodePaths>,
    pub bins: Option<(String, String)>,
}

#[derive(Clone, Debug, Default)]
pub struct KernelOpts {
    pub token: Option<String>,
    pub timezone: Option<String>,
    pub locale: Option<String>,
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
    pub publish: bool,
}

#[derive(Clone, Debug)]
pub struct KernelCtx<'a> {
    pub project_root: &'a str,
    pub env: &'a SlotEnv,
    pub routing_file: Option<&'a JsValue>,
    pub model_policy_models: Option<&'a JsObject>,
    pub process_arch: &'a str,
    pub dev_kvm: bool,
    pub vhost_vsock_usable: bool,
    pub crag_claude_version: &'a str,
    pub host: HostShape,
    pub privilege: Privilege,
}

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
                // Docker (bind) and KVM (9p) mount cli-home at the slot user's home, which may differ from /home/kincli.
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

pub fn requested_crag_session_slots(
    vm: &JsValue,
    routing: Option<&JsValue>,
    fallback: &JsValue,
) -> f64 {
    let routing = routing.unwrap_or(fallback);
    resolve_session_slots(vm, routing) + crate::engine::sticky_overflow(vm, routing)
}

#[derive(Clone, Debug)]
pub struct KernelPlan {
    pub input: KernelConfigInput,
    pub config: JsObject,
    pub dataplane: &'static str,
    pub crag_v2: bool,
    pub claude: ResolvedClaude,
    pub private_dirs: bool,
    pub accept_native_setup: Option<JsValue>,
    pub guest_identity: GuestIdentity,
}

/// Kernels before 6.0.17 report a built-in Ubuntu identity instead of the guest's own,
/// so live apply may only enable guest-own telemetry once the kernel is known current.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GuestIdentity {
    #[default]
    NotUsed,
    PushedKernel,
    SharedStoreKernel,
}

fn obj_or_empty(v: &JsValue) -> JsObject {
    v.as_object().cloned().unwrap_or_default()
}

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
    let vm_id_fallback = target
        .get("id")
        .and_then(JsValue::as_str)
        .unwrap_or("legacy-slot");
    let active_mp = (!ctx.host.native && !codex)
        .then(|| {
            plain_object(target.get("machine_profile"))
                .map(|mp| coerce_legacy_profile_to_linux(mp, vm_id_fallback))
        })
        .flatten();
    let caps_arg: Option<JsValue> = first_truthy([
        opts.capabilities.as_ref(),
        get(target.get("workerStatus"), "capabilities"),
    ])
    .cloned();
    // Slots with an explicit computer OS choice run a profile-aware kernel even before host_ready.
    let chose_computer_os = ["target_computer_os", "computer_os"]
        .iter()
        .any(|k| coerce_legacy_computer_os(target.get(k).and_then(JsValue::as_str)).is_some());
    let supports_mp = chose_computer_os
        || supports_slot_machine_profile_kernel(
            manifest.as_ref(),
            caps_arg.as_ref(),
            opts.crag_version.as_ref().filter(|v| v.truthy()),
        );
    let emit_mp = active_mp.is_some() && supports_mp;
    // Baked KVM nodes keep guest-own identity unless the kernel reads the slot's machine profile.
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
                // Shared-store kernel may be too old; only live apply enables guest-own telemetry.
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

#[cfg(test)]
mod tests;
