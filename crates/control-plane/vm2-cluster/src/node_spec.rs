//! Pure container specs of node slots (`cluster/remote-slot.mjs`): the slot container body
//! (`slotContainerBody` Docker / `kvmSlotContainerBody`), the per-slot SOCKS exit helper
//! (`remoteEgressContainer`, `slotEgressNames`), the iptables script, the network IPAM, the
//! "is the existing container still right" checks, and `applyRuntime`.
//!
//! Everything here is a function of its inputs; the boot path ([`crate::node_boot`]) feeds it.
//! Golden: `node_spec.json` (Node's own functions on synthetic slots).

use serde_json::{Map, Value, json};
use sha1::Digest as _;
use sha2::Sha256;
use vm2_slot::capacity::{memory_mib, slot_creation_limits, slot_docker_cpus, slot_memory};
use vm2_slot::engine::{
    CragOpts, is_headless_bridge_slot, resolve_crag_kernel_version, resolve_kernel_dataplane,
    uses_kernel_cpu_limit,
};
use vm2_slot::env::SlotEnv;
use vm2_slot::jscompat_local::json::{JsValue, js_number_to_string};
use vm2_slot::kind::{
    DEFAULT_SLOT_USER, KVM_MODE_CUSTOM_EROFS, ModeOpts, guest_safe_locale, is_codex_vm,
    is_crag_debian13_kernel, is_custom_kvm_mode, is_custom_os_slot, is_kvm_runtime, runtime_kind,
    slot_claude_dir, slot_guest_uid_gid, slot_home, slot_user,
};
use vm2_slot::naming::{PortPair, container_name, display_name, ports_for_proxy};
use vm2_slot::spec::{
    CUSTOM_OS_ASSETS_GUEST_DIR, CUSTOM_OS_BRIDGE_TMPFS_DIR, CUSTOM_OS_BRIDGE_TMPFS_OPTS,
    CUSTOM_OS_EROFS_FILENAME, CUSTOM_OS_STORE_GUEST_DIR, DEFAULT_KVM_AGENT_VSOCK_PORT,
    DEFAULT_KVM_STORE_MODE, DEFAULT_KVM_VSOCK_PORT, DOCKER_HOME_TMPFS_OPTS, KERNEL_CPU_SCRIPT,
    KVM_CAPS, SeccompProfile, kvm_machine_fields,
};

use crate::crag_publish::cluster_subscription_binds;
use crate::js::{to_js, to_serde};
use crate::placement::parse_memory_bytes;
use crate::ssh::session::shell_quote;

pub const SLOT_LAYOUT: &str = "3";
pub const LIVE_BIN: &str = "/opt/kin-live";
pub const LIVE_BIN_GUEST: &str = "/opt/kin-guest/opt/kin-live";
pub const REMOTE_KERNEL_ENTRY: &str = "/opt/kin-live/kin-kernel";
pub const REMOTE_CRAG_ENTRY: &str = "/opt/kin-live/crag-kernel";
pub const CODEX_SLOT_ROLE: &str = "codex";
pub const KVM_MEMORY_OVERHEAD: f64 = 512.0 * 1024.0 * 1024.0;
pub const EGRESS_NOFILE: u64 = 1_048_576;
pub const CUSTOM_OS_KERNEL_FILENAME: &str = "vmlinuz";
pub const CUSTOM_OS_INITRD_FILENAME: &str = "initrd.img";
pub const MANAGED_SETTINGS_D_REL: &str = "etc/claude-code/managed-settings.d";
pub const OPTIONAL_REGULAR_ETC_FILES: [&str; 3] = ["os-release", "localtime", "timezone"];

fn trim_str(v: Option<&JsValue>) -> String {
    match v {
        Some(JsValue::String(s)) => vm2_slot::jscompat_local::json::js_trim(s).to_string(),
        Some(v) if v.truthy() => {
            vm2_slot::jscompat_local::json::js_trim(&v.to_js_string()).to_string()
        }
        _ => String::new(),
    }
}

fn s(vm: &JsValue, k: &str) -> String {
    vm.get(k).map(JsValue::to_js_string).unwrap_or_default()
}

// ---- small predicates ---------------------------------------------------------------------------

/// `vmNodeId(vm)` present and Linux (macOS nodes are not supported, S10-05).
fn has_node(vm: &JsValue) -> bool {
    vm.get("node_id").is_some_and(JsValue::truthy)
}

/// `clusterDockerClaude(vm)`.
pub fn cluster_docker_claude(vm: &JsValue) -> bool {
    !is_codex_vm(vm) && !is_kvm_runtime(vm) && has_node(vm)
}

/// `isV4CustomOsRemoteSlot(vm, { runtimeMode, capabilities, headlessBridge })`.
pub fn is_v4_custom_os_remote_slot(
    vm: &JsValue,
    mode: &ModeOpts,
    caps: Option<&JsValue>,
    headless_bridge: Option<bool>,
    env: &SlotEnv,
) -> bool {
    if !is_custom_os_slot(vm, mode, env) {
        return false;
    }
    if headless_bridge == Some(false) {
        return false;
    }
    let opts = CragOpts {
        present: true,
        capabilities: caps,
        headless_bridge: headless_bridge == Some(true),
        shm_profile: None,
    };
    if is_headless_bridge_slot(Some(vm), &opts) {
        return true;
    }
    let explicit_caps = matches!(caps, Some(JsValue::Array(a)) if !a.is_empty());
    is_crag_debian13_kernel(&s(vm, "kernel")) && !explicit_caps
}

fn crag_v2(vm: &JsValue, routing: &JsValue) -> bool {
    resolve_kernel_dataplane(vm, routing) == Some("crag")
        && resolve_crag_kernel_version(vm, routing) == Some("v2")
}

/// `kernelCpuCommand(argv)`.
pub fn kernel_cpu_command(argv: &[String]) -> Vec<String> {
    let mut out = vec![
        "/bin/sh".to_string(),
        "-c".into(),
        KERNEL_CPU_SCRIPT.into(),
        "kin-kernel-cpu".into(),
    ];
    out.extend(argv.iter().cloned());
    out
}

/// `kernelCpuCommandMatches(argv, executable)`.
pub fn kernel_cpu_command_matches(argv: &[Value], executable: &str) -> bool {
    argv.first().and_then(Value::as_str) == Some("/bin/sh")
        && argv.get(1).and_then(Value::as_str) == Some("-c")
        && argv
            .get(2)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        && argv.get(3).and_then(Value::as_str) == Some("kin-kernel-cpu")
        && argv.get(4).and_then(Value::as_str) == Some(executable)
}

/// `clusterCragContainerReady(info, { v4CustomOs })`.
pub fn cluster_crag_container_ready(info: &Value, v4_custom_os: bool) -> bool {
    let cmd = info.pointer("/Config/Cmd").and_then(Value::as_array);
    if cmd.and_then(|c| c.first()).and_then(Value::as_str) != Some(REMOTE_CRAG_ENTRY) {
        return false;
    }
    if info.pointer("/HostConfig/Init") != Some(&Value::Bool(true)) {
        return false;
    }
    let opts: Vec<String> = info
        .pointer("/HostConfig/SecurityOpt")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(js_text).collect())
        .unwrap_or_default();
    if v4_custom_os {
        let legacy = opts
            .iter()
            .any(|o| o.starts_with("seccomp=") || o.starts_with("apparmor="));
        return opts.iter().any(|o| o == "no-new-privileges") && !legacy;
    }
    opts.iter().any(|o| o.starts_with("seccomp="))
        && opts.iter().any(|o| o == "apparmor=unconfined")
}

fn js_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => vm2_slot::json_bridge::from_serde(other).to_js_string(),
    }
}

/// `clusterDockerCommandReady(vm, info, routing, options)`.
pub fn cluster_docker_command_ready(
    vm: &JsValue,
    info: &Value,
    routing: &JsValue,
    env: &SlotEnv,
) -> bool {
    if !cluster_docker_claude(vm) {
        return true;
    }
    if crag_v2(vm, routing) {
        let v4 = is_v4_custom_os_remote_slot(vm, &ModeOpts::default(), None, None, env);
        return cluster_crag_container_ready(info, v4);
    }
    let cmd: Vec<Value> = info
        .pointer("/Config/Cmd")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    cmd.first().and_then(Value::as_str) == Some(REMOTE_KERNEL_ENTRY)
        || kernel_cpu_command_matches(&cmd, REMOTE_KERNEL_ENTRY)
}

fn label<'a>(info: &'a Value, k: &str) -> Option<&'a str> {
    info.pointer("/Config/Labels")
        .and_then(|l| l.get(k))
        .and_then(Value::as_str)
}

/// `runtimeLabelOf(info)`.
pub fn runtime_label_of(info: &Value) -> String {
    label(info, "kin.vm.runtime")
        .filter(|s| !s.is_empty())
        .unwrap_or("docker")
        .to_string()
}

/// `codexRoleMatches(info, vm)`.
pub fn codex_role_matches(info: &Value, vm: &JsValue) -> bool {
    if is_kvm_runtime(vm) || runtime_label_of(info) == "kvm" {
        return true;
    }
    let role = label(info, "kin.vm.role").unwrap_or("");
    if is_codex_vm(vm) {
        role == CODEX_SLOT_ROLE
    } else {
        role != CODEX_SLOT_ROLE
    }
}

/// `remoteSlotRestartPolicy(vm, routing)`.
pub fn remote_slot_restart_policy(vm: &JsValue, routing: &JsValue) -> &'static str {
    if resolve_kernel_dataplane(vm, routing) == Some("crag") {
        "no"
    } else {
        "unless-stopped"
    }
}

// ---- computer binds (slot-computer-files.mjs) ----------------------------------------------------

const COMPUTER_MOUNTS: [(&str, &str); 3] = [
    ("/etc/kin-computer", "etc/kin-computer"),
    ("/etc/kin-dmi", "dmi/id"),
    ("/etc/kin-hardware", "hardware"),
];

/// `clusterComputerBinds(remoteDir)`.
pub fn cluster_computer_binds(remote_dir: &str) -> Vec<String> {
    COMPUTER_MOUNTS
        .iter()
        .map(|(guest, rel)| format!("{remote_dir}/computer/{rel}:{guest}:ro"))
        .collect()
}

/// `clusterManagedSettingsBind(remoteDir)`.
pub fn cluster_managed_settings_bind(remote_dir: &str) -> String {
    // Spelled with concat!: editors on the dev Mac rewrite this Linux path (CONVENTIONS).
    format!(
        "{remote_dir}/computer/{MANAGED_SETTINGS_D_REL}:{}:ro",
        concat!("/etc", "/claude-code", "/managed-settings.d")
    )
}

/// `clusterRuntimeEtcBinds(remoteDir)`.
pub fn cluster_runtime_etc_binds(remote_dir: &str) -> Vec<String> {
    vec![
        format!("{remote_dir}/computer/runtime-etc/passwd:/etc/passwd:ro"),
        format!("{remote_dir}/computer/runtime-etc/group:/etc/group:ro"),
    ]
}

/// `clusterRegularEtcBinds(remoteDir, names)`.
pub fn cluster_regular_etc_binds(remote_dir: &str, names: &[String]) -> Vec<String> {
    names
        .iter()
        .filter(|n| OPTIONAL_REGULAR_ETC_FILES.contains(&n.as_str()))
        .map(|n| format!("{remote_dir}/computer/etc/{n}:/etc/{n}:ro"))
        .collect()
}

/// `hasClusterComputerBinds(container, remoteDir)`.
pub fn has_cluster_computer_binds(info: &Value, remote_dir: &str) -> bool {
    let binds: Vec<String> = info
        .pointer("/HostConfig/Binds")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(js_text).collect())
        .unwrap_or_default();
    if !remote_dir.is_empty() {
        return cluster_computer_binds(remote_dir)
            .iter()
            .all(|b| binds.contains(b));
    }
    COMPUTER_MOUNTS.iter().all(|(guest, rel)| {
        binds
            .iter()
            .any(|b| b.ends_with(&format!("/computer/{rel}:{guest}:ro")))
    })
}

/// `hasClusterSubscriptionBinds(container, remoteDir)` on an inspect document.
pub fn has_cluster_subscription_binds_info(info: &Value, remote_dir: &str) -> bool {
    let binds: Vec<String> = info
        .pointer("/HostConfig/Binds")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(js_text).collect())
        .unwrap_or_default();
    crate::crag_publish::has_cluster_subscription_binds(&binds, remote_dir)
}

// ---- container bodies ---------------------------------------------------------------------------

/// `resolveRemoteSharedStoreDir({ sharedStoreDir, remoteRoot, env })`.
pub fn resolve_remote_shared_store_dir(
    shared_store_dir: &str,
    remote_root: &str,
    env_remote_store: &str,
) -> String {
    let explicit = shared_store_dir.trim();
    if !explicit.is_empty() {
        return explicit.to_string();
    }
    let e = env_remote_store.trim();
    if !e.is_empty() {
        return e.to_string();
    }
    let clean = remote_root.trim_end_matches('/');
    if clean.is_empty() {
        String::new()
    } else {
        format!("{clean}/store")
    }
}

/// `slotContainerBody(vm, opts)` options.
#[derive(Clone, Debug, Default)]
pub struct BodyOpts {
    pub image: String,
    pub network: String,
    pub ip: String,
    pub remote_dir: String,
    pub user: String,
    pub routing: JsValue,
    pub accel: String,
    pub subscription: bool,
    pub computer: bool,
    pub managed_settings: bool,
    /// `runtimeEtc`: `Some(true)` / `Some(false)` / `None` (derive).
    pub runtime_etc: Option<bool>,
    pub regular_etc_names: Vec<String>,
    pub shared_store_dir: String,
    pub os_assets_dir: String,
    /// `KIN_REMOTE_SHARED_STORE_DIR`, `KIN_REMOTE_CRAG_DEBIAN13_OS_DIR`, `KIN_KVM_STORE_MODE`,
    /// `KIN_KVM_STORE_BLK_IMAGE` (process env of the control plane).
    pub env_remote_store: String,
    pub env_remote_os_dir: String,
    pub env_store_mode: String,
    pub env_store_blk: String,
    /// A cluster patch 4: the persona MAC of a slot with a computer identity
    /// (`localComputerMac`, `vms/<id>/kvm/fingerprint/system/hardware/mac`); empty = none.
    pub mac: String,
    /// A cluster patch 4: the computer hostname (`localComputerHostname`,
    /// `.../system/etc/hostname`); empty = none.
    pub computer_hostname: String,
}

// ---- A cluster patch 4 (1.5.140 cluster-docker-mac + hostname; the downstream fork 8ea2ba1) ---------------
//
// A node Docker slot with a computer identity gets the same persona MAC and hostname as a local
// Docker slot (`computerDockerArgs`: `--mac-address` + the bound etc/hostname). Without it, moving a
// slot onto a node changes its MAC (every recreate rolls a new random one) and renames the machine
// to the telemetry persona's hostname. Both only change the body of a container being (re)created.
//
// Switches (vm2d default OFF so the main deployment production is unchanged; A sets them to 1):
//   VM2API_CLUSTER_DOCKER_PERSONA_MAC         persona MAC on the node Docker slot's network endpoint
//   VM2API_CLUSTER_DOCKER_COMPUTER_HOSTNAME   computer hostname instead of `vm.fingerprint.hostname`
// On values: 1 / true / on / yes (case-insensitive, trimmed); anything else = off.

fn a_switch_on(env: &SlotEnv, key: &str) -> bool {
    let v = env.trimmed(key).to_ascii_lowercase();
    matches!(v.as_str(), "1" | "true" | "on" | "yes")
}

/// `clusterDockerPersonaMacEnabled()` (vm2d default off).
pub fn cluster_docker_persona_mac_enabled(env: &SlotEnv) -> bool {
    a_switch_on(env, "VM2API_CLUSTER_DOCKER_PERSONA_MAC")
}

/// `clusterDockerComputerHostnameEnabled()` (vm2d default off).
pub fn cluster_docker_computer_hostname_enabled(env: &SlotEnv) -> bool {
    a_switch_on(env, "VM2API_CLUSTER_DOCKER_COMPUTER_HOSTNAME")
}

/// slot-computer-files.mjs `MAX_FILE_BYTES` (`regularFile`: `st.size <= 64 * 1024`).
const COMPUTER_FILE_MAX_BYTES: u64 = 64 * 1024;

/// `regularFile(file)` (lstat: a regular file, not a link, at most 64 KiB) then
/// `fs.readFileSync(file, 'utf8').trim()`: invalid UTF-8 becomes U+FFFD and the trim is JS's
/// (`String.prototype.trim`: strips U+FEFF, keeps U+0085), not Rust's `str::trim`.
fn read_regular_small(p: &std::path::Path) -> Option<String> {
    let m = std::fs::symlink_metadata(p).ok()?;
    if !m.is_file() || m.len() > COMPUTER_FILE_MAX_BYTES {
        return None;
    }
    let bytes = std::fs::read(p).ok()?;
    Some(vm2_slot::jscompat_local::json::js_trim(&String::from_utf8_lossy(&bytes)).to_string())
}

/// `localComputerMac(projectRoot, vm)`: `<fingerprint>/system/hardware/mac`, a regular file (not a
/// link), `xx:xx:xx:xx:xx:xx`, lower-cased; `""` when missing or invalid.
pub fn local_computer_mac(fingerprint_dir: &std::path::Path) -> String {
    let Some(raw) =
        read_regular_small(&fingerprint_dir.join("system").join("hardware").join("mac"))
    else {
        return String::new();
    };
    // JS `toLowerCase()` only matters for A-F here: no other character lowercases into [0-9a-f:].
    let mac = raw.to_ascii_lowercase();
    let ok = mac.len() == 17
        && mac.split(':').count() == 6
        && mac
            .split(':')
            .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit()));
    if ok { mac } else { String::new() }
}

/// `localComputerHostname(projectRoot, vm)`: `<fingerprint>/system/etc/hostname`, a regular file,
/// an RFC 1123 label (`^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$`); `""` when missing or invalid.
pub fn local_computer_hostname(fingerprint_dir: &std::path::Path) -> String {
    let Some(raw) =
        read_regular_small(&fingerprint_dir.join("system").join("etc").join("hostname"))
    else {
        return String::new();
    };
    let name = raw.as_str();
    let b = name.as_bytes();
    let edge = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    let ok = !b.is_empty()
        && b.len() <= 63
        && edge(b[0])
        && edge(b[b.len() - 1])
        && b.iter().all(|&c| edge(c) || c == b'-');
    if ok { name.to_string() } else { String::new() }
}

fn shared_endpoint_config(body: &mut Map<String, Value>, network: &str, ip: &str, mac: &str) {
    if ip.is_empty() && mac.is_empty() {
        return;
    }
    let mut endpoint = Map::new();
    if !ip.is_empty() {
        endpoint.insert("IPAMConfig".into(), json!({"IPv4Address": ip}));
    }
    // A cluster patch 4: Engine API >= 1.44 takes the address per endpoint (Config.MacAddress is ignored).
    if !mac.is_empty() {
        endpoint.insert("MacAddress".into(), json!(mac));
    }
    body.insert(
        "NetworkingConfig".into(),
        json!({"EndpointsConfig": {network: Value::Object(endpoint)}}),
    );
}

/// `slotContainerBody(vm, opts)` (KVM → `kvmSlotContainerBody`).
pub fn slot_container_body(vm: &JsValue, o: &BodyOpts, env: &SlotEnv) -> Value {
    if is_kvm_runtime(vm) {
        return kvm_slot_container_body(vm, o, env);
    }
    let id = s(vm, "id");
    let slot_name = display_name(&id);
    let limits = slot_creation_limits(vm, &o.routing, &CragOpts::none(), env);
    let mem = parse_memory_bytes(&limits.memory);
    let cpus = slot_docker_cpus(vm).unwrap_or(0.0);
    let codex = is_codex_vm(vm);
    let crag = !codex && crag_v2(vm, &o.routing);
    let v4 = crag && is_v4_custom_os_remote_slot(vm, &ModeOpts::default(), None, None, env);
    let entry = if crag {
        REMOTE_CRAG_ENTRY
    } else {
        REMOTE_KERNEL_ENTRY
    };
    let argv: Vec<String> = vec![
        entry.into(),
        "--gateway-worker".into(),
        "--config".into(),
        "/run/kin/kernel.json".into(),
    ];
    let mode = ModeOpts::default();
    let user_name = slot_user(vm, &mode, env);
    let user_home = slot_home(vm, &mode, env);
    let claude_dir = slot_claude_dir(vm, &mode, env);
    let custom_user = user_name != DEFAULT_SLOT_USER;
    let bind_runtime_etc =
        o.runtime_etc == Some(true) || (o.runtime_etc != Some(false) && o.computer && custom_user);
    let rd = &o.remote_dir;
    let mut custom_os_binds = Vec::new();
    if v4 {
        let store = resolve_remote_shared_store_dir(&o.shared_store_dir, "", &o.env_remote_store);
        if !store.is_empty() {
            custom_os_binds.push(format!("{store}:{CUSTOM_OS_STORE_GUEST_DIR}:ro"));
        }
        if o.managed_settings {
            custom_os_binds.push(cluster_managed_settings_bind(rd));
        }
    }
    let mut tmpfs = Map::new();
    tmpfs.insert("/tmp".into(), json!("rw,noexec,nosuid,size=32m"));
    if v4 {
        tmpfs.insert(
            CUSTOM_OS_BRIDGE_TMPFS_DIR.into(),
            json!(CUSTOM_OS_BRIDGE_TMPFS_OPTS),
        );
    }
    if custom_user {
        tmpfs.insert("/home".into(), json!(DOCKER_HOME_TMPFS_OPTS));
    }
    let resolve_tz = |vm: &JsValue| -> Option<String> {
        let fp = vm.get("fingerprint");
        let mp = vm.get("machine_profile");
        [
            vm.get("timezone"),
            fp.and_then(|f| f.get("timezone")),
            mp.and_then(|p| p.get("timezone")),
        ]
        .into_iter()
        .flatten()
        .find(|v| v.truthy())
        .map(JsValue::to_js_string)
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
    };
    let resolve_locale = |vm: &JsValue| -> String {
        let fp = vm.get("fingerprint");
        let mp = vm.get("machine_profile");
        [
            vm.get("locale"),
            fp.and_then(|f| f.get("locale")),
            mp.and_then(|p| p.get("locale")),
        ]
        .into_iter()
        .flatten()
        .find(|v| v.truthy())
        .map(JsValue::to_js_string)
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "en_US.UTF-8".into())
    };
    let locale = guest_safe_locale(&s(vm, "kernel"), &resolve_locale(vm));
    let mut env_rows = vec![
        format!("HOME={user_home}"),
        format!("USER={user_name}"),
        format!("LOGNAME={user_name}"),
        format!("CLAUDE_CONFIG_DIR={claude_dir}"),
    ];
    if let Some(tz) = resolve_tz(vm) {
        env_rows.push(format!("TZ={tz}"));
    }
    env_rows.push(format!("LANG={locale}"));
    env_rows.push(format!("LC_ALL={locale}"));
    env_rows.push("TERM=xterm-256color".into());
    env_rows.push("SHELL=/bin/bash".into());
    env_rows.push(format!("KIN_VM_ID={id}"));
    env_rows.push(format!("KIN_VM_NAME={slot_name}"));
    env_rows.push(format!("KIN_VM_OS={}", s(vm, "kernel")));
    let cmd: Vec<String> = if codex {
        vec!["sleep".into(), "infinity".into()]
    } else if uses_kernel_cpu_limit(vm, &o.routing) {
        kernel_cpu_command(&argv)
    } else {
        argv
    };
    let mut labels = Map::new();
    labels.insert("kin.vm".into(), json!("1"));
    labels.insert("kin.vm.id".into(), json!(id));
    labels.insert("kin.vm.name".into(), json!(slot_name));
    labels.insert("kin.vm.os".into(), json!(s(vm, "kernel")));
    labels.insert("kin.vm.layout".into(), json!(SLOT_LAYOUT));
    labels.insert("kin.vm.runtime".into(), json!("docker"));
    if codex {
        labels.insert("kin.vm.role".into(), json!(CODEX_SLOT_ROLE));
    }
    labels.insert("vm2api.cluster".into(), json!("1"));
    let mut binds = vec![
        format!("{rd}/cli-home:{user_home}"),
        format!("{rd}/claude:{claude_dir}"),
        format!("{rd}/run:/run/kin"),
        format!("{rd}/machine-id:/etc/machine-id:ro"),
        format!("{rd}/machine-id:/var/lib/dbus/machine-id:ro"),
        format!("{rd}/slot-bin:{LIVE_BIN}:ro"),
    ];
    if o.subscription {
        binds.extend(cluster_subscription_binds(rd));
    }
    if o.computer {
        binds.extend(cluster_computer_binds(rd));
    }
    if bind_runtime_etc {
        binds.extend(cluster_runtime_etc_binds(rd));
    }
    if o.computer && !o.regular_etc_names.is_empty() {
        binds.extend(cluster_regular_etc_binds(rd, &o.regular_etc_names));
    }
    binds.extend(custom_os_binds);
    let mut host = Map::new();
    host.insert("Binds".into(), json!(binds));
    host.insert("NetworkMode".into(), json!(o.network));
    host.insert(
        "RestartPolicy".into(),
        json!({"Name": remote_slot_restart_policy(vm, &o.routing)}),
    );
    host.insert("Memory".into(), json!(mem));
    host.insert("MemorySwap".into(), json!(mem * 2.0));
    if cpus > 0.0 {
        host.insert("NanoCpus".into(), json!((cpus * 1e9).round()));
    }
    host.insert("PidsLimit".into(), json!(limits.pids));
    host.insert("ReadonlyRootfs".into(), json!(true));
    host.insert("Tmpfs".into(), Value::Object(tmpfs));
    host.insert(
        "SecurityOpt".into(),
        if crag && !v4 {
            json!([
                "no-new-privileges",
                format!("seccomp={}", crag_seccomp_compact()),
                "apparmor=unconfined"
            ])
        } else {
            json!(["no-new-privileges"])
        },
    );
    if crag {
        host.insert("Init".into(), json!(true));
    }
    host.insert("CapDrop".into(), json!(["ALL"]));
    host.insert("Dns".into(), json!(["8.8.8.8"]));
    host.insert("DnsOptions".into(), json!(["use-vc"]));
    let hostname = {
        // A cluster patch 4: a slot with a computer identity runs under the computer's hostname.
        let computer_host = if o.computer && cluster_docker_computer_hostname_enabled(env) {
            o.computer_hostname.trim().to_string()
        } else {
            String::new()
        };
        if !computer_host.is_empty() {
            computer_host
        } else {
            let h = trim_str(vm.get("fingerprint").and_then(|f| f.get("hostname")));
            if h.is_empty() { slot_name.clone() } else { h }
        }
    };
    let mut body = Map::new();
    body.insert("Image".into(), json!(o.image));
    body.insert("Hostname".into(), json!(hostname));
    body.insert("User".into(), json!(o.user));
    body.insert("WorkingDir".into(), json!(user_home));
    body.insert("Env".into(), json!(env_rows));
    body.insert("Cmd".into(), json!(cmd));
    body.insert("Labels".into(), Value::Object(labels));
    body.insert("HostConfig".into(), Value::Object(host));
    // A cluster patch 4: same persona NIC address as the local Docker slot.
    let mac = if o.computer && cluster_docker_persona_mac_enabled(env) {
        o.mac.as_str()
    } else {
        ""
    };
    shared_endpoint_config(&mut body, &o.network, &o.ip, mac);
    Value::Object(body)
}

/// `JSON.stringify(JSON.parse(crag-v2-seccomp.json))`.
pub fn crag_seccomp_compact() -> String {
    serde_json::to_string(&to_serde(SeccompProfile::CragV2.json())).unwrap_or_default()
}

fn kvm_slot_container_body(vm: &JsValue, o: &BodyOpts, env: &SlotEnv) -> Value {
    let id = s(vm, "id");
    let slot_name = display_name(&id);
    let mem_str = slot_memory(vm, &o.routing);
    let mem = parse_memory_bytes(&mem_str) + KVM_MEMORY_OVERHEAD;
    let user = if o.user.is_empty() {
        "0:0"
    } else {
        o.user.as_str()
    };
    let mut parts = user.split(':');
    let uid = parts.next().unwrap_or("").to_string();
    let gid = parts.next().unwrap_or("").to_string();
    let m = kvm_machine_fields(vm, &o.routing);
    let sm = &m.smbios;
    let host_name = {
        let h = trim_str(vm.get("fingerprint").and_then(|f| f.get("hostname")));
        if h.is_empty() { slot_name.clone() } else { h }
    };
    let machine_id = {
        let fp = vm.get("fingerprint");
        let g = fp
            .and_then(|f| f.get("guest_machine_id"))
            .filter(|v| v.truthy());
        trim_str(g.or_else(|| fp.and_then(|f| f.get("machine_id"))))
    };
    let mode = ModeOpts::default();
    let custom_kvm = is_custom_kvm_mode(vm, &mode, env);
    let mut extra_env: Vec<String> = Vec::new();
    let mut extra_binds: Vec<String> = Vec::new();
    let mut devices: Vec<Value> = Vec::new();
    if o.accel == "kvm" {
        devices.push(json!({"PathOnHost": "/dev/kvm", "PathInContainer": "/dev/kvm", "CgroupPermissions": "rwm"}));
    }
    if custom_kvm {
        let store_mode = {
            let v = o.env_store_mode.trim();
            if v.is_empty() {
                DEFAULT_KVM_STORE_MODE.to_string()
            } else {
                v.to_string()
            }
        };
        let store_blk = o.env_store_blk.trim().to_string();
        let (guid, ggid) = slot_guest_uid_gid(vm, &mode, env);
        extra_env.extend([
            format!("KIN_KVM_MODE={KVM_MODE_CUSTOM_EROFS}"),
            format!("KIN_SLOT_UID={guid}"),
            format!("KIN_SLOT_GID={ggid}"),
            "KIN_KVM_KERNEL_TRACK=official".into(),
            format!("KIN_KVM_VSOCK_PORT={DEFAULT_KVM_VSOCK_PORT}"),
            format!("KIN_KVM_AGENT_VSOCK_PORT={DEFAULT_KVM_AGENT_VSOCK_PORT}"),
            format!("KIN_KVM_STORE_MODE={store_mode}"),
            format!("KIN_KVM_STORE_DIR={CUSTOM_OS_STORE_GUEST_DIR}"),
            "KIN_KVM_AGENT_SOCK=/slot/kvm/agent.sock".into(),
            "KIN_KVM_KERNEL_SOCK=/slot/run/kernel.sock".into(),
        ]);
        // vsockCid is never passed by startRemoteSlot (Node), so no CID / vhost-vsock device.
        if !store_blk.is_empty() {
            extra_env.push(format!("KIN_KVM_STORE_BLK_IMAGE={store_blk}"));
        }
        let store = resolve_remote_shared_store_dir(&o.shared_store_dir, "", &o.env_remote_store);
        if !store.is_empty() {
            extra_binds.push(format!("{store}:{CUSTOM_OS_STORE_GUEST_DIR}:ro"));
        }
        let os_host = {
            let a = o.os_assets_dir.trim();
            if a.is_empty() {
                o.env_remote_os_dir.trim().to_string()
            } else {
                a.to_string()
            }
        };
        if !os_host.is_empty() {
            extra_binds.push(format!("{os_host}:{CUSTOM_OS_ASSETS_GUEST_DIR}:ro"));
            extra_env.push(format!(
                "KIN_KVM_EROFS_IMAGE={CUSTOM_OS_ASSETS_GUEST_DIR}/{CUSTOM_OS_EROFS_FILENAME}"
            ));
            extra_env.push(format!(
                "KIN_KVM_KERNEL={CUSTOM_OS_ASSETS_GUEST_DIR}/{CUSTOM_OS_KERNEL_FILENAME}"
            ));
            extra_env.push(format!(
                "KIN_KVM_INITRD={CUSTOM_OS_ASSETS_GUEST_DIR}/{CUSTOM_OS_INITRD_FILENAME}"
            ));
        }
    }
    let kvm_tz = {
        let fp = vm.get("fingerprint");
        let mp = vm.get("machine_profile");
        [
            vm.get("timezone"),
            fp.and_then(|f| f.get("timezone")),
            mp.and_then(|p| p.get("timezone")),
        ]
        .into_iter()
        .flatten()
        .find(|v| v.truthy())
        .map(JsValue::to_js_string)
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
    };
    let kvm_locale = {
        let fp = vm.get("fingerprint");
        let mp = vm.get("machine_profile");
        let locale: String = [
            vm.get("locale"),
            fp.and_then(|f| f.get("locale")),
            mp.and_then(|p| p.get("locale")),
        ]
        .into_iter()
        .flatten()
        .find(|v| v.truthy())
        .map(JsValue::to_js_string)
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "en_US.UTF-8".into());
        guest_safe_locale(&s(vm, "kernel"), &locale)
    };
    let mut env_rows = vec![
        format!("KIN_VM_ID={id}"),
        format!("KIN_VM_NAME={slot_name}"),
        format!("KIN_VM_OS={}", s(vm, "kernel")),
    ];
    if let Some(tz) = kvm_tz {
        env_rows.push(format!("TZ={tz}"));
    }
    env_rows.extend([
        format!("LANG={kvm_locale}"),
        format!("LC_ALL={kvm_locale}"),
        "TERM=xterm-256color".into(),
        "SHELL=/bin/bash".into(),
        format!("KIN_KVM_UID={uid}"),
        format!("KIN_KVM_GID={gid}"),
        format!(
            "KIN_KVM_MEMORY_MB={}",
            js_number_to_string(memory_mib(&mem_str))
        ),
        format!("KIN_KVM_VCPUS={}", m.vcpus),
        format!("KIN_KVM_DISK_GB={}", m.disk_gb),
        format!("KIN_KVM_CPU_MODEL={}", m.cpu_model),
        format!("KIN_KVM_MAC={}", m.mac),
        format!("KIN_KVM_SMBIOS_MANUFACTURER={}", sm.manufacturer),
        format!("KIN_KVM_SMBIOS_PRODUCT={}", sm.product),
        format!("KIN_KVM_SMBIOS_VERSION={}", sm.version),
        format!("KIN_KVM_SMBIOS_FAMILY={}", sm.family),
        format!("KIN_KVM_SMBIOS_SERIAL={}", sm.serial),
        format!("KIN_KVM_SMBIOS_UUID={}", sm.uuid),
        format!("KIN_KVM_DISK_SERIAL={}", m.disk_serial),
        format!("KIN_KVM_HOSTNAME={host_name}"),
        format!("KIN_KVM_MACHINE_ID={machine_id}"),
        format!("KIN_KVM_ACCEL={}", o.accel),
        format!("KIN_SLOT_USER={}", slot_user(vm, &mode, env)),
        "KIN_KVM_SMBIOS_ARGS_FILE=/slot/kvm/fingerprint/qemu-smbios.args".into(),
        "KIN_KVM_HW_PLAN_FILE=/slot/kvm/fingerprint/hardware.json".into(),
        "KIN_KVM_SHARES=home,run,claude".into(),
    ]);
    if uses_kernel_cpu_limit(vm, &o.routing) {
        env_rows.push("KIN_KVM_KERNEL_CPU_LIMIT=1".into());
    }
    env_rows.extend(extra_env);
    let rd = &o.remote_dir;
    let mut binds = vec![
        format!("{rd}/cli-home:/slot/home"),
        format!("{rd}/claude:/slot/claude"),
        format!("{rd}/run:/slot/run"),
        format!("{rd}/kvm:/slot/kvm"),
        format!("{rd}/slot-bin:/opt/kin-guest/opt/kin-live:ro"),
    ];
    binds.extend(extra_binds);
    let limits = slot_creation_limits(vm, &o.routing, &CragOpts::none(), env);
    let mut host = json!({
        "Binds": binds,
        "NetworkMode": o.network,
        "RestartPolicy": {"Name": remote_slot_restart_policy(vm, &o.routing)},
        "StopTimeout": 30,
        "Memory": mem,
        "MemorySwap": mem,
        "PidsLimit": limits.pids,
        "SecurityOpt": ["no-new-privileges"],
        "CapDrop": ["ALL"],
        "CapAdd": KVM_CAPS,
        "Dns": ["8.8.8.8"],
        "DnsOptions": ["use-vc"],
    });
    if !devices.is_empty() {
        host["Devices"] = Value::Array(devices);
    }
    let mut body = Map::new();
    body.insert("Image".into(), json!(o.image));
    body.insert("Hostname".into(), json!(host_name));
    body.insert("User".into(), json!("0"));
    body.insert("Env".into(), json!(env_rows));
    body.insert(
        "Labels".into(),
        json!({
            "kin.vm": "1", "kin.vm.id": id, "kin.vm.name": slot_name, "kin.vm.os": s(vm, "kernel"),
            "kin.vm.layout": SLOT_LAYOUT, "kin.vm.runtime": "kvm", "vm2api.cluster": "1",
        }),
    );
    body.insert("HostConfig".into(), host);
    // KVM bodies unchanged by A cluster patch 4 (the guest's NIC comes from the machine fields).
    shared_endpoint_config(&mut body, &o.network, &o.ip, "");
    Value::Object(body)
}

// ---- per-slot SOCKS exit ------------------------------------------------------------------------

/// `slotEgressNames(vmId)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotEgressNames {
    pub slot: String,
    pub network: String,
    pub egress: String,
    pub bridge: String,
    pub chain: String,
    pub ports: PortPair,
}

pub fn slot_egress_names(vm_id: &str) -> SlotEgressNames {
    let slot = container_name(vm_id);
    let tag = hex::encode(sha1::Sha1::digest(vm_id.as_bytes()))[..10].to_string();
    SlotEgressNames {
        network: format!("{slot}-net"),
        egress: format!("{slot}-egress"),
        bridge: format!("keg{tag}"),
        chain: format!("KEG{tag}"),
        ports: ports_for_proxy(vm_id),
        slot,
    }
}

/// `remoteEgressContainer({ vmId, proxyId, dir, imageRef, body, host, binaryDigest })`.
#[allow(clippy::too_many_arguments)]
pub fn remote_egress_container(
    vm_id: &str,
    proxy_id: &str,
    dir: &str,
    image_ref: &str,
    body: &str,
    host_uid: u32,
    host_gid: u32,
    binary_digest: &str,
) -> (String, Value) {
    let user = format!("{host_uid}:{host_gid}");
    let listen = match serde_json::from_str::<Value>(body) {
        Ok(cfg) => format!(
            "{}\0{}",
            cfg.get("listen_tcp").map(js_or_empty).unwrap_or_default(),
            cfg.get("listen_dns").map(js_or_empty).unwrap_or_default()
        ),
        Err(_) => body.to_string(),
    };
    let mut h = Sha256::new();
    h.update(format!("egress-v2\0{listen}\0{dir}\0nofile={EGRESS_NOFILE}\0").as_bytes());
    h.update(image_ref.as_bytes());
    h.update(user.as_bytes());
    h.update(binary_digest.as_bytes());
    let digest = hex::encode(h.finalize())[..16].to_string();
    let parent = vm2_slot::jscompat_local::path::join(&[dir, "..", "slot-bin"]);
    let spec = json!({
        "Image": image_ref,
        "User": user,
        "Cmd": [format!("{LIVE_BIN}/kin-egress"), "-config", "/etc/kin-egress/egress.json"],
        "Labels": {
            "kin.egress": "1", "kin.egress.vm": vm_id, "kin.egress.proxy": proxy_id,
            "kin.egress.cfg": digest, "kin.egress.reload": "hup", "vm2api.cluster": "1",
        },
        "HostConfig": {
            "NetworkMode": "host",
            "Binds": [format!("{dir}:/etc/kin-egress:ro"), format!("{parent}:{LIVE_BIN}:ro")],
            "RestartPolicy": {"Name": "unless-stopped"},
            "ReadonlyRootfs": true,
            "CapDrop": ["ALL"],
            "SecurityOpt": ["no-new-privileges"],
            "Ulimits": [{"Name": "nofile", "Soft": EGRESS_NOFILE, "Hard": EGRESS_NOFILE}],
        },
    });
    (digest, spec)
}

fn js_or_empty(v: &Value) -> String {
    match v {
        Value::Null | Value::Bool(false) => String::new(),
        Value::String(s) if s.is_empty() => String::new(),
        Value::Number(n) if n.as_f64() == Some(0.0) => String::new(),
        other => js_text(other),
    }
}

/// `canReloadRemoteEgress(existing)`.
pub fn can_reload_remote_egress(existing: Option<&Value>) -> bool {
    existing.and_then(|e| label(e, "kin.egress.reload")) == Some("hup")
}

/// `canReuseRemoteEgress(existing, digest)`.
pub fn can_reuse_remote_egress(existing: Option<&Value>, digest: &str) -> bool {
    let Some(e) = existing else { return false };
    e.pointer("/State/Running") == Some(&Value::Bool(true))
        && e.pointer("/State/Restarting") != Some(&Value::Bool(true))
        && label(e, "kin.egress.cfg") == Some(digest)
}

/// `remoteIptablesScript(plan, { sudo })`.
pub fn remote_iptables_script(add: &[Vec<String>], sudo: bool) -> String {
    let ipt = if sudo { "sudo -n iptables" } else { "iptables" };
    let line = |args: &[String]| {
        format!(
            "{ipt} {}",
            args.iter()
                .map(|a| shell_quote(a))
                .collect::<Vec<_>>()
                .join(" ")
        )
    };
    let mut out = vec!["set -e".to_string()];
    let mut i = 0;
    while i < add.len() {
        let args = &add[i];
        if args.iter().any(|a| a == "-N") {
            out.push(format!("{} 2>/dev/null || true", line(args)));
        } else if args.iter().any(|a| a == "-C") {
            let next = add.get(i + 1).map(|n| line(n)).unwrap_or_default();
            out.push(format!("{} 2>/dev/null || {next}", line(args)));
            i += 1;
        } else {
            out.push(line(args));
        }
        i += 1;
    }
    out.join("\n")
}

/// The passive listen probe of `ensureRemoteEgress` (`ss -H -ltn …`).
pub fn egress_listen_probe(gateway: &str, tcp: u32) -> String {
    format!(
        "for i in $(seq 1 40); do ss -H -ltn 'sport = :{tcp}' | awk '{{print $4}}' | grep -qxF -e '{gateway}:{tcp}' -e '0.0.0.0:{tcp}' -e '*:{tcp}' && exit 0; sleep 0.2; done; exit 1"
    )
}

/// `remoteAllocatedPorts` script (every slot's recorded pair + listening ports).
pub fn allocated_ports_script(root: &str) -> String {
    let r = shell_quote(&format!("{root}/vms"));
    [
        format!("awk -F'\"' '/listen_(tcp|dns)/{{n=split($4,a,\":\"); print a[n]}}' {r}/*/egress/egress.json 2>/dev/null || true"),
        "ss -ltnH 2>/dev/null | awk '{n=split($4,a,\":\"); print a[n]}' || true".to_string(),
    ]
    .join("\n")
}

/// `remoteEgressIpam({ name, networks, routes, prefix })` → IPAM body (or the allocator error code).
pub fn remote_egress_ipam(
    name: &str,
    networks: &[Value],
    routes: &str,
    pool_config: Option<&vm2_slot::jscompat_local::json::JsObject>,
    prefix: Option<u32>,
) -> Result<Value, String> {
    use vm2_slot::egress::subnet::{
        SubnetAllocator, gateway_of, parse_cidr, parse_route_subnets, subnet_pool_config,
    };
    let mut taken = Vec::new();
    for net in networks {
        for cfg in net
            .pointer("/IPAM/Config")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(c) = cfg
                .get("Subnet")
                .and_then(Value::as_str)
                .and_then(parse_cidr)
            {
                taken.push(c);
            }
        }
    }
    taken.extend(parse_route_subnets(routes));
    let (pool, per_vm) = subnet_pool_config(pool_config);
    let prefix = prefix.unwrap_or(per_vm);
    let mut alloc =
        SubnetAllocator::new(&pool, prefix, &taken).map_err(|e| e.code().to_string())?;
    let subnet = alloc.allocate(name).map_err(|e| e.code().to_string())?;
    let gateway = gateway_of(&subnet);
    let mut cfg = Map::new();
    cfg.insert("Subnet".into(), json!(subnet));
    if !gateway.is_empty() {
        cfg.insert("Gateway".into(), json!(gateway));
    }
    Ok(json!({"Driver": "default", "Config": [Value::Object(cfg)]}))
}

/// `ipv4ConfigOf(info)` → `(subnet, gateway)`.
pub fn ipv4_config_of(info: &Value) -> Option<(String, String)> {
    for cfg in info
        .pointer("/IPAM/Config")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let subnet = cfg.get("Subnet").and_then(Value::as_str).unwrap_or("");
        if vm2_slot::egress::subnet::parse_cidr(subnet).is_none() {
            continue;
        }
        let gw = cfg
            .get("Gateway")
            .and_then(Value::as_str)
            .filter(|g| !g.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| vm2_slot::egress::subnet::gateway_of(subnet.trim()));
        return Some((subnet.to_string(), gw));
    }
    None
}

/// `networkCreate` body of `ensureRemoteNetwork`.
pub fn network_create_body(
    name: &str,
    bridge: &str,
    masquerade: bool,
    labels: &Value,
    ipam: Option<&Value>,
) -> Value {
    let mut body = Map::new();
    body.insert("Name".into(), json!(name));
    body.insert("Driver".into(), json!("bridge"));
    body.insert("EnableIPv6".into(), json!(false));
    body.insert("Labels".into(), labels.clone());
    if let Some(i) = ipam {
        body.insert("IPAM".into(), i.clone());
    }
    body.insert(
        "Options".into(),
        json!({
            "com.docker.network.bridge.name": bridge,
            "com.docker.network.bridge.enable_ip_masquerade": if masquerade { "true" } else { "false" },
            "com.docker.network.bridge.enable_icc": "false",
        }),
    );
    Value::Object(body)
}

// ---- runtime record -----------------------------------------------------------------------------

/// `applyRuntime(vm, {...})` inputs.
pub struct RuntimeFacts<'a> {
    pub node_id: &'a str,
    pub name: &'a str,
    pub info: Option<&'a Value>,
    pub image: &'a str,
    pub network: &'a str,
    pub user: &'a str,
    pub relays: (&'a str, &'a str),
    pub slot_dir: &'a str,
    pub egress: &'a str,
    pub egress_container: Option<&'a str>,
    pub routing: &'a JsValue,
    pub accel: Option<&'a str>,
    pub shared_ip: Option<&'a str>,
}

/// `applyRuntime(vm, facts)`: rebuild `vm.runtime` (keys in Node's order).
pub fn apply_runtime(vm: &mut JsValue, f: &RuntimeFacts<'_>) {
    let prev = vm
        .get("runtime")
        .and_then(JsValue::as_object)
        .cloned()
        .unwrap_or_default();
    let prev_v = JsValue::Object(prev.clone());
    let info = f.info;
    let istr = |p: &str| {
        info.and_then(|i| i.pointer(p))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let mut rt = to_serde(&prev_v).as_object().cloned().unwrap_or_default();
    let mut set = |k: &str, v: Value| {
        rt.insert(k.to_string(), v);
    };
    set("type", json!(runtime_kind(vm).as_str()));
    set("node_id", json!(f.node_id));
    set("container", json!(f.name));
    set(
        "container_id",
        istr("/Id")
            .map(Value::from)
            .or_else(|| {
                prev.get("container_id")
                    .filter(|v| v.truthy())
                    .map(to_serde)
            })
            .unwrap_or(Value::Null),
    );
    set("pid", Value::Null);
    set("ip", Value::Null);
    set("network", json!(f.network));
    set("network_mode", json!(f.network));
    set(
        "started_at",
        istr("/State/StartedAt")
            .map(Value::from)
            .unwrap_or(Value::Null),
    );
    set("image", json!(f.image));
    set(
        "hostname",
        istr("/Config/Hostname")
            .map(Value::from)
            .unwrap_or(Value::Null),
    );
    let kernel = s(vm, "kernel");
    set(
        "os",
        json!(
            vm2_slot::naming::os_spec(&kernel)
                .map(|o| o.pretty.to_string())
                .unwrap_or(kernel)
        ),
    );
    set("memory", json!(slot_memory(vm, f.routing)));
    set("user", json!(f.user));
    set("worker", json!("rust"));
    set("worker_socket", json!(f.relays.1));
    set("kernel_socket", json!(f.relays.0));
    set(
        "worker_run_dir",
        json!(vm2_slot::jscompat_local::path::join(&[f.slot_dir, "run"])),
    );
    set(
        "worker_token_file",
        json!(vm2_slot::jscompat_local::path::join(&[
            f.slot_dir,
            "run",
            "internal.token"
        ])),
    );
    set("egress", json!(f.egress));
    set(
        "egress_container",
        f.egress_container.map(Value::from).unwrap_or(Value::Null),
    );
    set(
        "egress_mode",
        json!(vm2_slot::egress::shared::normalize_network_mode(
            prev.get("egress_mode")
        )),
    );
    set(
        "shared_ip",
        f.shared_ip
            .filter(|s| !s.is_empty())
            .map(Value::from)
            .or_else(|| prev.get("shared_ip").filter(|v| v.truthy()).map(to_serde))
            .unwrap_or(Value::Null),
    );
    set("stopped", json!(false));
    if let Some(a) = f.accel.filter(|a| !a.is_empty()) {
        set("accel", json!(a));
    }
    if let JsValue::Object(o) = vm {
        o.set("runtime", to_js(&Value::Object(rt)));
    }
}

/// `kvmBindChownArgv(name, vm)` (runtime uid : `KIN_VM_GID`).
pub fn kvm_bind_chown_argv(name: &str, vm: &JsValue, env: &SlotEnv) -> Vec<String> {
    let o = vm2_slot::owner::slot_runtime_owner(vm, env);
    let gid = match env.get("KIN_VM_GID") {
        Some(g) if !g.is_empty() => g.to_string(),
        _ => "987".into(),
    };
    vec![
        "docker".into(),
        "exec".into(),
        name.into(),
        "chown".into(),
        "-R".into(),
        format!("{}:{gid}", js_number_to_string(o.uid)),
        "/slot/run".into(),
        "/slot/home".into(),
    ]
}

/// `migrationBackupName(name, stamp)` (Docker's 63-char name limit).
pub fn migration_backup_name(name: &str, stamp_ms: i64) -> String {
    let suffix = format!("-legacy-{stamp_ms}");
    let keep = 63usize.saturating_sub(suffix.len()).max(1);
    let head: String = name.chars().take(keep).collect();
    format!("{head}{suffix}")
}

/// `userDefinedNetworkNames(info)`.
pub fn user_defined_network_names(info: &Value) -> Vec<String> {
    let user_defined = |n: &str| {
        !n.is_empty()
            && !["host", "none", "bridge", "default"].contains(&n)
            && !n.starts_with("container:")
    };
    let mut out: Vec<String> = Vec::new();
    let mode = info
        .pointer("/HostConfig/NetworkMode")
        .and_then(Value::as_str)
        .unwrap_or("");
    if user_defined(mode) {
        out.push(mode.to_string());
    }
    if let Some(nets) = info
        .pointer("/NetworkSettings/Networks")
        .and_then(Value::as_object)
    {
        for k in nets.keys() {
            if user_defined(k) && !out.contains(k) {
                out.push(k.clone());
            }
        }
    }
    out
}

/// `networkEndpointSnapshot(info)`.
pub fn network_endpoint_snapshot(info: &Value) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    for net in user_defined_network_names(info) {
        let Some(ep) = info
            .pointer("/NetworkSettings/Networks")
            .and_then(|n| n.get(&net))
        else {
            continue;
        };
        let mut endpoint = Map::new();
        if let Some(ip) = ep
            .get("IPAddress")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            endpoint.insert("IPAMConfig".into(), json!({"IPv4Address": ip}));
        }
        if let Some(a) = ep
            .get("Aliases")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            endpoint.insert("Aliases".into(), Value::Array(a.clone()));
        }
        if !endpoint.is_empty() {
            out.push((net, Value::Object(endpoint)));
        }
    }
    out
}

/// `kvmEnvMapIncomplete(dockerEnvMap(env), env)` on an inspect document.
pub fn kvm_env_incomplete(info: &Value) -> bool {
    let Some(rows) = info.pointer("/Config/Env").and_then(Value::as_array) else {
        return false;
    };
    let mut mac = String::new();
    let mut serial = String::new();
    for r in rows.iter().map(js_text) {
        if let Some(eq) = r.find('=').filter(|e| *e > 0) {
            match &r[..eq] {
                "KIN_KVM_MAC" => mac = r[eq + 1..].to_string(),
                "KIN_KVM_DISK_SERIAL" => serial = r[eq + 1..].to_string(),
                _ => {}
            }
        }
    }
    vm2_slot::spec::mac_ok(Some(&JsValue::from(mac.as_str()))).is_empty()
        || vm2_slot::spec::disk_serial_ok(Some(&JsValue::from(serial.as_str()))).is_empty()
}

#[cfg(test)]
mod env_alignment_tests {
    use super::*;
    use vm2_slot::jscompat_local::json::JsObject;

    #[test]
    fn remote_docker_and_kvm_env_omit_empty_tz_and_include_user_locale_term_shell() {
        let env = SlotEnv::default();
        let docker_vm = JsValue::Object(
            JsObject::new()
                .with("id", "vm-r-docker")
                .with("kernel", "ubuntu-24.04")
                .with(
                    "runtime",
                    JsValue::Object(JsObject::new().with("type", "docker")),
                ),
        );
        let opts = BodyOpts {
            image: "ubuntu:24.04".into(),
            network: "net-1".into(),
            remote_dir: "/opt/vm2api/vms/vm-r-docker".into(),
            ..Default::default()
        };
        let body = slot_container_body(&docker_vm, &opts, &env);
        let envs: Vec<String> = body["Env"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        assert!(envs.iter().any(|e| e == "USER=kincli"), "got {envs:?}");
        assert!(envs.iter().any(|e| e == "LOGNAME=kincli"), "got {envs:?}");
        // ubuntu-24.04 only compiles C.UTF-8: the default en_US.UTF-8 would make bash warn.
        assert!(envs.iter().any(|e| e == "LANG=C.UTF-8"), "got {envs:?}");
        assert!(envs.iter().any(|e| e == "LC_ALL=C.UTF-8"), "got {envs:?}");
        assert!(
            envs.iter().any(|e| e == "TERM=xterm-256color"),
            "got {envs:?}"
        );
        assert!(envs.iter().any(|e| e == "SHELL=/bin/bash"), "got {envs:?}");
        assert!(
            !envs.iter().any(|e| e == "TZ="),
            "must not emit empty TZ=: {envs:?}"
        );

        let kvm_vm = JsValue::Object(
            JsObject::new()
                .with("id", "vm-r-kvm")
                .with("kernel", "ubuntu-24.04")
                .with(
                    "runtime",
                    JsValue::Object(JsObject::new().with("type", "kvm")),
                )
                .with(
                    "fingerprint",
                    JsValue::Object(
                        JsObject::new()
                            .with("timezone", "America/New_York")
                            .with("username", "maya")
                            .with("kvm_custom_user", true),
                    ),
                ),
        );
        let kvm_body = slot_container_body(&kvm_vm, &opts, &env);
        let kvm_envs: Vec<String> = kvm_body["Env"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        assert!(
            kvm_envs.iter().any(|e| e == "TZ=America/New_York"),
            "got {kvm_envs:?}"
        );
        assert!(
            kvm_envs.iter().any(|e| e == "LC_ALL=C.UTF-8"),
            "got {kvm_envs:?}"
        );
        assert!(
            kvm_envs.iter().any(|e| e == "TERM=xterm-256color"),
            "got {kvm_envs:?}"
        );
        assert!(
            kvm_envs.iter().any(|e| e == "SHELL=/bin/bash"),
            "got {kvm_envs:?}"
        );
        assert!(
            kvm_envs.iter().any(|e| e == "KIN_SLOT_USER=maya"),
            "got {kvm_envs:?}"
        );
        assert!(
            kvm_envs
                .iter()
                .any(|e| e == "KIN_KVM_HW_PLAN_FILE=/slot/kvm/fingerprint/hardware.json"),
            "got {kvm_envs:?}"
        );
    }
}
