//! Contract names/paths: changing any string detaches running slots from containers, networks, or permits.

use crate::env::SlotEnv;
use crate::jscompat_local::json::{JsValue, js_trim};
use crate::jscompat_local::path as jspath;
use crate::kind::{is_kvm_runtime, runtime_kind, str_or_empty, trimmed};

pub fn container_name(vm_id: &str) -> String {
    format!("kin-{}", vm_id.strip_prefix("vm-").unwrap_or(vm_id))
}

pub fn display_name(vm_id: &str) -> String {
    vm_id.strip_prefix("vm-").unwrap_or(vm_id).to_string()
}

pub const INSPECT_FORMAT: &str = "{{.State.Running}}|{{.State.Pid}}|{{.HostConfig.NetworkMode}}|{{.State.StartedAt}}|{{.Config.Image}}|{{.Config.Hostname}}|{{index .Config.Labels \"kin.vm.runtime\"}}|{{index .Config.Labels \"kin.vm.role\"}}|{{.State.Restarting}}|{{.HostConfig.RestartPolicy.Name}}|{{json .HostConfig.SecurityOpt}}|{{.HostConfig.Init}}|{{.Image}}";

pub fn slot_container_label_args(vm_id: &str, kernel: &str, kvm: bool) -> Vec<String> {
    vec![
        "--label".into(),
        "kin.vm=1".into(),
        "--label".into(),
        format!("kin.vm.id={vm_id}"),
        "--label".into(),
        format!("kin.vm.name={}", display_name(vm_id)),
        "--label".into(),
        format!("kin.vm.os={kernel}"),
        "--label".into(),
        format!("kin.vm.runtime={}", if kvm { "kvm" } else { "docker" }),
    ]
}

#[derive(Clone, Debug, PartialEq)]
pub struct InspectInfo {
    pub name: String,
    pub running: bool,
    pub restarting: bool,
    pub pid: f64,
    pub ip: Option<String>,
    pub network_mode: Option<String>,
    pub started_at: Option<String>,
    pub image: Option<String>,
    pub image_id: Option<String>,
    pub hostname: Option<String>,
    pub runtime: Option<String>,
    pub role: Option<String>,
    pub restart_policy: Option<String>,
    pub security_opts: JsValue,
    pub init: bool,
}

fn non_empty(s: Option<&str>) -> Option<String> {
    s.filter(|v| !v.is_empty()).map(str::to_string)
}

pub fn parse_inspect_stdout(name: &str, stdout: &str, public_ip: &str) -> InspectInfo {
    let parts: Vec<&str> = stdout.split('|').collect();
    let f = |i: usize| parts.get(i).copied();
    let restarting = f(8) == Some("true");
    let network_mode = non_empty(f(2));
    InspectInfo {
        name: name.to_string(),
        running: f(0) == Some("true") && !restarting,
        restarting,
        pid: f(1)
            .map(crate::jscompat_local::json::js_string_to_number)
            .filter(|n| *n != 0.0 && !n.is_nan())
            .unwrap_or(0.0),
        ip: (f(2) == Some("host")).then(|| public_ip.to_string()),
        network_mode,
        started_at: non_empty(f(3)),
        image: non_empty(f(4)),
        image_id: non_empty(f(12)),
        hostname: non_empty(f(5)),
        runtime: non_empty(f(6).map(js_trim)),
        role: non_empty(f(7).map(js_trim)),
        restart_policy: non_empty(f(9)),
        security_opts: match f(10).filter(|s| !s.is_empty()) {
            Some(s) => crate::jscompat_local::json::parse(s).unwrap_or(JsValue::Array(Vec::new())),
            None => JsValue::Array(Vec::new()),
        },
        init: f(11) == Some("true"),
    }
}

pub fn is_docker_inspect_not_found(stderr: &str, stdout: &str) -> bool {
    let hay = format!("{stderr}\n{stdout}").to_lowercase();
    hay.contains("no such container") || hay.contains("no such object")
}

pub fn teardown_missing_texts(name: &str) -> [String; 3] {
    [
        format!("Error: No such container: {name}"),
        format!("Error: No such object: {name}"),
        format!("Error response from daemon: No such container: {name}"),
    ]
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OsSpec {
    pub key: &'static str,
    pub image_repo: &'static str,
    pub kvm_image_repo: &'static str,
    pub family: &'static str,
    pub pretty: &'static str,
    pub dir: &'static str,
    pub crag_only: bool,
}

pub const OS_ORDER: [&str; 5] = [
    "ubuntu-24.04",
    "debian-12",
    "archlinux",
    "fedora-41",
    "crag-debian13",
];

const OS_SPECS: [OsSpec; 5] = [
    OsSpec {
        key: "ubuntu-24.04",
        image_repo: "kin-os-ubuntu:24.04",
        kvm_image_repo: "kin-kvm-ubuntu:24.04",
        family: "ubuntu",
        pretty: "Ubuntu 24.04",
        dir: "ubuntu-24.04",
        crag_only: false,
    },
    OsSpec {
        key: "debian-12",
        image_repo: "kin-os-debian:12",
        kvm_image_repo: "kin-kvm-debian:12",
        family: "debian",
        pretty: "Debian 12",
        dir: "debian-12",
        crag_only: false,
    },
    OsSpec {
        key: "crag-debian13",
        image_repo: "kin-os-debian:13-baked",
        kvm_image_repo: "kin-kvm-debian:13",
        family: "debian",
        pretty: "CRAG Debian 13 (Trixie)",
        dir: "debian-13",
        crag_only: true,
    },
    OsSpec {
        key: "archlinux",
        image_repo: "kin-os-arch:latest",
        kvm_image_repo: "kin-kvm-arch:latest",
        family: "arch",
        pretty: "Arch Linux",
        dir: "archlinux",
        crag_only: false,
    },
    OsSpec {
        key: "fedora-41",
        image_repo: "kin-os-fedora:41",
        kvm_image_repo: "kin-kvm-fedora:41",
        family: "fedora",
        pretty: "Fedora 41",
        dir: "fedora-41",
        crag_only: false,
    },
];

pub fn os_spec(key: &str) -> Option<&'static OsSpec> {
    let key = if key == "debian-13" {
        "crag-debian13"
    } else {
        key
    };
    OS_SPECS.iter().find(|s| s.key == key)
}

pub fn os_spec_or_default(kernel: &str) -> &'static OsSpec {
    os_spec(js_trim(kernel)).unwrap_or(&OS_SPECS[0])
}

pub fn normalize_os_kernel(kernel: &str) -> String {
    os_spec(js_trim(kernel))
        .map(|s| s.key.to_string())
        .unwrap_or_default()
}

pub fn os_registry(env: &SlotEnv) -> String {
    let raw = match env.get("KIN_OS_REGISTRY") {
        Some(v) if !v.is_empty() => v.to_string(),
        _ => "ghcr.io/dofastted".to_string(),
    };
    raw.trim_end_matches('/').to_string()
}

pub fn image_for_kernel(kernel: &str, env: &SlotEnv) -> String {
    format!(
        "{}/{}",
        os_registry(env),
        os_spec_or_default(kernel).image_repo
    )
}

pub fn kvm_image_for_kernel(kernel: &str, env: &SlotEnv) -> String {
    format!(
        "{}/{}",
        os_registry(env),
        os_spec_or_default(kernel).kvm_image_repo
    )
}

pub fn pinned_kvm_image(vm: &JsValue) -> Option<String> {
    if !is_kvm_runtime(vm) || vm.get("node_id").is_some_and(JsValue::truthy) {
        return None;
    }
    let id = str_or_empty(vm.get("machine").and_then(|m| m.get("kvm_image_id")));
    is_sha256_image_id(&id).then_some(id)
}

pub fn is_sha256_image_id(id: &str) -> bool {
    id.len() == 71
        && id.starts_with("sha256:")
        && id[7..]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn slot_start_image(vm: &JsValue, env: &SlotEnv) -> String {
    let kernel = str_or_empty(vm.get("kernel"));
    pinned_kvm_image(vm).unwrap_or_else(|| {
        if is_kvm_runtime(vm) {
            kvm_image_for_kernel(&kernel, env)
        } else {
            docker_slot_image(vm, &JsValue::Null, env)
        }
    })
}

pub fn native_arm_crag(vm: &JsValue, routing: &JsValue, env: &SlotEnv) -> bool {
    crate::kernel_config::slot_crag_arch(vm, env, std::env::consts::ARCH) == "arm64"
        && !vm.get("node_id").is_some_and(JsValue::truthy)
        && !is_kvm_runtime(vm)
        && crate::engine::resolve_kernel_dataplane(vm, routing) == Some("crag")
}

pub fn docker_slot_image(vm: &JsValue, routing: &JsValue, env: &SlotEnv) -> String {
    let mut image = image_for_kernel(&str_or_empty(vm.get("kernel")), env);
    if native_arm_crag(vm, routing, env) {
        image.push_str("-arm64");
    }
    image
}

/// Never reports a mismatch for local KVM runners (pinned or not) to avoid wiping the guest disk.
pub fn slot_container_image_mismatch(
    vm: &JsValue,
    existing_image_id: Option<&str>,
    target_image_id: Option<&str>,
) -> bool {
    if vm.get("node_id").is_some_and(JsValue::truthy) {
        return false;
    }
    if is_kvm_runtime(vm) {
        return false;
    }
    match (target_image_id, existing_image_id) {
        (Some(t), Some(e)) if !t.is_empty() && !e.is_empty() => e != t,
        _ => false,
    }
}

pub fn worker_run_dir(vm: &JsValue, home_dir: Option<&str>, run_root: &str) -> Option<String> {
    let id = str_or_empty(vm.get("id"));
    if !run_root.is_empty() && !id.is_empty() {
        return Some(jspath::join(&[run_root, &id]));
    }
    let recorded = str_or_empty(vm.get("runtime").and_then(|r| r.get("worker_run_dir")));
    if !recorded.is_empty() {
        return Some(recorded);
    }
    home_dir.map(|h| jspath::join(&[&jspath::dirname(h), "run"]))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotPaths {
    pub slot_root: String,
    pub home_dir: String,
    pub run_dir: String,
    pub worker_socket: String,
    pub kernel_socket: String,
    pub token: String,
    pub worker_config: String,
    pub kernel_config: String,
}

pub fn slot_paths(project_root: &str, vm_id: &str, vm: &JsValue, env: &SlotEnv) -> SlotPaths {
    let slot_root = jspath::join(&[project_root, "vms", vm_id]);
    let home_dir = jspath::join(&[&slot_root, "cli-home"]);
    let run_dir =
        worker_run_dir(vm, Some(&home_dir), &env.trimmed("KIN_SLOT_RUN_ROOT")).unwrap_or_default();
    SlotPaths {
        worker_socket: jspath::join(&[&run_dir, "worker.sock"]),
        kernel_socket: jspath::join(&[&run_dir, "kernel.sock"]),
        token: jspath::join(&[&run_dir, "internal.token"]),
        worker_config: jspath::join(&[&run_dir, "worker.json"]),
        kernel_config: jspath::join(&[&run_dir, "kernel.json"]),
        slot_root,
        home_dir,
        run_dir,
    }
}

/// Node slots record their relay socket in `runtime.kernel_socket`; local `run_dir/kernel.sock` does not exist.
pub fn slot_kernel_socket(vm: &JsValue, paths: &SlotPaths) -> String {
    let recorded = str_or_empty(vm.get("runtime").and_then(|r| r.get("kernel_socket")));
    if recorded.is_empty() {
        paths.kernel_socket.clone()
    } else {
        recorded
    }
}

pub fn guest_machine_id_path(project_root: &str, vm_id: &str) -> String {
    jspath::join(&[project_root, "vms", vm_id, "machine-id"])
}

pub fn kvm_dir(project_root: &str, vm_id: &str) -> String {
    jspath::join(&[project_root, "vms", vm_id, "kvm"])
}

pub fn kernel_socket_in_guest(vm: &JsValue) -> &'static str {
    if runtime_kind(vm) == crate::kind::RuntimeKind::Kvm {
        "/run/kin-guest/kernel.sock"
    } else {
        "/run/kin/kernel.sock"
    }
}

pub fn is_crag_license_vm_id(id: &str) -> bool {
    let b = id.as_bytes();
    !b.is_empty()
        && b[0].is_ascii_alphanumeric()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
}

pub fn crag_license_dir(project_root: &str, vm: &JsValue, env: &SlotEnv) -> Option<String> {
    let id = trimmed(vm.get("id"));
    let raw_id = str_or_empty(vm.get("id"));
    if project_root.is_empty() || id.is_empty() || !is_crag_license_vm_id(&raw_id) {
        return None;
    }
    let home = jspath::join(&[project_root, "vms", &raw_id, "cli-home"]);
    let run = worker_run_dir(vm, Some(&home), &env.trimmed("KIN_SLOT_RUN_ROOT"))?;
    Some(jspath::join(&[&run, "crag-license"]))
}

pub fn crag_universal_dir(project_root: &str, env: &SlotEnv) -> Option<String> {
    if project_root.is_empty() {
        return None;
    }
    let run_root = env.trimmed("KIN_SLOT_RUN_ROOT");
    let base = if run_root.is_empty() {
        jspath::join(&[project_root, "run"])
    } else {
        run_root
    };
    Some(jspath::join(&[&base, "crag-universal"]))
}

pub const CRAG_HOST_MOUNT: &str = "/run/kin/crag-host";

pub fn crag_subscription_public_dir(project_root: &str, env: &SlotEnv, cwd: &str) -> String {
    let base = match env.get("KIN_DATA_DIR") {
        Some(v) if !v.is_empty() => v.to_string(),
        _ => jspath::join(&[project_root, "src", "data"]),
    };
    jspath::resolve(cwd, &[&base, "crag-subscription", "public"])
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CragSubscriptionFiles {
    pub public_dir: String,
    pub private_dir: String,
    pub host_id: String,
    pub device_uuid: String,
    pub credential: String,
    pub entitlement: String,
    pub redeem_intent: String,
    pub roster_intent: String,
    pub deleted_slots: String,
    pub sync_pending: String,
}

pub fn crag_subscription_files(
    project_root: &str,
    env: &SlotEnv,
    cwd: &str,
) -> CragSubscriptionFiles {
    let public_dir = crag_subscription_public_dir(project_root, env, cwd);
    let base = jspath::dirname(&public_dir);
    let private_dir = jspath::join(&[&base, "private"]);
    CragSubscriptionFiles {
        host_id: jspath::join(&[&public_dir, "host_id"]),
        device_uuid: jspath::join(&[&public_dir, "device_uuid"]),
        credential: jspath::join(&[&private_dir, "credential"]),
        entitlement: jspath::join(&[&public_dir, "entitlement.code"]),
        redeem_intent: jspath::join(&[&private_dir, "redeem.json"]),
        roster_intent: jspath::join(&[&private_dir, "roster.json"]),
        deleted_slots: jspath::join(&[&private_dir, "deleted-slots.json"]),
        sync_pending: jspath::join(&[&public_dir, "sync-pending"]),
        public_dir,
        private_dir,
    }
}

pub fn slot_guest_bin_dir(project_root: &str) -> String {
    jspath::join(&[project_root, "data", "run", "slot-guest-bin"])
}

pub fn oauth_auth_bin_path(project_root: &str, env: &SlotEnv) -> String {
    let v = env.trimmed("KIN_OAUTH_AUTH_BIN");
    if v.is_empty() {
        jspath::join(&[project_root, "bin", "kin-oauth-auth"])
    } else {
        v
    }
}

pub const DOCKER_GUEST_BIN_DIR: &str = "/usr/local/bin";
pub const KVM_GUEST_BIN_DIR: &str = "/opt/kin-guest/usr/local/bin";

pub const LOCAL_EGRESS_ID: &str = "px-local";
const LOCAL_EGRESS_NODE_PREFIX: &str = "px-local-";
pub const SHARED_NETWORK_PREFIX: &str = "kin-eg-shared";
pub const SHARED_EGRESS_PREFIX: &str = "eg-shared";
const PORT_SLOTS: u32 = 6000;
const PORT_BASE: u32 = 20000;

fn keep_ident(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect()
}

pub fn proxy_key(proxy_id: &str) -> String {
    keep_ident(js_trim(proxy_id))
}

pub fn local_egress_id_for_node(node_id: &str) -> String {
    let key = keep_ident(js_trim(node_id));
    if key.is_empty() {
        LOCAL_EGRESS_ID.to_string()
    } else {
        format!("{LOCAL_EGRESS_NODE_PREFIX}{key}")
    }
}

pub fn is_local_egress_id(proxy_id: &str) -> bool {
    let id = js_trim(proxy_id);
    id == LOCAL_EGRESS_ID || id.starts_with(LOCAL_EGRESS_NODE_PREFIX)
}

pub fn local_egress_node_id(proxy_id: &str) -> Option<String> {
    let id = js_trim(proxy_id);
    id.strip_prefix(LOCAL_EGRESS_NODE_PREFIX)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub fn is_local_egress_proxy(proxy: Option<&JsValue>) -> bool {
    let Some(p @ JsValue::Object(_)) = proxy else {
        return false;
    };
    if is_local_egress_id(&trimmed(p.get("id"))) {
        return true;
    }
    let mut scheme = str_or_empty(p.get("scheme"));
    if scheme.is_empty() {
        scheme = str_or_empty(p.get("kind"));
    }
    let scheme = js_trim(&scheme).to_lowercase();
    let host = trimmed(p.get("host")).to_lowercase();
    scheme == "local" || host == "local"
}

pub fn has_bound_exit(proxy: Option<&JsValue>) -> bool {
    if is_local_egress_proxy(proxy) {
        return true;
    }
    let Some(p @ JsValue::Object(_)) = proxy else {
        return false;
    };
    if p.get("url").is_some_and(JsValue::truthy) {
        return true;
    }
    p.get("host").is_some_and(JsValue::truthy) && p.get("port").is_some_and(JsValue::truthy)
}

fn egress_artifact_id(proxy_id: &str) -> &str {
    if is_local_egress_id(proxy_id) {
        LOCAL_EGRESS_ID
    } else {
        proxy_id
    }
}

pub fn network_name(proxy_id: &str) -> String {
    let id = proxy_key(egress_artifact_id(proxy_id));
    if id.is_empty() {
        String::new()
    } else {
        format!("kin-eg-{id}")
    }
}

fn bridge_hex(proxy_id: &str) -> String {
    let key = proxy_key(egress_artifact_id(proxy_id));
    let key = key.strip_prefix("px-").unwrap_or(&key);
    key.chars()
        .filter(char::is_ascii_alphanumeric)
        .take(12)
        .collect()
}

pub fn bridge_name(proxy_id: &str) -> String {
    format!("keg{}", bridge_hex(proxy_id))
        .chars()
        .take(15)
        .collect()
}

pub fn chain_name(proxy_id: &str) -> String {
    format!("KEG{}", bridge_hex(proxy_id))
        .chars()
        .take(28)
        .collect()
}

pub fn egress_container_name(proxy_id: &str) -> String {
    format!("kin-cp-egress-{}", proxy_key(proxy_id))
}

pub fn egress_run_dir(project_root: &str, proxy_id: &str) -> String {
    jspath::join(&[project_root, "data", "run", "egress", &proxy_key(proxy_id)])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortPair {
    pub tcp: u32,
    pub dns: u32,
}

fn port_pair_at(slot: u32) -> PortPair {
    PortPair {
        tcp: PORT_BASE + slot * 2,
        dns: PORT_BASE + slot * 2 + 1,
    }
}

pub fn port_hash_slot(proxy_id: &str) -> u32 {
    let s = proxy_key(egress_artifact_id(proxy_id));
    let mut h: u32 = 2_166_136_261;
    for b in s.bytes() {
        h = (h ^ u32::from(b)).wrapping_mul(16_777_619);
    }
    h % PORT_SLOTS
}

pub fn ports_for_proxy(proxy_id: &str) -> PortPair {
    port_pair_at(port_hash_slot(proxy_id))
}

pub fn ports_for_proxy_probing(
    proxy_id: &str,
    taken: impl Fn(PortPair) -> bool,
    max_probe: u32,
) -> Option<PortPair> {
    let base = port_hash_slot(proxy_id);
    let limit = max_probe.clamp(1, PORT_SLOTS);
    (0..limit)
        .map(|p| port_pair_at((base + p) % PORT_SLOTS))
        .find(|pair| !taken(*pair))
}

pub fn shared_network_name(node_id: &str) -> String {
    let id = js_trim(node_id);
    if id.is_empty() {
        SHARED_NETWORK_PREFIX.to_string()
    } else {
        format!("{SHARED_NETWORK_PREFIX}-{id}")
    }
}

pub fn shared_bridge_name(node_id: &str) -> String {
    let id: String = js_trim(node_id)
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(8)
        .collect();
    if id.is_empty() {
        "kegsh".into()
    } else {
        format!("kegsh{id}")
    }
}

pub fn shared_chain_name(node_id: &str) -> String {
    shared_bridge_name(node_id).to_uppercase()
}

pub fn shared_egress_id(node_id: &str) -> String {
    let id = js_trim(node_id);
    if id.is_empty() {
        SHARED_EGRESS_PREFIX.to_string()
    } else {
        format!("{SHARED_EGRESS_PREFIX}-{id}")
    }
}

pub fn is_shared_mode_vm(vm: &JsValue) -> bool {
    trimmed(vm.get("runtime").and_then(|r| r.get("egress_mode"))) == "shared"
}

pub fn slot_network_for_vm(vm: &JsValue) -> String {
    if is_shared_mode_vm(vm) {
        return shared_network_name(&trimmed(vm.get("node_id")));
    }
    let id = vm.get("proxy").and_then(|p| p.get("id"));
    match id {
        Some(v) if v.truthy() => network_name(&v.to_js_string()),
        _ => String::new(),
    }
}
