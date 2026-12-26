//! `run/worker.json`, `run/kernel.json`, `run/internal.token` (compat point 3).
//!
//! Ports of `writeWorkerFiles` (`vm/vm-runtime.mjs:1109-1209`),
//! `writeKernelConfig` / `writeKernelJsonAtomically` / `kernelConfigText`
//! (`transport/rust-kernel-supervisor.mjs:1434-1823`) and
//! `replaceSlotOwnedFile` / `chownSlotRuntimeFile`
//! (`oauth/oauth-credentials.mjs:718-751`).
//!
//! Byte contract:
//! * body = `JSON.stringify(config, null, 2) + "\n"`, keys in the exact order
//!   below (any reordering makes every slot look changed → sync/restart);
//! * worker.json / kernel.json are only rewritten when the bytes differ
//!   (otherwise only the owner is corrected); internal.token is always
//!   rewritten (`<64 hex>\n`, same value);
//! * every write is `<file>.<pid>.<Date.now()>.tmp` (mode 0600) → chown →
//!   rename; afterwards files are `0600` (root) / `0640` (non-root), the token
//!   always `0600`, the run dir `0700` (root) / `02770` (non-root);
//! * owner = slot uid:gid as root, `-1:<our gid>` otherwise ([`crate::owner`]).
//!
//! What is *not* here: the routing/policy resolvers that pick the values
//! (`resolveSlotClaude`, `buildNativeTelemetry`, `wrapSlotCount`,
//! `resolveSlotPersonaPreset`, cache TTL / thinking / effort tables, …). They
//! are inputs ([`KernelConfigInput`]) — this module guarantees that the same
//! resolved values produce the same bytes, in the same order, under the same
//! conditions as Node.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};

use crate::env::SlotEnv;
use crate::jscompat_local::json::{self as jsjson, JsObject, JsValue};
use crate::kind::{ModeOpts, RuntimeKind, runtime_kind, slot_claude_dir};
use crate::naming::{is_local_egress_proxy, slot_network_for_vm};
use crate::owner::FileOwner;
use crate::socks::{ProxyUrlError, bound_proxy_url, proxy_blocked_reason};
use crate::util::{Clock, random_hex};

pub const MAX_RESPONSE_BYTES: f64 = 64.0 * 1024.0 * 1024.0;
pub const MAX_EVENT_BYTES: f64 = 64.0 * 1024.0 * 1024.0;
pub const CO_LOCATED_SHM_PROFILE: &str = "co_located_256m";
pub const NATIVE_MULTISESSION_PROFILE: &str = "native_multisession";
pub const CUSTOM_OS_PROFILES_DIR: &str = "/opt/kin/store/profiles";
pub const CUSTOM_OS_BRIDGE_TMPFS_DIR: &str = "/run/kin/bridge";

/// `kernelConfigText` / worker body: pretty JSON plus a trailing newline.
pub fn config_text(config: &JsObject) -> String {
    let mut s = jsjson::stringify_pretty(&JsValue::Object(config.clone()));
    s.push('\n');
    s
}

#[derive(Debug, thiserror::Error)]
pub enum RunFilesError {
    #[error("slot SOCKS5 proxy is required")]
    ProxyRequired,
    #[error("proxy: {0}")]
    Proxy(#[from] ProxyUrlError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

/// Node-side paths of a cluster/native node slot (`slotHost(vm).slotPaths(vm)`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodePaths {
    pub run: String,
    pub claude: String,
}

// ---------------------------------------------------------------------------
// worker.json

/// Inputs of `writeWorkerFiles` that come from outside the record.
#[derive(Clone, Debug)]
pub struct WorkerConfigInput {
    /// `transparent` option (`None` = derive from networks).
    pub transparent: Option<bool>,
    /// `inspectContainer(kin-<id>).networkMode` (driver supplies; `None` when absent).
    pub live_network_mode: Option<String>,
    pub node_paths: Option<NodePaths>,
    /// `streamIdleTimeoutMs(routing)`.
    pub idle_timeout_ms: f64,
    /// `maxRequestBytes(routing)`.
    pub max_request_bytes: f64,
    /// `profileForPreset(resolveSlotPersonaPreset(vm, routing)).cliVersion`.
    pub cli_version: JsValue,
    /// `proxy_pool_config.ipv6_enabled`.
    pub ipv6_enabled: bool,
}

/// The decided egress of a slot for its worker/kernel configs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerEgress {
    pub on_egress: bool,
    pub local: bool,
    pub proxy_url: String,
}

fn proxy_required_flag(vm: &JsValue) -> bool {
    vm.get("proxy_required") != Some(&JsValue::Bool(false))
}

/// `vmWantsOuterSocks(vm)`.
pub fn vm_wants_outer_socks(vm: &JsValue) -> bool {
    let proxy = vm.get("proxy");
    if is_local_egress_proxy(proxy) {
        return false;
    }
    vm.get("proxy_cli_enabled").is_some_and(JsValue::truthy)
        && proxy.is_some_and(JsValue::truthy)
        && proxy.is_some_and(|p| {
            p.get("host").is_some_and(JsValue::truthy) || p.get("url").is_some_and(JsValue::truthy)
        })
}

/// `workerProxyUrl(vm)`.
pub fn worker_proxy_url(vm: &JsValue, ipv6_enabled: bool) -> Result<Option<String>, ProxyUrlError> {
    if !vm_wants_outer_socks(vm) {
        return Ok(None);
    }
    let url = bound_proxy_url(vm.get("proxy"), ipv6_enabled)?;
    Ok((!url.is_empty()).then_some(url))
}

/// Egress decision of `writeWorkerFiles` (lines 1134-1140), including the
/// `assertProxyAllowed` gate at the top of the function.
pub fn decide_worker_egress(
    vm: &JsValue,
    input: &WorkerConfigInput,
) -> Result<WorkerEgress, RunFilesError> {
    if proxy_blocked_reason(vm.get("proxy"), input.ipv6_enabled).is_some() {
        return Err(ProxyUrlError::Ipv6Disabled.into());
    }
    let want = slot_network_for_vm(vm);
    let live = input.live_network_mode.clone().unwrap_or_default();
    let on_egress = input.transparent == Some(true)
        || (input.transparent != Some(false)
            && (want.starts_with("kin-eg-") || live.starts_with("kin-eg-")));
    let local = is_local_egress_proxy(vm.get("proxy"));
    let proxy_url = if on_egress || local {
        String::new()
    } else {
        worker_proxy_url(vm, input.ipv6_enabled)?.unwrap_or_default()
    };
    if !on_egress && !local && proxy_required_flag(vm) && proxy_url.is_empty() {
        return Err(RunFilesError::ProxyRequired);
    }
    Ok(WorkerEgress {
        on_egress,
        local,
        proxy_url,
    })
}

/// The worker.json object (`workerConfig`, vm-runtime.mjs:1144-1169).
pub fn build_worker_config(
    vm: &JsValue,
    token: &str,
    egress: &WorkerEgress,
    input: &WorkerConfigInput,
    env: &SlotEnv,
) -> JsObject {
    let test_endpoints = env.get("KIN_WORKER_TEST_ENDPOINTS") == Some("1");
    let transparent = egress.on_egress || egress.local;
    let mut c = JsObject::new();
    c.set("vm_id", vm.get("id").cloned().unwrap_or(JsValue::Null));
    c.set(
        "socket_path",
        match &input.node_paths {
            Some(n) => format!("{}/worker.sock", n.run),
            None => "/run/kin/worker.sock".to_string(),
        },
    );
    c.set(
        "credential_path",
        match &input.node_paths {
            Some(n) => format!("{}/credentials.json", n.claude),
            None => format!(
                "{}/credentials.json",
                slot_claude_dir(vm, &ModeOpts::default(), env)
            ),
        },
    );
    c.set("proxy_url", egress.proxy_url.clone());
    c.set(
        "proxy_required",
        if transparent {
            false
        } else {
            proxy_required_flag(vm)
        },
    );
    c.set("internal_token", token);
    c.set("delivery_mode", "realtime");
    c.set("refresh_skew_seconds", 300.0);
    c.set("request_timeout_seconds", 0.0);
    c.set("first_byte_timeout_seconds", 600.0);
    c.set(
        "idle_timeout_seconds",
        (input.idle_timeout_ms / 1000.0).ceil(),
    );
    c.set("max_request_bytes", input.max_request_bytes);
    c.set("max_response_bytes", MAX_RESPONSE_BYTES);
    c.set("max_event_bytes", MAX_EVENT_BYTES);
    c.set("test_endpoints", test_endpoints);
    c.set("runtime_kind", runtime_kind(vm).as_str());
    c.set("cli_version", input.cli_version.clone());
    if transparent {
        c.set("egress_mode", "transparent");
    }
    if test_endpoints {
        let base = env.trimmed("KIN_ANTHROPIC_BASE_URL");
        let token_url = env.trimmed("KIN_OAUTH_TOKEN_URL");
        if !base.is_empty() {
            c.set("anthropic_base_url", base);
        }
        if !token_url.is_empty() {
            c.set("oauth_token_url", token_url);
        }
    }
    c
}

// ---------------------------------------------------------------------------
// kernel.json

/// Shared-memory profile emitted by the CRAG v2 block.
#[derive(Clone, Debug, PartialEq)]
pub enum ShmBlock {
    /// Any other (or no) profile: nothing is emitted.
    None,
    /// `native_multisession` + `memory_high_mib`.
    NativeMultisession { memory_high_mib: JsValue },
    /// `co_located_256m`.
    CoLocated,
}

/// How the CRAG v2 block rebuilds `telemetry` (rust-kernel-supervisor.mjs:1734-1766).
#[derive(Clone, Debug, PartialEq)]
pub enum TelemetryIdentity {
    /// Telemetry disabled by seed policy, or a custom-erofs node guest: untouched.
    Untouched,
    /// A KVM node guest without a profile: `enabled` only, the kernel probes the identity.
    GuestOwn,
    /// 3-OS profile emitted: drop `dmi_dir`, `enabled: true`, identity from the profile.
    FromProfile(JsObject),
    /// Legacy workstation identity: `enabled`, `dmi_dir: /etc/kin-dmi`, six workstation fields.
    Workstation(JsObject),
}

/// Values only present on a CRAG v2 kernel (`dataplane === 'crag'` and kernel version v2).
#[derive(Clone, Debug, PartialEq)]
pub struct CragV2Block {
    /// `telemetryAuditRetentionDays(routing, projectRoot)`.
    pub audit_retention_days: JsValue,
    /// `requestedCragSessionSlots(target, routing, kernelRouting)` before the min().
    pub requested_session_slots: f64,
    pub prewarm_enabled: bool,
    pub shm: ShmBlock,
    /// `normalizeModeBBuilderProfile(...)`.
    pub mode_b_builder_profile: String,
    /// `supportsModeBAdaptiveBuildersKernel(...)`.
    pub kernel_supports_mode_b_adaptive: bool,
    /// `normalizeModeBMaxBuilders(...)` (`None` = null).
    pub mode_b_max_builders: Option<f64>,
    /// `(wire_profile_readonly_dir, bridge_socket_dir)` when the slot runs a custom OS.
    pub custom_os: Option<(String, String)>,
    /// `Some(listen_vsock_port)` on a custom-erofs KVM slot.
    pub custom_kvm: Option<Option<f64>>,
    pub telemetry_identity: TelemetryIdentity,
    /// True when the target CRAG kernel advertises `crag_native_tui_telemetry_v1` or
    /// `crag_shm_inmem_telemetry_v1`: omit `upload_interval_seconds` from `kernel.json.telemetry`
    /// so native CC (companion PTY or single-PID SHM in-memory) keeps its natural ~10s +
    /// GrowthBook cadence instead of a 600s batch override.
    pub native_tui_telemetry: bool,
}

/// Resolved inputs of `writeKernelConfig`.
#[derive(Clone, Debug, PartialEq)]
pub struct KernelConfigInput {
    pub vm_id: JsValue,
    pub socket_path: String,
    pub credential_path: String,
    pub internal_token: String,
    pub idle_timeout_seconds: f64,
    pub session_idle_ttl_seconds: JsValue,
    pub max_request_bytes: f64,
    pub runtime_kind: String,
    pub test_endpoints: bool,
    pub dataplane: String,
    pub claude_bin: JsValue,
    pub slots_per_worker: f64,
    pub persona_preset: JsValue,
    pub system_layout: JsValue,
    pub cli_version: JsValue,
    pub default_cache_ttl: JsValue,
    pub thinking_display: JsValue,
    pub cc_entrypoint: JsValue,
    pub cch_enabled: bool,
    pub auto_compact_window: JsValue,
    pub model_effort: JsValue,
    /// `buildNativeTelemetry(...)`; `None` on native nodes (and Codex).
    pub telemetry: Option<JsObject>,
    pub crag_v2: Option<CragV2Block>,
    /// `(toPublicSlotMachineProfile(profile), buildTelemetryIdentityFromProfile(profile))`
    /// when `emitMachineProfileToKernel`.
    pub machine_profile: Option<(JsObject, JsObject)>,
    /// `""` = omitted.
    pub timezone: String,
    pub locale: String,
    pub anthropic_base_url: String,
    pub oauth_token_url: String,
}

/// Idle seconds as Node computes them: `Math.ceil(ms / 1000)`.
pub fn idle_seconds(idle_ms: f64) -> f64 {
    (idle_ms / 1000.0).ceil()
}

/// `normalizeAutoCompactWindow` (rust-kernel-supervisor.mjs:105).
pub fn normalize_auto_compact_window(value: &JsValue) -> JsValue {
    let n = match value {
        JsValue::Number(n) => *n,
        JsValue::String(s) => jsjson::js_string_to_number(s),
        JsValue::Bool(b) => f64::from(u8::from(*b)),
        JsValue::Null => 0.0,
        _ => f64::NAN,
    };
    if n.fract() == 0.0 && (100_000.0..=1_000_000.0).contains(&n) {
        JsValue::Number(n)
    } else {
        JsValue::Null
    }
}

/// The kernel.json object, built in Node's exact mutation order.
pub fn build_kernel_config(i: &KernelConfigInput) -> JsObject {
    let mut c = JsObject::new();
    c.set("vm_id", i.vm_id.clone());
    c.set("socket_path", i.socket_path.clone());
    c.set("credential_path", i.credential_path.clone());
    c.set("proxy_url", "");
    c.set("proxy_required", false);
    c.set("internal_token", i.internal_token.clone());
    c.set("delivery_mode", "realtime");
    c.set("refresh_skew_seconds", 300.0);
    c.set("request_timeout_seconds", 0.0);
    c.set("first_byte_timeout_seconds", 600.0);
    c.set("idle_timeout_seconds", i.idle_timeout_seconds);
    c.set(
        "session_idle_ttl_seconds",
        i.session_idle_ttl_seconds.clone(),
    );
    c.set("max_request_bytes", i.max_request_bytes);
    c.set("max_response_bytes", MAX_RESPONSE_BYTES);
    c.set("max_event_bytes", MAX_EVENT_BYTES);
    c.set("runtime_kind", i.runtime_kind.clone());
    c.set("test_endpoints", i.test_endpoints);
    c.set("provider", "local_cli");
    c.set("dataplane", i.dataplane.clone());
    if i.dataplane == "crag" {
        c.set("license_dir", "/run/kin/crag-license");
    }
    c.set("claude_bin", i.claude_bin.clone());
    c.set("slots_per_worker", i.slots_per_worker);
    c.set("persona_preset", i.persona_preset.clone());
    c.set("system_layout", i.system_layout.clone());
    c.set("cli_version", i.cli_version.clone());
    c.set("default_cache_ttl", i.default_cache_ttl.clone());
    c.set("thinking_display", i.thinking_display.clone());
    c.set("cc_entrypoint", i.cc_entrypoint.clone());
    c.set("cch_enabled", i.cch_enabled);
    c.set("auto_compact_window", i.auto_compact_window.clone());
    c.set("model_effort", i.model_effort.clone());
    if let Some(t) = &i.telemetry {
        c.set("telemetry", t.clone());
    }

    if let Some(v2) = &i.crag_v2 {
        if let Some(JsValue::Object(t)) = c.get_mut("telemetry") {
            if v2.native_tui_telemetry {
                t.remove("upload_interval_seconds");
            }
            t.set("audit_retention_days", v2.audit_retention_days.clone());
        }
        // Math.min propagates NaN (f64::min does not).
        let (a, b) = (v2.requested_session_slots, i.slots_per_worker);
        c.set(
            "session_slots",
            if a.is_nan() || b.is_nan() {
                f64::NAN
            } else {
                a.min(b)
            },
        );
        c.set("prewarm_enabled", v2.prewarm_enabled);
        c.set("crag_kernel_version", "v2");
        c.set("runtime_variant", "crag-v2");
        c.set("asset_dir", "/run/kin/crag-native-assets");
        c.set("work_dir", "/run/kin/work");
        c.set("cli_version", "");
        match &v2.shm {
            ShmBlock::NativeMultisession { memory_high_mib } => {
                c.set("shm_profile", NATIVE_MULTISESSION_PROFILE);
                c.set("memory_high_mib", memory_high_mib.clone());
            }
            ShmBlock::CoLocated => c.set("shm_profile", CO_LOCATED_SHM_PROFILE),
            ShmBlock::None => {}
        }
        if v2.mode_b_builder_profile != "auto" || v2.kernel_supports_mode_b_adaptive {
            c.set("mode_b_builder_profile", v2.mode_b_builder_profile.clone());
        }
        if let Some(n) = v2.mode_b_max_builders {
            c.set("mode_b_max_builders", n);
        }
        if let Some((wire, bridge)) = &v2.custom_os {
            c.set("wire_profile_readonly_dir", wire.clone());
            c.set("bridge_socket_dir", bridge.clone());
        }
        if let Some(port) = &v2.custom_kvm {
            c.set("asset_dir", "/run/kin/work/.crag-native-assets");
            c.set("disable_dumpable", true);
            if let Some(p) = port {
                c.set("listen_vsock_port", *p);
            }
        }
        let has_telemetry = matches!(c.get("telemetry"), Some(JsValue::Object(_)));
        if has_telemetry {
            match &v2.telemetry_identity {
                TelemetryIdentity::Untouched => {}
                TelemetryIdentity::GuestOwn => {
                    let mut t = match c.get("telemetry") {
                        Some(JsValue::Object(t)) => t.clone(),
                        _ => JsObject::new(),
                    };
                    t.set("enabled", true);
                    c.set("telemetry", t);
                }
                TelemetryIdentity::FromProfile(identity) => {
                    let base = match c.get("telemetry") {
                        Some(JsValue::Object(t)) => t.clone(),
                        _ => JsObject::new(),
                    };
                    let mut t = JsObject::new();
                    for (k, v) in base.iter() {
                        if k != "dmi_dir" {
                            t.set(k, v.clone());
                        }
                    }
                    t.set("enabled", true);
                    let mut id = JsObject::new();
                    id.set("enabled", true);
                    id.assign(identity);
                    t.set("identity", id);
                    c.set("telemetry", t);
                }
                TelemetryIdentity::Workstation(ws) => {
                    let mut t = match c.get("telemetry") {
                        Some(JsValue::Object(t)) => t.clone(),
                        _ => JsObject::new(),
                    };
                    t.set("enabled", true);
                    t.set("dmi_dir", "/etc/kin-dmi");
                    let mut id = JsObject::new();
                    id.set("enabled", true);
                    for key in [
                        "linux_kernel",
                        "linux_distro_id",
                        "linux_distro_version",
                        "shell",
                        "terminal",
                        "package_managers",
                    ] {
                        // A missing workstation field is `undefined` in Node and dropped by JSON.stringify.
                        if let Some(v) = ws.get(key) {
                            id.set(key, v.clone());
                        }
                    }
                    t.set("identity", id);
                    c.set("telemetry", t);
                }
            }
        }
    }

    if let Some((public_profile, identity)) = &i.machine_profile {
        c.set("machine_profile", public_profile.clone());
        let needs_identity = match c.get("telemetry") {
            Some(JsValue::Object(t)) => !t.get("identity").is_some_and(JsValue::truthy),
            _ => false,
        };
        if needs_identity {
            if let Some(JsValue::Object(t)) = c.get("telemetry") {
                let mut t = t.clone();
                t.set("identity", identity.clone());
                c.set("telemetry", t);
            }
        }
    }

    if !i.timezone.is_empty() {
        c.set("timezone", i.timezone.clone());
    }
    if !i.locale.is_empty() {
        c.set("locale", i.locale.clone());
    }
    if i.test_endpoints {
        if !i.anthropic_base_url.is_empty() {
            c.set("anthropic_base_url", i.anthropic_base_url.clone());
        }
        if !i.oauth_token_url.is_empty() {
            c.set("oauth_token_url", i.oauth_token_url.clone());
        }
    }
    c
}

/// `sessionPolicyChanged` of writeKernelConfig's result (when the file changed).
pub fn session_policy_changed(previous: &JsObject, config: &JsObject) -> bool {
    let undef_or = |o: &JsObject, k: &str| o.get(k).cloned();
    let s = |o: &JsObject, k: &str, d: &str| match o.get(k) {
        Some(v) if v.truthy() => v.clone(),
        _ => JsValue::from(d),
    };
    let nn = |o: &JsObject, k: &str| match o.get(k) {
        None | Some(JsValue::Null) => JsValue::Null,
        Some(v) => v.clone(),
    };
    config.get("runtime_variant") == Some(&JsValue::from("crag-v2"))
        && (undef_or(previous, "session_slots") != undef_or(config, "session_slots")
            || undef_or(previous, "prewarm_enabled") != undef_or(config, "prewarm_enabled")
            || s(previous, "shm_profile", "") != s(config, "shm_profile", "")
            || s(previous, "mode_b_builder_profile", "auto")
                != s(config, "mode_b_builder_profile", "auto")
            || nn(previous, "mode_b_max_builders") != nn(config, "mode_b_max_builders"))
}

/// `socket_path` / `credential_path` of kernel.json (lines 1610-1617).
pub fn kernel_paths(
    vm: &JsValue,
    node_paths: Option<&NodePaths>,
    claude_dir: &str,
) -> (String, String) {
    match node_paths {
        Some(n) => (
            format!("{}/kernel.sock", n.run),
            format!("{}/credentials.json", n.claude),
        ),
        None => (
            if runtime_kind(vm) == RuntimeKind::Kvm {
                "/run/kin-guest/kernel.sock"
            } else {
                "/run/kin/kernel.sock"
            }
            .to_string(),
            format!("{claude_dir}/credentials.json"),
        ),
    }
}

// ---------------------------------------------------------------------------
// File operations

/// Privilege context of the control plane (`process.getuid() === 0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Privilege {
    pub root: bool,
    pub gid: u32,
}

impl Privilege {
    pub fn current() -> Self {
        Self {
            root: crate::util::running_as_root(),
            gid: crate::util::current_gid(),
        }
    }

    pub fn dir_mode(&self) -> u32 {
        if self.root { 0o700 } else { 0o2770 }
    }

    pub fn file_mode(&self) -> u32 {
        if self.root { 0o600 } else { 0o640 }
    }
}

fn chown_opt(path: &str, ids: (Option<u32>, Option<u32>)) -> std::io::Result<()> {
    std::os::unix::fs::chown(path, ids.0, ids.1)
}

/// `replaceSlotOwnedFile(filePath, body, vm)`.
pub fn replace_slot_owned_file(
    path: &str,
    body: &str,
    owner: FileOwner,
    clock: &dyn Clock,
) -> std::io::Result<()> {
    let tmp = format!("{path}.{}.{}.tmp", std::process::id(), clock.now_ms());
    let res = (|| {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(body.as_bytes())?;
        drop(f);
        let _ = chown_opt(&tmp, owner.chown_ids());
        fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

/// `chownSlotRuntimeFile(filePath, vm)` — only when the owner differs; best effort.
pub fn chown_slot_runtime_file(path: &str, owner: FileOwner) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let (uid, gid) = owner.chown_ids();
    let Ok(st) = fs::metadata(path) else {
        return false;
    };
    if Some(st.uid()) == uid && Some(st.gid()) == gid {
        return false;
    }
    chown_opt(path, (uid, gid)).is_ok()
}

/// `writeKernelJsonAtomically` (also the worker.json rule): write when the bytes differ.
pub fn write_config_if_changed(
    path: &str,
    body: &str,
    owner: FileOwner,
    clock: &dyn Clock,
) -> std::io::Result<bool> {
    if fs::read_to_string(path).is_ok_and(|cur| cur == body) {
        chown_slot_runtime_file(path, owner);
        return Ok(false);
    }
    replace_slot_owned_file(path, body, owner, clock)?;
    Ok(true)
}

fn chmod_quiet(path: &str, mode: u32) {
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
}

/// `mkdirSync(runDir, { recursive, mode }) + chmod + chown` (both writers).
pub fn ensure_run_dir(
    run_dir: &str,
    owner: FileOwner,
    privilege: Privilege,
) -> std::io::Result<()> {
    let mode = privilege.dir_mode();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(mode)
        .create(run_dir)?;
    fs::set_permissions(run_dir, fs::Permissions::from_mode(mode))?;
    let ids = if privilege.root {
        owner.chown_ids()
    } else {
        (None, Some(privilege.gid))
    };
    let _ = chown_opt(run_dir, ids);
    Ok(())
}

/// Read `internal.token` (trimmed) or mint `randomBytes(32).hex` (writeWorkerFiles).
pub fn read_or_mint_token(token_path: &str) -> std::io::Result<String> {
    let existing = fs::read_to_string(token_path)
        .map(|s| jsjson::js_trim(&s).to_string())
        .unwrap_or_default();
    if !existing.is_empty() {
        return Ok(existing);
    }
    random_hex(32)
}

/// Results of one `writeWorkerFiles` run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WrittenRunFiles {
    pub run_dir: String,
    pub token: String,
    pub worker_changed: bool,
    pub kernel_changed: bool,
}

/// Write token + worker.json + kernel.json the way `writeWorkerFiles` does,
/// given already-built configs (`kernel` must carry the same token).
#[allow(clippy::too_many_arguments)]
pub fn write_run_files(
    run_dir: &str,
    token: &str,
    worker: &JsObject,
    kernel: &JsObject,
    owner: FileOwner,
    privilege: Privilege,
    clock: &dyn Clock,
) -> std::io::Result<WrittenRunFiles> {
    ensure_run_dir(run_dir, owner, privilege)?;
    let token_path = crate::jscompat_local::path::join(&[run_dir, "internal.token"]);
    let worker_path = crate::jscompat_local::path::join(&[run_dir, "worker.json"]);
    let kernel_path = crate::jscompat_local::path::join(&[run_dir, "kernel.json"]);
    let file_mode = privilege.file_mode();
    replace_slot_owned_file(&token_path, &format!("{token}\n"), owner, clock)?;
    chmod_quiet(&token_path, file_mode);
    let worker_changed = write_config_if_changed(&worker_path, &config_text(worker), owner, clock)?;
    chmod_quiet(&worker_path, file_mode);
    // writeKernelConfig: same dir handling, then the token again (same bytes).
    ensure_run_dir(run_dir, owner, privilege)?;
    replace_slot_owned_file(&token_path, &format!("{token}\n"), owner, clock)?;
    let kernel_changed = write_config_if_changed(&kernel_path, &config_text(kernel), owner, clock)?;
    chmod_quiet(&kernel_path, file_mode);
    chmod_quiet(&token_path, 0o600);
    chmod_quiet(&worker_path, file_mode);
    chmod_quiet(&kernel_path, file_mode);
    Ok(WrittenRunFiles {
        run_dir: run_dir.to_string(),
        token: token.to_string(),
        worker_changed,
        kernel_changed,
    })
}

#[cfg(test)]
mod stage3_telemetry_cadence_tests {
    use super::*;
    use crate::kernel_config::{
        CAP_CRAG_NATIVE_TUI_TELEMETRY_V1, CAP_CRAG_SHM_INMEM_TELEMETRY_V1, build_native_telemetry,
        resolve_crag_native_tui_telemetry_capability, supports_crag_native_tui_telemetry_kernel,
    };

    fn sample_kernel_input(native_tui_telemetry: bool) -> KernelConfigInput {
        let vm = JsValue::Object(JsObject::new().with("id", "vm-1"));
        let telemetry = build_native_telemetry(&vm, None);
        let mut ws = JsObject::new();
        ws.set("linux_kernel", "6.8.0-51-generic");
        ws.set("linux_distro_id", "ubuntu");
        ws.set("linux_distro_version", "24.04");
        ws.set("shell", "/bin/bash");
        ws.set("terminal", "xterm-256color");
        ws.set("package_managers", JsValue::Array(vec![]));

        KernelConfigInput {
            vm_id: JsValue::from("vm-1"),
            socket_path: "/run/kin/kernel.sock".to_string(),
            credential_path: "/home/user/.claude/credentials.json".to_string(),
            internal_token: "tok-1".to_string(),
            idle_timeout_seconds: 300.0,
            session_idle_ttl_seconds: JsValue::from(crate::kernel_config::SESSION_IDLE_TTL_DEFAULT),
            max_request_bytes: 16_777_216.0,
            runtime_kind: "docker".to_string(),
            test_endpoints: false,
            dataplane: "crag".to_string(),
            claude_bin: JsValue::from("claude"),
            slots_per_worker: 2.0,
            persona_preset: JsValue::from("official_full"),
            system_layout: JsValue::from("default"),
            cli_version: JsValue::from("2.1.337"),
            default_cache_ttl: JsValue::from("1h"),
            thinking_display: JsValue::from("updates"),
            cc_entrypoint: JsValue::from("cli"),
            cch_enabled: true,
            auto_compact_window: JsValue::Null,
            model_effort: JsValue::Object(JsObject::new()),
            telemetry: Some(telemetry),
            crag_v2: Some(CragV2Block {
                audit_retention_days: JsValue::from(7.0),
                requested_session_slots: 2.0,
                prewarm_enabled: false,
                shm: ShmBlock::None,
                mode_b_builder_profile: "auto".to_string(),
                kernel_supports_mode_b_adaptive: false,
                mode_b_max_builders: None,
                custom_os: None,
                custom_kvm: None,
                telemetry_identity: TelemetryIdentity::Workstation(ws),
                native_tui_telemetry,
            }),
            machine_profile: None,
            timezone: String::new(),
            locale: String::new(),
            anthropic_base_url: String::new(),
            oauth_token_url: String::new(),
        }
    }

    #[test]
    fn native_tui_telemetry_capability_omits_600s_override_without_breaking_legacy_crag() {
        let caps_with = JsValue::Array(vec![
            JsValue::from("prompt_spec_v1"),
            JsValue::from(CAP_CRAG_NATIVE_TUI_TELEMETRY_V1),
        ]);
        let caps_without = JsValue::Array(vec![JsValue::from("prompt_spec_v1")]);
        assert!(supports_crag_native_tui_telemetry_kernel(
            None,
            Some(&caps_with)
        ));
        assert!(!supports_crag_native_tui_telemetry_kernel(
            None,
            Some(&caps_without)
        ));

        // Companion PTY native TUI telemetry kernel omits forced 600s `upload_interval_seconds`
        // while keeping `audit_retention_days`, `enabled`, `proxy_url`, and `identity` intact.
        let cfg_native = build_kernel_config(&sample_kernel_input(true));
        let tel_native = cfg_native
            .get("telemetry")
            .and_then(JsValue::as_object)
            .expect("telemetry object present");
        assert!(
            tel_native.get("upload_interval_seconds").is_none(),
            "native_tui_telemetry kernel must not force 600s upload_interval_seconds override"
        );
        assert_eq!(
            tel_native.get("audit_retention_days"),
            Some(&JsValue::from(7.0))
        );
        assert_eq!(tel_native.get("enabled"), Some(&JsValue::Bool(true)));
        assert!(tel_native.get("identity").is_some());

        // Legacy CRAG v2 kernel retains exact 600s `upload_interval_seconds`.
        let cfg_legacy = build_kernel_config(&sample_kernel_input(false));
        let tel_legacy = cfg_legacy
            .get("telemetry")
            .and_then(JsValue::as_object)
            .expect("telemetry object present");
        assert_eq!(
            tel_legacy.get("upload_interval_seconds"),
            Some(&JsValue::from(600.0))
        );
        assert_eq!(
            tel_legacy.get("audit_retention_days"),
            Some(&JsValue::from(7.0))
        );

        // Newer manifest without `crag_native_tui_telemetry_v1` MUST NOT be overridden by stale
        // persisted capabilities on the target VM record!
        let mut stale_worker = JsObject::new();
        stale_worker.set("capabilities", caps_with.clone());
        let target_with_stale = JsValue::Object(
            JsObject::new()
                .with("capabilities", JsValue::Null)
                .with("worker_status", JsValue::Object(stale_worker)),
        );
        let newer_manifest = JsObject::new().with("capabilities", caps_without.clone());
        assert!(
            !resolve_crag_native_tui_telemetry_capability(
                Some(&newer_manifest),
                None,
                &target_with_stale,
            ),
            "authoritative manifest must not be overridden by stale persisted capabilities"
        );

        // Without manifest, `null` / non-array / empty `capabilities` MUST be skipped to reach
        // `worker_status.capabilities` or `runtime.capabilities`.
        assert!(
            resolve_crag_native_tui_telemetry_capability(None, None, &target_with_stale),
            "null top-level capabilities must fall through to worker_status.capabilities"
        );
        let mut runtime_obj = JsObject::new();
        runtime_obj.set("capabilities", caps_with);
        let target_empty_then_runtime = JsValue::Object(
            JsObject::new()
                .with("capabilities", JsValue::Array(vec![]))
                .with(
                    "worker_status",
                    JsValue::Object(JsObject::new().with("capabilities", "bad-non-array")),
                )
                .with("runtime", JsValue::Object(runtime_obj)),
        );
        assert!(
            resolve_crag_native_tui_telemetry_capability(None, None, &target_empty_then_runtime),
            "empty array and non-array capabilities must fall through to runtime.capabilities"
        );
    }

    #[test]
    fn shm_inmem_telemetry_capability_matches_native_tui_cadence_and_precedence() {
        let caps_shm = JsValue::Array(vec![
            JsValue::from("prompt_spec_v1"),
            JsValue::from(CAP_CRAG_SHM_INMEM_TELEMETRY_V1),
        ]);
        let caps_legacy = JsValue::Array(vec![JsValue::from("prompt_spec_v1")]);
        let manifest_shm = JsObject::new().with("capabilities", caps_shm.clone());
        let manifest_legacy = JsObject::new().with("capabilities", caps_legacy);

        assert!(supports_crag_native_tui_telemetry_kernel(
            None,
            Some(&caps_shm)
        ));
        assert!(supports_crag_native_tui_telemetry_kernel(
            Some(&manifest_shm),
            None
        ));

        let mut worker_shm = JsObject::new();
        worker_shm.set("capabilities", caps_shm.clone());
        let target_shm = JsValue::Object(
            JsObject::new()
                .with("capabilities", JsValue::Null)
                .with("worker_status", JsValue::Object(worker_shm)),
        );

        assert!(resolve_crag_native_tui_telemetry_capability(
            Some(&manifest_shm),
            None,
            &JsValue::Object(JsObject::new()),
        ));
        assert!(resolve_crag_native_tui_telemetry_capability(
            None,
            Some(&caps_shm),
            &JsValue::Object(JsObject::new()),
        ));
        assert!(resolve_crag_native_tui_telemetry_capability(
            None,
            None,
            &target_shm,
        ));
        assert!(
            !resolve_crag_native_tui_telemetry_capability(
                Some(&manifest_legacy),
                None,
                &target_shm,
            ),
            "authoritative manifest without shm_inmem/native_tui must override stale worker_status"
        );

        let cfg = build_kernel_config(&sample_kernel_input(
            resolve_crag_native_tui_telemetry_capability(Some(&manifest_shm), None, &target_shm),
        ));
        let tel = cfg
            .get("telemetry")
            .and_then(JsValue::as_object)
            .expect("telemetry object present");
        assert!(
            tel.get("upload_interval_seconds").is_none(),
            "crag_shm_inmem_telemetry_v1 kernel must omit 600s upload_interval_seconds override"
        );
        assert_eq!(tel.get("audit_retention_days"), Some(&JsValue::from(7.0)));
    }
}
