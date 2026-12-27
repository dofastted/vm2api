//! BOOT: the local slot boot orchestration, step for step after Node's
//! `startVmRuntimeAdmitted` (vm-runtime.mjs:1942-2388), and `reloadSlotWorker` (:976).
//!
//! The decisions come from vm2-slot parts (`recreate::evaluate`, `spec::build_spec`,
//! `runner_image::resolve_runner_image`, `kernel_config::write_worker_files`, S2b identity);
//! this module puts them in Node's order.
//!
//! Safety rules (BOOT, on top of Node):
//! * the slot's exit is only checked or ensured for its bound exit, never rebound
//!   ([`crate::cp_wire::egress`]);
//! * an unpinned KVM runner is never rebuilt for an image change (vm2-slot D10), and a runner that
//!   is rebuilt for another reason keeps the old runner's image ID (D11, via
//!   `resolve_runner_image` with the old container's inspect data);
//! * only an Engine 404 that names the container counts as "no container" (a daemon error stops
//!   the start instead of creating a second container);
//! * only local Docker catalog tags can be pulled, then checked again before replacement.

use crate::cp_wire::host::HostPlane;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use vm2_slot::docker_api::{ContainerDetails, DockerApi, DockerError, ExecRequest, UpdateRequest};
use vm2_slot::docker_engine::{Engine, UnixConnector};
use vm2_slot::env::SlotEnv;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::spec::HostFacts;

fn val(o: &JsObject) -> Value {
    to_serde(&JsValue::Object(o.clone()))
}

fn obj(v: &Value) -> JsObject {
    match from_serde(v) {
        JsValue::Object(o) => o,
        _ => JsObject::new(),
    }
}

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").to_owned()
}

fn fail(code: &str, error: impl Into<String>) -> Value {
    json!({ "ok": false, "code": code, "error": error.into() })
}

/// Node's `{ ok: false, error }` (no code).
fn refuse(error: impl Into<String>) -> Value {
    json!({ "ok": false, "error": error.into() })
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(_) => true,
    }
}

/// What the boot orchestration asks of the host. Production: [`HostBoot`] over the host plane.
pub trait BootHost: Send + Sync {
    /// `resolveSlotRouting(projectRoot)`.
    fn routing(&self) -> Value;
    /// `checkCragLicense(projectRoot, vm, routing)` for the resolved data plane.
    fn check_license(&self, vm: &Value, dataplane: &str) -> Value;
    /// `projectCragUniversalVm(projectRoot, vm)` (kernel-scope licence).
    fn project_universal(&self, vm: &Value);
    /// `inspectInstalledCragEntry(projectRoot, vm)`.
    fn installed_crag_entry(&self, vm: &Value) -> Value;
    /// `probeLocalKvm({ routing })` → `{ ok, accel?, error? }`.
    fn kvm_probe<'a>(&'a self, routing: &'a Value) -> vm2_hostports::BoxFut<'a, Value>;
    /// `materializeResolvedKernel(projectRoot, vm, { uid, gid, routing })`.
    fn layout(&self, vm: &Value, dataplane: &str, uid: Option<u32>, gid: Option<u32>) -> Value;
    /// Sync the host read-only shared store (`<storeDir>/{crag,claude,bin}`) for local
    /// custom-OS (`crag-debian13`) Docker / KVM slots.
    fn sync_shared_store(
        &self,
        _vm: &Value,
        _store_dir: &Path,
        _src_override: Option<&Path>,
        _create_if_missing: bool,
        _allow_previous_claude: bool,
    ) -> Result<(), (String, String)> {
        Ok(())
    }
    /// `ensureSlotClaudeOwnership(home, uid, gid)` (throws → `Err`).
    fn claude_ownership(&self, home: &Path, uid: u32, gid: u32) -> Result<(), String>;
    /// Host facts the container spec reads.
    fn host_facts(&self) -> HostFacts;
    /// `/dev/kvm` exists (kernel.json).
    fn dev_kvm(&self) -> bool;
    /// `getModelPolicy().models` (kernel.json `model_effort`).
    fn model_policy_models(&self) -> Option<Value>;
    /// `process.arch` (`arm64` | `x64`).
    fn process_arch(&self) -> &'static str {
        if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "x64"
        }
    }
    /// `process.getuid() === 0` / `process.getgid()` (run-file modes and owners).
    fn privilege(&self) -> vm2_slot::runfiles::Privilege {
        vm2_slot::runfiles::Privilege::current()
    }
}

/// [`BootHost`] of the process.
pub struct HostBoot(pub Arc<HostPlane>);

/// `cragV2KernelWrapperScript()`.
fn crag_wrapper_ok(wrapper: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    let Ok(md) = std::fs::symlink_metadata(wrapper) else {
        return false;
    };
    md.is_file()
        && md.permissions().mode() & 0o111 != 0
        && std::fs::read_to_string(wrapper).ok()
            == Some(vm2_hostports::node_boot::crag_v2_kernel_wrapper_script())
}

impl BootHost for HostBoot {
    fn routing(&self) -> Value {
        (self.0.routing)()
    }
    fn check_license(&self, vm: &Value, dataplane: &str) -> Value {
        self.0.license.check_license(vm, dataplane, true)
    }
    fn project_universal(&self, vm: &Value) {
        if let Ok(Some(code)) = self.0.license.read_universal_code() {
            let _ = self.0.license.project_local_grant(vm, &code);
        }
    }
    fn installed_crag_entry(&self, vm: &Value) -> Value {
        let ok = self
            .0
            .package
            .env()
            .installed_root(vm)
            .and_then(|root| root.parent().map(|d| d.join("kin-kernel")))
            .is_some_and(|w| crag_wrapper_ok(&w));
        if ok {
            json!({ "ok": true, "wrapper": true })
        } else {
            json!({ "ok": false, "code": "crag_v2_package_missing", "error": "Installed CRAG package or selector is missing" })
        }
    }
    fn kvm_probe<'a>(&'a self, routing: &'a Value) -> vm2_hostports::BoxFut<'a, Value> {
        Box::pin(async move {
            let p = self.0.kvm_probe.probe(routing, false).await;
            json!({ "ok": p.ok, "accel": p.accel, "error": p.error })
        })
    }
    fn layout(&self, vm: &Value, dataplane: &str, uid: Option<u32>, gid: Option<u32>) -> Value {
        self.0.exec_deps_layout(vm, dataplane, uid, gid)
    }
    fn sync_shared_store(
        &self,
        vm: &Value,
        store_dir: &Path,
        src_override: Option<&Path>,
        create_if_missing: bool,
        allow_previous_claude: bool,
    ) -> Result<(), (String, String)> {
        let env = self.0.package.env();
        let arch = env.slot_arch(vm);
        let src = match src_override {
            Some(p) => p.to_path_buf(),
            None => match env.package_root(&arch) {
                Ok(Some(p)) => p,
                Ok(None) => {
                    return Err((
                        "crag_v2_package_missing".into(),
                        "CRAG v2 package missing".into(),
                    ));
                }
                Err(e) => return Err((e, "CRAG 缓存缺少发行清单，请重新拉取".into())),
            },
        };
        vm2_crag::shared_store::sync_shared_store_crag(
            store_dir,
            &arch,
            &src,
            self.0.package.digests(),
            &vm2_crag::shared_store::StoreSyncOptions {
                create_if_missing,
                allow_previous_claude,
                ..Default::default()
            },
        )
        .map_err(|e| (e.code, e.error))?;
        if store_dir.is_dir() {
            let oauth_env = self.0.env.trimmed("KIN_OAUTH_AUTH_BIN");
            let oauth_bin = if !oauth_env.is_empty() {
                PathBuf::from(oauth_env)
            } else {
                self.0.project_root.join("bin").join("kin-oauth-auth")
            };
            let _ = vm2_crag::shared_store::sync_shared_store_guest_bins(
                store_dir,
                &[("kin-oauth-auth", oauth_bin.as_path())],
            );
        }
        Ok(())
    }
    fn claude_ownership(&self, home: &Path, uid: u32, gid: u32) -> Result<(), String> {
        vm2_slot::kernel_config::ensure_slot_claude_ownership(&home.to_string_lossy(), uid, gid)
            .map_err(|e| e.to_string())
    }
    fn host_facts(&self) -> HostFacts {
        crate::cp_wire::slotexec::host_facts(&self.0.project_root, &self.0.env)
    }
    fn dev_kvm(&self) -> bool {
        Path::new(concat!("/dev", "/kvm")).exists()
    }
    fn model_policy_models(&self) -> Option<Value> {
        self.0
            .exec_deps
            .model_policy_models
            .0
            .as_ref()
            .and_then(|f| f())
            .or_else(|| self.0.model_policy_models.read().clone())
    }
}

/// Local (this host's Docker) slots.
pub struct LocalSlots {
    pub project_root: PathBuf,
    pub env: SlotEnv,
    pub engine: Arc<Engine<UnixConnector>>,
    pub identity: Arc<vm2_slot::identity::source::SlotIdentity>,
    pub vm_store: Arc<vm2_slot::vm_file::VmStore>,
    pub host: Arc<dyn BootHost>,
    pub egress: Arc<crate::cp_wire::egress::EgressHost>,
    /// Timestamps written into the worker files.
    pub clock: Arc<dyn vm2_slot::util::Clock>,
    /// Cached mount table of the control-plane container itself (`discoverSelfMounts`), used to
    /// translate container paths (`/opt/vm2api/...`) to host bind sources when `vm2api` runs in
    /// Docker Compose without `VM2API_HOST_ROOT`.
    pub self_mounts: tokio::sync::OnceCell<Vec<vm2_slot::host_path::MountEntry>>,
}

/// Guest logs `kin-kvm-entry` writes into the slot's `kvm/` directory: the qemu serial console
/// (truncated by every container start) and the entry script's own log.
pub const KVM_GUEST_LOGS: [&str; 2] = ["console.log", "entry.log"];

/// H12-GUESTLOG: keep the previous run's guest logs across a boot of a local KVM slot.
/// `kin-kvm-entry` truncates `console.log` on every container start, so the console of a guest
/// whose kernel died was lost by the reboot that recovered it. Right before the container is
/// started, `kvm/console.log` → `console.log.prev` and `kvm/entry.log` → `entry.log.prev` (an
/// older `.prev` is replaced). Best effort: a missing log is skipped, any other failure is a
/// WARN line, and nothing here can fail the boot.
pub fn keep_previous_guest_logs(kvm_dir: &Path, vm_id: &str) {
    for name in KVM_GUEST_LOGS {
        let from = kvm_dir.join(name);
        let to = kvm_dir.join(format!("{name}.prev"));
        match std::fs::rename(&from, &to) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!(vm = %vm_id, file = name, "could not keep the previous guest log: {e}");
            }
        }
    }
}

fn merge(a: Value, b: Value) -> Value {
    let mut a = a;
    if let (Value::Object(x), Value::Object(y)) = (&mut a, b) {
        for (k, v) in y {
            x.insert(k, v);
        }
    }
    a
}

/// `PUBLIC_IP` of vm-runtime.mjs:143 from the slot environment (see
/// [`vm2_slot::docker_engine::public_ip`]).
fn public_ip_of(env: &SlotEnv) -> &str {
    vm2_slot::docker_engine::public_ip(env.get("PUBLIC_HOST"))
}

fn owner_ids(vm: &Value, env: &SlotEnv) -> (Option<u32>, Option<u32>) {
    let o = vm2_slot::owner::slot_runtime_owner(&from_serde(vm), env);
    let c = |x: f64| (x.fract() == 0.0 && x >= 0.0).then_some(x as u32);
    (c(o.uid), c(o.gid))
}

/// `ensureOuterSocks(vm)` (vm-runtime.mjs:790); only the refusal matters to the start path.
fn ensure_outer_socks(vm: &JsValue) -> Result<(), Value> {
    if vm2_slot::naming::is_local_egress_proxy(vm.get("proxy")) {
        return Ok(());
    }
    let wants = vm2_slot::runfiles::vm_wants_outer_socks(vm);
    if vm.get("proxy_required") == Some(&JsValue::Bool(false)) && !wants {
        return Ok(());
    }
    if !wants {
        return Err(refuse("slot SOCKS5 proxy is required"));
    }
    Ok(())
}

/// The three `system/etc` files `computerDockerArgs` mounts and that may be regular files.
const ETC_TARGETS: [&str; 3] = ["os-release", "localtime", "timezone"];

/// `REGULAR_ETC_TARGETS_LABEL` (vm-runtime.mjs:1503).
pub const REGULAR_ETC_TARGETS_LABEL: &str = "org.vm2api.regular-etc-targets";

/// `docker image inspect --format '{{index .Config.Labels "<label>"}}' <image>` (`None` when the
/// image is unknown or the daemon fails, like Node's `res.ok === true` test).
async fn image_label(engine: &Engine<UnixConnector>, image: &str, label: &str) -> Option<String> {
    let path = format!(
        "/images/{}/json",
        vm2_slot::docker_engine::encode_uri_component(image)
    );
    let res = engine
        .request("GET", &path, None, std::time::Duration::from_secs(5))
        .await
        .ok()?;
    if res.status != 200 {
        return None;
    }
    let doc = res.json()?;
    Some(
        doc.get("Config")
            .and_then(|c| c.get("Labels"))
            .and_then(|l| l.get(label))
            .map(JsValue::to_js_string)
            .unwrap_or_default()
            .trim()
            .to_owned(),
    )
}

/// `BASE_ID_FILE` of a legacy KVM runner image (`docker/kin-kvm/kin-kvm-entry:1118`).
pub const KVM_BASE_ID_PATH: &str = "/opt/kin-kvm/base.id";

/// Entry script of a KVM runner image (`docker/kin-kvm/Dockerfile`).
pub(crate) const KVM_ENTRY_PATH: &str = "/usr/local/bin/kin-kvm-entry";

/// Name prefix of the throwaway container [`image_file`] reads an image through.
pub const BASE_PROBE_PREFIX: &str = "kin-vm2-base-probe-";

/// The first regular file of a tar stream (`GET /containers/{id}/archive` of one file).
fn tar_first_file(buf: &[u8]) -> Option<Vec<u8>> {
    let mut at = 0usize;
    while at + 512 <= buf.len() {
        let h = &buf[at..at + 512];
        if h.iter().all(|b| *b == 0) {
            return None;
        }
        let size_field = std::str::from_utf8(&h[124..136]).ok()?;
        let size = u64::from_str_radix(size_field.trim_matches(|c: char| c == '\0' || c == ' '), 8)
            .ok()? as usize;
        let body = at + 512;
        if body + size > buf.len() {
            return None;
        }
        if matches!(h[156], b'0' | 0) {
            return Some(buf[body..body + size].to_vec());
        }
        // pax / GNU long-name headers and directories: skip to the next header.
        at = body + size.div_ceil(512) * 512;
    }
    None
}

/// `/opt/kin-kvm/base.id` of `image` (BOOT overlay guard, vm2-slot D11 at cold boot).
async fn image_base_id(
    engine: &Engine<UnixConnector>,
    image: &str,
) -> Result<Option<String>, DockerError> {
    Ok(image_file(engine, image, KVM_BASE_ID_PATH)
        .await?
        .map(|b| String::from_utf8_lossy(&b).trim().to_owned())
        .filter(|b| !b.is_empty()))
}

/// One file of `image`.
///
/// The Engine API reads files only out of containers, so the file is copied out of a throwaway
/// container that is created from the image but **never started** (no mounts, no network, labelled
/// and named [`BASE_PROBE_PREFIX`]…) and removed again (with its anonymous volumes) whatever the
/// outcome. `Ok(None)` when the image has no such file (a 404 that names the path); any other
/// failure is an error, never "no file".
pub(crate) async fn image_file(
    engine: &Engine<UnixConnector>,
    image: &str,
    file: &str,
) -> Result<Option<Vec<u8>>, DockerError> {
    let name = format!(
        "{BASE_PROBE_PREFIX}{}",
        &vm2_slot::lifecycle::power::uuid_v4().replace('-', "")[..12]
    );
    let body = from_serde(&json!({
        "Image": image,
        "Entrypoint": ["/bin/true"],
        "Cmd": [],
        "NetworkDisabled": true,
        "Labels": { "io.vm2.task": "vm2-kvm-base-probe" },
        "HostConfig": { "NetworkMode": "none" },
    }));
    let id = engine
        .create_container(&name, &body)
        .await
        .map_err(|e| e.into_docker(vm2_slot::docker_engine::Missing::Container))?;
    let path = format!(
        "/containers/{}/archive?path={}",
        vm2_slot::docker_engine::encode_uri_component(&id),
        vm2_slot::docker_engine::encode_uri_component(file)
    );
    let read = engine
        .request("GET", &path, None, std::time::Duration::from_secs(15))
        .await;
    let removed = engine.remove_container(&id, true, true).await;
    let res = read.map_err(|e| e.into_docker(vm2_slot::docker_engine::Missing::Container))?;
    if let Err(e) = removed {
        return Err(e.into_docker(vm2_slot::docker_engine::Missing::Container));
    }
    match res.status {
        200 => Ok(tar_first_file(&res.body)),
        404 if vm2_slot::docker_engine::docker_message(&res).contains(file) => Ok(None),
        s => Err(DockerError::Api {
            status: s,
            message: vm2_slot::docker_engine::docker_message(&res),
        }),
    }
}

fn extract_docker_container_id_from_mountinfo(raw: &str) -> Option<String> {
    for line in raw.lines() {
        let mut rest = line;
        while let Some(pos) = rest.find("/containers/") {
            let after = &rest[pos + "/containers/".len()..];
            if after.len() >= 65
                && after.as_bytes()[64] == b'/'
                && after[..64].bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Some(after[..64].to_ascii_lowercase());
            }
            rest = after;
        }
    }
    None
}

fn self_container_id_from_proc() -> Option<String> {
    let raw = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    extract_docker_container_id_from_mountinfo(&raw)
}

fn path_covered_by_mounts(mounts: &[vm2_slot::host_path::MountEntry], cwd: &str, p: &str) -> bool {
    if p.is_empty() {
        return false;
    }
    let abs = vm2_slot::jscompat_local::path::resolve(cwd, &[p]);
    mounts.iter().any(|e| {
        abs == e.destination || {
            let prefix = if e.destination.ends_with('/') {
                e.destination.clone()
            } else {
                format!("{}/", e.destination)
            };
            abs.starts_with(&prefix)
        }
    })
}

impl LocalSlots {
    fn root(&self) -> String {
        self.project_root.to_string_lossy().to_string()
    }

    fn is_in_container(&self) -> bool {
        Path::new(concat!("/", ".dockerenv")).exists()
            || Path::new("/run/.containerenv").exists()
            || !self.env.trimmed("VM2API_CONTAINER_NAME").is_empty()
    }

    fn host_root_env(&self) -> String {
        let primary = self.env.trimmed("VM2API_HOST_ROOT");
        if primary.is_empty() {
            self.env.trimmed("KIN_HOST_ROOT")
        } else {
            primary
        }
    }

    fn ensure_shared_store_mounted(&self, host: &HostFacts, store_dir: &str) -> Result<(), Value> {
        if !self.is_in_container() {
            return Ok(());
        }
        // When `discover_self_mounts` succeeded with real container mounts, check the actual
        // container mount table rather than `host.host_map` alone: `deploy/install.sh` always
        // writes `VM2API_HOST_ROOT` into `.env`, which injects a synthetic `project_root` entry
        // into `host.host_map` even when an upgraded Compose file is missing `./store`.
        if let Some(mounts) = self.self_mounts.get().filter(|m| !m.is_empty()) {
            if path_covered_by_mounts(mounts, &host.cwd, store_dir) {
                return Ok(());
            }
            return Err(fail(
                "shared_store_not_mounted",
                format!(
                    "shared store directory {store_dir} is not bind-mounted into the control-plane container; bind-mount ./store:{store_dir} (or mount the whole project root with VM2API_HOST_ROOT) in Docker Compose and recreate the control-plane container"
                ),
            ));
        }
        if host.host_map.is_empty() {
            return Ok(());
        }
        if path_covered_by_mounts(&host.host_map, &host.cwd, store_dir) {
            return Ok(());
        }
        Err(fail(
            "shared_store_not_mounted",
            format!(
                "shared store directory {store_dir} is not bind-mounted into the control-plane container; bind-mount ./store:{store_dir} in Docker Compose or set VM2API_HOST_ROOT"
            ),
        ))
    }

    fn active_crag_caps(&self, js: &JsValue, rjs: &JsValue, home: &Path) -> Option<JsValue> {
        if vm2_slot::kind::is_codex_vm(js)
            || vm2_slot::engine::resolve_kernel_dataplane(js, rjs) != Some("crag")
        {
            return None;
        }
        if let Some(manifest) = js
            .get("kernel_installation")
            .and_then(|k| k.get("manifest"))
            .filter(|m| m.truthy())
        {
            return manifest.get("capabilities").filter(|c| c.truthy()).cloned();
        }
        let home_str = home.to_string_lossy();
        if !home_str.is_empty() {
            let installed = vm2_slot::jscompat_local::path::join(&[&home_str, ".kin", "crag-v2"]);
            if let Some(m) = vm2_slot::kernel_config::read_manifest_json_from_dir(&installed) {
                return m.get("capabilities").filter(|c| c.truthy()).cloned();
            }
        }
        vm2_slot::kernel_config::active_crag_manifest_for_slot(
            &self.root(),
            js,
            &home_str,
            &self.env,
            self.host.process_arch(),
        )
        .and_then(|m| m.get("capabilities").filter(|c| c.truthy()).cloned())
    }

    async fn inspect(&self, name: &str) -> Result<Option<ContainerDetails>, Value> {
        match self.engine.inspect(name).await {
            Ok(d) => Ok(Some(d)),
            Err(DockerError::NotFound) => Ok(None),
            Err(e) => Err(fail("docker_unavailable", e.to_string())),
        }
    }

    async fn discover_self_mounts(
        &self,
        project_root: &str,
    ) -> Result<Vec<vm2_slot::host_path::MountEntry>, String> {
        let root = vm2_slot::jscompat_local::path::resolve("/", &[project_root]);
        let prefix = if root.ends_with('/') {
            root.clone()
        } else {
            format!("{root}/")
        };
        let mut candidates = Vec::new();
        let explicit = self.env.trimmed("VM2API_CONTAINER_NAME");
        if !explicit.is_empty() {
            candidates.push(explicit);
        }
        if let Some(cid) = self_container_id_from_proc() {
            if !candidates.contains(&cid) {
                candidates.push(cid);
            }
        }
        let hostname = vm2_cluster::local_status::system_hostname();
        if !hostname.is_empty() && !candidates.contains(&hostname) {
            candidates.push(hostname);
        }
        if !candidates.iter().any(|c| c == "vm2api") {
            candidates.push("vm2api".to_owned());
        }
        for name in candidates {
            let details = match self.engine.inspect(&name).await {
                Ok(d) => d,
                Err(DockerError::NotFound) => continue,
                Err(e) => {
                    tracing::warn!(
                        container = %name,
                        error = %e,
                        "[boot] transient error inspecting control-plane container mounts"
                    );
                    // Fail closed immediately on non-404 Docker errors instead of falling
                    // through to a fallback container name (e.g. a sibling blue/green container)
                    // and poisoning the OnceCell cache with another container's mounts.
                    return Err(e.to_string());
                }
            };
            let Some(mounts_val) = details.inspected.mounts.as_ref() else {
                continue;
            };
            let raw = vm2_slot::jscompat_local::json::stringify(mounts_val);
            let parsed = vm2_slot::host_path::parse_mounts(&raw, "/");
            if parsed
                .iter()
                .any(|m| m.destination == root || m.destination.starts_with(&prefix))
            {
                return Ok(parsed);
            }
        }
        Ok(Vec::new())
    }

    pub(crate) async fn resolve_host_facts(&self) -> Result<HostFacts, Value> {
        let mut host = self.host.host_facts();
        if self.is_in_container() && !host.project_root.is_empty() {
            let host_root = self.host_root_env();
            match self
                .self_mounts
                .get_or_try_init(|| async { self.discover_self_mounts(&host.project_root).await })
                .await
            {
                Ok(mounts) => {
                    if !mounts.is_empty() {
                        host.host_map = vm2_slot::host_path::build_host_map(
                            &host.project_root,
                            &host_root,
                            mounts,
                            &host.cwd,
                        );
                        // `build_host_map` only retains mounts inside `project_root`. When
                        // `KIN_SHARED_STORE_DIR` points to a real bind mount outside
                        // `project_root`, retain matching self-mount entries so `host.host_of`
                        // and `recreate::custom_os_store_mount_matches` translate it accurately.
                        let store_dir = vm2_slot::spec::shared_store_base(&host, &self.env);
                        if !store_dir.is_empty()
                            && !path_covered_by_mounts(&host.host_map, &host.cwd, &store_dir)
                        {
                            let abs_store =
                                vm2_slot::jscompat_local::path::resolve(&host.cwd, &[&store_dir]);
                            let mut extra_added = false;
                            for m in mounts {
                                let covered = abs_store == m.destination || {
                                    let prefix = if m.destination.ends_with('/') {
                                        m.destination.clone()
                                    } else {
                                        format!("{}/", m.destination)
                                    };
                                    abs_store.starts_with(&prefix)
                                };
                                if covered {
                                    host.host_map.push(m.clone());
                                    extra_added = true;
                                }
                            }
                            if extra_added {
                                host.host_map
                                    .sort_by_key(|e| std::cmp::Reverse(e.destination.len()));
                            }
                        }
                    }
                }
                Err(err) => {
                    if host_root.is_empty() {
                        return Err(fail(
                            "docker_unavailable",
                            format!(
                                "failed to inspect control-plane container mounts (set VM2API_HOST_ROOT or retry when Docker is healthy): {err}"
                            ),
                        ));
                    }
                }
            }
        }
        Ok(host)
    }

    /// `runtimePatch(vm, info, extra)` (vm-runtime.mjs:832).
    fn runtime_patch(
        &self,
        vm: &mut Value,
        info: Option<&vm2_slot::naming::InspectInfo>,
        mem: &str,
        extra: Value,
    ) {
        let js = from_serde(vm);
        let kernel = s(vm, "kernel");
        let os = vm2_slot::naming::os_spec_or_default(if kernel.is_empty() {
            "ubuntu-24.04"
        } else {
            &kernel
        });
        let kvm = vm2_slot::kind::is_kvm_runtime(&js);
        let id = s(vm, "id");
        let prev = vm.get("runtime").cloned().unwrap_or_else(|| json!({}));
        let pick = |k: &str| {
            extra
                .get(k)
                .filter(|v| truthy(Some(v)))
                .cloned()
                .or_else(|| prev.get(k).filter(|v| truthy(Some(v))).cloned())
                .unwrap_or(Value::Null)
        };
        let public_ip = public_ip_of(&self.env).to_owned();
        let nonempty = |o: Option<&String>| o.filter(|x| !x.is_empty()).cloned();
        let net = Some(
            self.env
                .get("KIN_VM_NETWORK")
                .unwrap_or_default()
                .to_owned(),
        )
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "bridge".to_owned());
        let mut rt = json!({
            "type": if kvm { "kvm" } else { "docker" },
            "container": info.map(|i| i.name.clone()).filter(|n| !n.is_empty()).unwrap_or_else(|| vm2_slot::naming::container_name(&id)),
            "pid": info.map(|i| i.pid).filter(|p| *p != 0.0 && !p.is_nan()).map_or(Value::Null, |p| json!(p as i64)),
            "stopped": !info.is_some_and(|i| i.running),
            "ip": info.and_then(|i| nonempty(i.ip.as_ref())).unwrap_or(public_ip),
            "network": net,
            "network_mode": info.and_then(|i| nonempty(i.network_mode.as_ref())).unwrap_or_else(|| net.clone()),
            "started_at": info.and_then(|i| nonempty(i.started_at.as_ref())).map(Value::from)
                .or_else(|| extra.get("started_at").filter(|v| truthy(Some(v))).cloned())
                .unwrap_or(Value::Null),
            "image": info.and_then(|i| nonempty(i.image.as_ref())).unwrap_or_else(|| {
                if kvm { vm2_slot::naming::kvm_image_for_kernel(os.key, &self.env) } else { vm2_slot::naming::image_for_kernel(os.key, &self.env) }
            }),
            "hostname": info.and_then(|i| nonempty(i.hostname.as_ref())).unwrap_or_else(|| vm2_slot::naming::display_name(&id)),
            "os": os.pretty,
            "memory": mem,
            "user": vm2_slot::owner::runtime_user(&js, &self.env),
            "worker": extra.get("worker").filter(|v| truthy(Some(v))).cloned()
                .or_else(|| prev.get("worker").filter(|v| truthy(Some(v))).cloned())
                .unwrap_or_else(|| json!("rust")),
            "worker_socket": pick("worker_socket"),
            "worker_run_dir": pick("worker_run_dir"),
            "worker_token_file": pick("worker_token_file"),
            "kernel_socket": pick("kernel_socket"),
            "egress": extra.get("egress").filter(|v| truthy(Some(v))).cloned().unwrap_or_else(|| json!(
                if vm2_slot::naming::is_local_egress_proxy(js.get("proxy")) { "local" } else { "explicit-socks5" })),
            "egress_mode": pick("egress_mode"),
            "shared_ip": pick("shared_ip"),
        });
        if let (Value::Object(r), Value::Object(e)) = (&mut rt, extra) {
            for (k, v) in e {
                r.insert(k, v);
            }
        }
        vm["runtime"] = rt;
    }

    /// `writeWorkerFiles(vm, projectRoot, { transparent: true, routing, accel })` →
    /// `workerRuntimeExtra(worker)`.
    fn worker_files(
        &self,
        vm: &Value,
        routing: &Value,
        accel: Option<&str>,
        network_mode: Option<String>,
        vhost_vsock_usable: bool,
        ipv6_enabled: bool,
    ) -> Result<Value, Value> {
        let root = self.root();
        let models = self
            .host
            .model_policy_models()
            .map(|m| from_serde(&m))
            .and_then(|m| match m {
                JsValue::Object(o) => Some(o),
                _ => None,
            });
        let ctx = vm2_slot::kernel_config::KernelCtx {
            project_root: &root,
            env: &self.env,
            routing_file: None,
            model_policy_models: models.as_ref(),
            process_arch: self.host.process_arch(),
            dev_kvm: self.host.dev_kvm(),
            vhost_vsock_usable: !truthy(vm.get("node_id")) && vhost_vsock_usable,
            crag_claude_version: vm2_hostports::slothost::DEFAULT_CRAG_CLAUDE_VERSION,
            host: vm2_slot::kernel_config::HostShape::default(),
            privilege: self.host.privilege(),
        };
        let js = from_serde(vm);
        let owner = vm2_slot::owner::runtime_file_owner(&js, &self.env);
        let w = vm2_slot::kernel_config::write_worker_files(
            &ctx,
            &js,
            None,
            &vm2_slot::kernel_config::WorkerOpts {
                transparent: Some(true),
                routing: Some(from_serde(routing)),
                accel: accel.map(str::to_owned),
                live_network_mode: network_mode,
                ipv6_enabled,
            },
            owner,
            self.clock.as_ref(),
        )
        .map_err(|e| refuse(e.to_string()))?;
        let p = vm2_slot::naming::slot_paths(&root, &s(vm, "id"), &js, &self.env);
        Ok(json!({
            "worker_socket": p.worker_socket,
            "worker_run_dir": w.run_dir,
            "worker_token_file": p.token,
            "kernel_socket": p.kernel_socket,
        }))
    }

    /// The one place a local slot's container is started (an existing stopped runner, or the one
    /// just created). A local KVM runner first keeps its previous guest logs
    /// ([`keep_previous_guest_logs`]); node slots never start here and Docker slots have none.
    async fn start_container(&self, target: &str, id: &str, local_kvm: bool) -> Result<(), String> {
        if local_kvm {
            keep_previous_guest_logs(&self.project_root.join("vms").join(id).join("kvm"), id);
        }
        self.engine.start(target).await.map_err(|e| e.to_string())
    }

    /// `applyKvmBindChown(name, vm)` (vm-runtime.mjs:822): the runner is root, the guest's user
    /// needs `run/` and `home/` back.
    async fn kvm_bind_chown(&self, name: &str, vm: &Value) -> Result<(), Value> {
        let js = from_serde(vm);
        if !vm2_slot::kind::is_kvm_runtime(&js) {
            return Ok(());
        }
        let owner = vm2_slot::owner::runtime_user(&js, &self.env);
        let req = ExecRequest {
            cmd: vec![
                "chown".into(),
                "-R".into(),
                owner,
                "/slot/run".into(),
                "/slot/home".into(),
            ],
            ..ExecRequest::default()
        };
        match self.engine.exec(name, &req).await {
            Ok(out) if out.exit_code == 0 => Ok(()),
            Ok(out) => {
                let text = String::from_utf8_lossy(if out.stderr.is_empty() {
                    &out.stdout
                } else {
                    &out.stderr
                })
                .trim()
                .to_owned();
                Err(refuse(format!(
                    "kvm bind chown: {}",
                    if text.is_empty() { "failed" } else { &text }
                )))
            }
            Err(e) => Err(refuse(format!("kvm bind chown: {e}"))),
        }
    }

    /// `startVmRuntimeAdmitted(vm, projectRoot, { recreate, routing })` → Node's result object;
    /// `vm` is updated in place like Node's (the caller persists it).
    pub async fn start(&self, vm: &mut Value, recreate: bool) -> Value {
        self.start_with(vm, recreate, false).await
    }

    /// [`Self::start`] with `useInstalledCrag` (vm-runtime.mjs:1913-1948: the kernel installer's
    /// boot and its CRAG rollback boot keep the slot's installed tree; SLOTFIX 12-13).
    pub async fn start_with(
        &self,
        vm: &mut Value,
        recreate: bool,
        use_installed_crag: bool,
    ) -> Value {
        let routing = self.host.routing();
        let rjs = from_serde(&routing);
        let id = s(vm, "id");
        let js_init = from_serde(vm);
        if vm2_slot::kind::uses_host_codex_runtime(&js_init, &self.env) {
            let mut rt = vm
                .get("runtime")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if vm2_slot::kind::is_host_runtime(&js_init) {
                rt.insert("type".into(), json!("host"));
                rt.insert("stopped".into(), json!(false));
            }
            vm["runtime"] = Value::Object(rt);
            return json!({ "ok": true, "host": true, "action": "host-ready", "runtime": vm["runtime"] });
        }
        let is_codex = vm2_slot::kind::is_codex_vm(&js_init);
        let dataplane =
            vm2_slot::engine::resolve_kernel_dataplane(&js_init, &rjs).map(str::to_owned);
        let crag = dataplane.as_deref() == Some("crag");
        // :1948 a CRAG slot running an installed package keeps its tree (no layout); the package
        // must still be there.
        let preserve_crag = crag
            && (use_installed_crag
                || vm
                    .pointer("/kernel_installation/kernel")
                    .and_then(Value::as_str)
                    == Some("crag"));
        if preserve_crag {
            let installed = self.host.installed_crag_entry(vm);
            if installed["ok"] != true {
                return installed;
            }
            if !truthy(vm.get("node_id"))
                && vm2_slot::kind::is_custom_os_slot(
                    &js_init,
                    &vm2_slot::kind::ModeOpts::default(),
                    &self.env,
                )
            {
                let h = match self.resolve_host_facts().await {
                    Ok(h) => h,
                    Err(r) => return r,
                };
                let store_dir_str = if vm2_slot::kind::is_kvm_runtime(&from_serde(vm)) {
                    vm2_slot::spec::shared_store_base(&h, &self.env)
                } else {
                    vm2_slot::spec::shared_store_dir(&h, &self.env, &from_serde(vm))
                };
                let kernel = s(vm, "kernel");
                let auto_create =
                    !store_dir_str.is_empty() && vm2_slot::kind::is_crag_debian13_kernel(&kernel);
                let home_init = self.project_root.join("vms").join(&id).join("cli-home");
                let caps_init = self.active_crag_caps(&js_init, &rjs, &home_init);
                let mode_init = vm2_slot::kind::ModeOpts::default();
                let must_fail_closed = vm2_slot::spec::is_v4_custom_os_docker_slot(
                    &js_init,
                    &rjs,
                    caps_init.as_ref(),
                    &self.env,
                ) || (vm2_slot::kind::is_kvm_runtime(&js_init)
                    && vm2_slot::kind::is_custom_kvm_mode(&js_init, &mode_init, &self.env));
                let store_mount_check = self.ensure_shared_store_mounted(&h, &store_dir_str);
                if must_fail_closed {
                    if let Err(r) = store_mount_check {
                        return r;
                    }
                }
                let store_path = PathBuf::from(&store_dir_str);
                if store_mount_check.is_ok()
                    && !store_dir_str.is_empty()
                    && (std::fs::symlink_metadata(&store_path).is_ok() || auto_create)
                {
                    let installed_dir = home_init.join(".kin").join("crag-v2");
                    let current_store_dir = store_path
                        .exists()
                        .then(|| {
                            vm2_crag::shared_store::resolve_shared_store_crag_current_dir(
                                &store_path,
                            )
                        })
                        .flatten()
                        .filter(|p| p.join("manifest.json").is_file());
                    let mut sync_sources = Vec::new();
                    if use_installed_crag {
                        if installed_dir.exists() {
                            sync_sources.push(installed_dir);
                        }
                    } else {
                        if let Some(cur) = current_store_dir {
                            sync_sources.push(cur);
                        }
                        if installed_dir.exists()
                            && !sync_sources.iter().any(|p| p == &installed_dir)
                        {
                            sync_sources.push(installed_dir);
                        }
                    }
                    if sync_sources.is_empty() {
                        if must_fail_closed {
                            return fail(
                                "crag_v2_package_missing",
                                "Installed CRAG package is missing from slot and shared store",
                            );
                        }
                    } else {
                        let mut last_err: Option<(String, String)> = None;
                        for src_dir in &sync_sources {
                            match self.host.sync_shared_store(
                                vm,
                                &store_path,
                                Some(src_dir),
                                auto_create,
                                true,
                            ) {
                                Ok(()) => {
                                    last_err = None;
                                    break;
                                }
                                Err(err) => {
                                    last_err = Some(err);
                                }
                            }
                        }
                        if let Some((code, err)) = last_err {
                            if must_fail_closed {
                                return fail(&code, err);
                            }
                            tracing::warn!(
                                vm = %id,
                                code = %code,
                                error = %err,
                                "[boot] shared store sync failed on preserve_crag"
                            );
                        }
                    }
                }
            }
        }
        // :1982 licence.
        let licensed = self
            .host
            .check_license(vm, dataplane.as_deref().unwrap_or(""));
        if licensed["ok"] == false {
            return licensed;
        }
        if licensed.pointer("/license/scope").and_then(Value::as_str) == Some("kernel") {
            self.host.project_universal(vm);
        }
        let kvm = vm2_slot::kind::is_kvm_runtime(&from_serde(vm));
        if !kvm {
            if let Err(e) = vm2_slot::capacity::slot_docker_cpus(&from_serde(vm)) {
                return json!({ "ok": false, "status": 400, "code": "invalid_machine", "error": e.to_string() });
            }
        }
        // :1987 accelerator: the record's, else the probe.
        let mut accel = String::new();
        if kvm {
            accel = vm
                .pointer("/runtime/accel")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if accel != "kvm" && accel != "tcg" {
                let p = self.host.kvm_probe(&routing).await;
                if p["ok"] != true {
                    return fail(
                        "kvm_unavailable",
                        p["error"].as_str().unwrap_or("本机不支持 KVM"),
                    );
                }
                accel = p["accel"].as_str().unwrap_or("").to_owned();
            }
        }
        let name = vm2_slot::naming::container_name(&id);
        // :1999-2004 kernel / timezone / locale defaults, memory.
        let mut js = from_serde(vm);
        let prepared = vm2_slot::spec::prepare_for_start(&mut js, None);
        *vm = to_serde(&js);
        let mem = vm2_slot::capacity::slot_memory(&js, &rjs);
        let node = truthy(vm.get("node_id"));
        let pinned = if kvm && !node {
            vm2_slot::naming::pinned_kvm_image(&js)
        } else {
            None
        };
        let native_crag = vm2_slot::naming::native_arm_crag(&js, &rjs, &self.env);
        let image = if kvm {
            vm2_slot::spec::start_image(&js, &self.env).image
        } else {
            vm2_slot::naming::docker_slot_image(&js, &rjs, &self.env)
        };
        if native_crag && s(vm, "kernel") == "archlinux" {
            return fail(
                "slot_image_missing",
                "Arch Linux 缺少 ARM64 镜像，请选择 Debian 或 Ubuntu",
            );
        }
        // :2012 the slot home and its .claude ownership.
        let home = self.project_root.join("vms").join(&id).join("cli-home");
        let _ = std::fs::create_dir_all(&home);
        let (uid, gid) = owner_ids(vm, &self.env);
        if let Err(e) = self
            .host
            .claude_ownership(&home, uid.unwrap_or(0), gid.unwrap_or(0))
        {
            if !kvm {
                return refuse(e);
            }
        }
        // :2020 the bound SOCKS5 exit; :2026 its network (checked / ensured, never rebound).
        if let Err(r) = ensure_outer_socks(&js) {
            return r;
        }
        let pool_config = self.egress.pool_config().await;
        let eg = self.egress.ensure_for_vm(vm, pool_config.as_ref()).await;
        if eg["ok"] != true {
            return eg;
        }
        // :2033 the existing container (a daemon error is not "missing").
        let existing = match self.inspect(&name).await {
            Ok(e) => e,
            Err(r) => return r,
        };
        let guest_arch = if native_crag { "arm64" } else { "amd64" };
        // :2034 a runner's MAC / disk serial back into the record.
        if kvm {
            if let Some(ex) = &existing {
                let mut js = from_serde(vm);
                if vm2_slot::recreate::kvm_machine_backfill(&mut js, Some(&ex.inspected), None) {
                    *vm = to_serde(&js);
                    if let Some(machine) = js.get("machine").cloned() {
                        let _ = self.vm_store.patch(&id, |rec| {
                            let mut m = match rec.get("machine") {
                                Some(JsValue::Object(o)) => o.clone(),
                                _ => JsObject::new(),
                            };
                            if let JsValue::Object(add) = &machine {
                                m.assign(add);
                            }
                            vm2_slot::vm_file::Patch::Assign(JsObject::new().with("machine", m))
                        });
                    }
                }
            }
        }
        // Apply the policy only when reusing the container. A failed replacement image
        // check must leave the old container's restart policy intact.
        let js = from_serde(vm);
        let ensure_restart_policy = async |ex: &ContainerDetails| {
            let policy = vm2_slot::spec::slot_restart_policy(&js, &rjs);
            if ex.inspected.info.restart_policy.as_deref() != Some(policy) {
                let req = UpdateRequest {
                    restart_policy: Some(policy.to_owned()),
                    ..UpdateRequest::default()
                };
                self.engine.update(&name, &req).await?;
            }
            Ok::<_, DockerError>(())
        };
        // :2040-2055 + :2101-2123 the rebuild decision.
        let host = match self.resolve_host_facts().await {
            Ok(h) => h,
            Err(r) => return r,
        };
        let paths = vm2_slot::naming::slot_paths(&self.root(), &id, &js, &self.env);
        let target_id = match &existing {
            Some(ex) if !ex.inspected.info.running && pinned.is_none() => self
                .engine
                .image_id_for_platform(&image, Some(guest_arch))
                .await
                .ok()
                .flatten(),
            _ => None,
        };
        let pre_caps = self.active_crag_caps(&js, &rjs, &home);
        let ctx = vm2_slot::recreate::RecreateCtx {
            op: vm2_slot::recreate::RecreateOp::Start { explicit: recreate },
            vm: &js,
            routing: &rjs,
            env: &self.env,
            host: &host,
            kernel_socket_exists: Path::new(&paths.kernel_socket).exists(),
            license_scope_host: licensed.pointer("/license/scope").and_then(Value::as_str)
                == Some("host"),
            target_image_id: target_id.as_deref(),
            accel: (!accel.is_empty()).then_some(accel.as_str()),
            active_crag_caps: pre_caps.as_ref(),
            cid_claim: vm2_slot::recreate::CidClaim::default(),
        };
        let mut desired = vm2_slot::recreate::Desired::for_vm(&js, &self.env);
        desired.image.image.clone_from(&image);
        let report = match vm2_slot::recreate::evaluate(
            existing.as_ref().map(|e| &e.inspected),
            &desired,
            &ctx,
        ) {
            Ok(r) => r,
            Err(vm2_slot::recreate::RecreateError::CragHostMountInspectFailed) => {
                return fail(
                    "crag_host_mount_inspect_failed",
                    vm2_slot::recreate::RecreateError::CragHostMountInspectFailed.to_string(),
                );
            }
        };
        let replace = report.recreate()
            || (native_crag
                && existing
                    .as_ref()
                    .is_some_and(|ex| ex.inspected.info.image.as_deref() != Some(image.as_str())));
        let accel_extra = if kvm {
            json!({ "accel": accel })
        } else {
            json!({})
        };
        let path_extra = json!({
            "worker_socket": paths.worker_socket,
            "worker_run_dir": paths.run_dir,
            "worker_token_file": paths.token,
            "kernel_socket": paths.kernel_socket,
        });
        // :2057 a live slot is never bounced: no layout, no worker files.
        if let Some(ex) = &existing {
            if ex.inspected.info.running && !replace {
                if let Err(e) = ensure_restart_policy(ex).await {
                    return refuse(e.to_string());
                }
                self.runtime_patch(
                    vm,
                    Some(&ex.inspected.info),
                    &mem,
                    merge(path_extra, accel_extra),
                );
                return json!({ "ok": true, "action": "already-running", "runtime": vm["runtime"] });
            }
        }
        // Overlay guard (vm2-slot D11 at cold boot): an unpinned legacy KVM runner whose container
        // is gone is created from the catalog tag. If the slot already has a guest disk, the tag's
        // `/opt/kin-kvm/base.id` must match `kvm/overlay.id`.
        let mut verified_base_image = None;
        if kvm
            && !node
            && existing.is_none()
            && pinned.is_none()
            && !vm2_slot::kind::is_custom_kvm_mode(
                &js,
                &vm2_slot::kind::ModeOpts::default(),
                &self.env,
            )
        {
            let kvm_dir = self.project_root.join("vms").join(&id).join("kvm");
            if kvm_dir.join("disk.qcow2").exists() {
                let image_id = match self
                    .engine
                    .image_id_for_platform(&image, Some(guest_arch))
                    .await
                {
                    Ok(Some(i)) => i,
                    Ok(None) => {
                        return fail(
                            "slot_image_missing",
                            format!("slot image {image} is not present on this host"),
                        );
                    }
                    Err(e) => return fail("docker_unavailable", e.message),
                };
                let base = match image_base_id(&self.engine, &image_id).await {
                    Ok(b) => b,
                    Err(e) => return fail("docker_unavailable", e.to_string()),
                };
                let overlay_id = std::fs::read_to_string(kvm_dir.join("overlay.id")).ok();
                let overlay_size = std::fs::read_to_string(kvm_dir.join("overlay.size")).ok();
                let state = vm2_slot::recreate::OverlayState {
                    disk_exists: true,
                    overlay_id: overlay_id.as_deref(),
                    overlay_size: overlay_size.as_deref(),
                    image_base_id: base.as_deref(),
                };
                if let Err(e) = vm2_slot::recreate::overlay_guard(&state, false) {
                    return fail("kvm_disk_rebuild_refused", e.to_string());
                }
                verified_base_image = Some(image_id);
            }
        }
        // Fail closed before materializing into container overlayfs if the control-plane
        // container is missing a bind mount covering the shared store directory.
        if !node {
            let pre_mode = vm2_slot::kind::ModeOpts::default();
            let pre_v4_custom_docker = vm2_slot::spec::is_v4_custom_os_docker_slot(
                &js,
                &rjs,
                pre_caps.as_ref(),
                &self.env,
            );
            // If `layout()` will materialize the host CRAG package cache onto a slot currently
            // carrying legacy V3 caps, inspect the incoming package manifest first so we fail
            // closed BEFORE `layout()` writes into ephemeral container overlayfs.
            let pkg_v4_custom_docker =
                if !pre_v4_custom_docker && !is_codex && !preserve_crag && crag && !kvm {
                    let mut probe = js.as_object().cloned().unwrap_or_default();
                    probe.set("id", "");
                    let pkg_caps = vm2_slot::kernel_config::active_crag_manifest_for_slot(
                        &self.root(),
                        &JsValue::Object(probe),
                        "",
                        &self.env,
                        self.host.process_arch(),
                    )
                    .and_then(|m| m.get("capabilities").filter(|c| c.truthy()).cloned());
                    pkg_caps.as_ref().is_some_and(|c| {
                        vm2_slot::spec::is_v4_custom_os_docker_slot(&js, &rjs, Some(c), &self.env)
                    })
                } else {
                    false
                };
            let pre_custom_kvm =
                kvm && vm2_slot::kind::is_custom_kvm_mode(&js, &pre_mode, &self.env);
            if pre_v4_custom_docker || pkg_v4_custom_docker || pre_custom_kvm {
                let store_dir = vm2_slot::spec::shared_store_base(&host, &self.env);
                if let Err(r) = self.ensure_shared_store_mounted(&host, &store_dir) {
                    return r;
                }
            }
        }
        // :2070 the resolved kernel's layout (wrap sample / CRAG tree; Claude slots only).
        if !is_codex && !preserve_crag {
            let dp = dataplane.clone().unwrap_or_else(|| "wrap".into());
            let laid = self.host.layout(vm, &dp, uid, gid);
            if (crag || kvm) && laid["ok"] == false {
                return laid;
            }
        }
        // :2084 a kernel to run (Codex containers run `sleep infinity`, not Claude `kin-kernel`).
        let wrap_kernel = home.join(".kin").join("kin-kernel");
        let kernel_bin = self.env.trimmed("KIN_KERNEL_BIN");
        let mount_kernel = !is_codex && !kernel_bin.is_empty() && Path::new(&kernel_bin).exists();
        if !is_codex && !wrap_kernel.exists() && !mount_kernel {
            return refuse("kin-kernel missing; wrap CLI sample not materialized");
        }
        // Re-check shared store mount and recreate decision after layout() (in case layout
        // upgraded a slot from legacy V3 caps to V4 caps) before touching worker files or
        // removing/starting any existing container.
        let mut replace = replace;
        if !node {
            let post_caps = self.active_crag_caps(&js, &rjs, &home);
            let post_mode = vm2_slot::kind::ModeOpts::default();
            let post_v4_custom_docker = vm2_slot::spec::is_v4_custom_os_docker_slot(
                &js,
                &rjs,
                post_caps.as_ref(),
                &self.env,
            );
            let post_custom_kvm =
                kvm && vm2_slot::kind::is_custom_kvm_mode(&js, &post_mode, &self.env);
            if post_v4_custom_docker || post_custom_kvm {
                let store_dir = vm2_slot::spec::shared_store_base(&host, &self.env);
                if let Err(r) = self.ensure_shared_store_mounted(&host, &store_dir) {
                    return r;
                }
            }
            if !replace && existing.is_some() && post_caps != pre_caps {
                let post_ctx = vm2_slot::recreate::RecreateCtx {
                    op: vm2_slot::recreate::RecreateOp::Start { explicit: recreate },
                    vm: &js,
                    routing: &rjs,
                    env: &self.env,
                    host: &host,
                    kernel_socket_exists: Path::new(&paths.kernel_socket).exists(),
                    license_scope_host: licensed.pointer("/license/scope").and_then(Value::as_str)
                        == Some("host"),
                    target_image_id: target_id.as_deref(),
                    accel: (!accel.is_empty()).then_some(accel.as_str()),
                    active_crag_caps: post_caps.as_ref(),
                    cid_claim: vm2_slot::recreate::CidClaim::default(),
                };
                match vm2_slot::recreate::evaluate(
                    existing.as_ref().map(|e| &e.inspected),
                    &desired,
                    &post_ctx,
                ) {
                    Ok(r) if r.recreate() => replace = true,
                    Ok(_) => {}
                    Err(vm2_slot::recreate::RecreateError::CragHostMountInspectFailed) => {
                        return fail(
                            "crag_host_mount_inspect_failed",
                            vm2_slot::recreate::RecreateError::CragHostMountInspectFailed
                                .to_string(),
                        );
                    }
                }
            }
        }
        // :2093 worker files.
        let worker = match self.worker_files(
            vm,
            &routing,
            kvm.then_some(accel.as_str()),
            None,
            host.vhost_vsock_usable,
            crate::cp_wire::egress::ipv6_enabled(pool_config.as_ref()),
        ) {
            Ok(w) => w,
            Err(r) => return r,
        };
        if let (Some(u), Some(g)) = (uid, gid) {
            let _ = std::os::unix::fs::chown(&home, Some(u), Some(g));
        }
        // Scrub retired 3-OS macOS persona leftovers from Claude/Codex slot fingerprint dir
        // without touching identity.json, hardware.json, qemu-smbios.args, seeds, or OAuth.
        vm2_slot::identity::computer::scrub_retired_persona_files(
            &self
                .project_root
                .join("vms")
                .join(&id)
                .join("kvm")
                .join("fingerprint"),
        );
        // :2145 start the stopped container.
        if let Some(ex) = existing.as_ref().filter(|_| !replace) {
            if let Err(e) = ensure_restart_policy(ex).await {
                return refuse(e.to_string());
            }
            if let Err(e) = self.start_container(&name, &id, kvm && !node).await {
                return refuse(e);
            }
            let info = self
                .inspect(&name)
                .await
                .ok()
                .flatten()
                .map(|d| d.inspected.info);
            if let Err(r) = self.kvm_bind_chown(&name, vm).await {
                return r;
            }
            self.runtime_patch(vm, info.as_ref(), &mem, worker);
            return json!({ "ok": true, "action": "started", "runtime": vm["runtime"] });
        }
        // :2172 a new container: the slot's computer first.
        let mut rec = obj(vm);
        let (computer, _machine_id) = match self.identity.prepare_start(&mut rec) {
            Ok(c) => c,
            Err(e) => {
                let msg = if e.message.is_empty() {
                    "computer identity failed".to_owned()
                } else {
                    e.message
                };
                return refuse(msg);
            }
        };
        *vm = val(&rec);
        let js = from_serde(vm);
        if !kvm && computer.mac.is_empty() {
            return refuse("computer MAC missing");
        }
        // :2188 the image: a pin must be present; a replaced runner keeps its own image (D11);
        // Native ARM64 CRAG guests use a separate tag prepared before replacement.
        let mut choice = match vm2_slot::runner_image::resolve_runner_image(
            self.engine.as_ref(),
            &js,
            &self.env,
            existing.as_ref().map(|ex| &ex.inspected.info),
            None,
        )
        .await
        {
            Ok(c) => c,
            Err(vm2_slot::runner_image::RunnerImageError::PinnedImageMissing { .. }) => {
                return fail("kvm_pinned_image_missing", "槽位锁定的基础镜像不存在");
            }
            Err(e) => return fail("kvm_runner_image_refused", e.to_string()),
        };
        if native_crag {
            choice.image.clone_from(&image);
        }
        // Validate the actual replacement (including inherited and pinned KVM IDs)
        // before removing the only running container. A pull must pass the same check.
        let inspect_image = || {
            self.engine
                .image_id_for_platform(&choice.image, Some(guest_arch))
        };
        let mut local = inspect_image().await;
        if matches!(local, Ok(None))
            && !kvm
            && !node
            && choice.source == vm2_slot::spec::ImageSource::Catalog
            && !vm2_slot::naming::is_sha256_image_id(&choice.image)
        {
            let platform = format!("linux/{guest_arch}");
            if let Err(e) = self
                .engine
                .pull_image_for_platform(&choice.image, Some(&platform))
                .await
            {
                let arch = guest_arch.to_ascii_uppercase();
                return fail(
                    "slot_image_missing",
                    format!("无法拉取 Linux {arch} 镜像 {}: {}", choice.image, e.message),
                );
            }
            local = inspect_image().await;
        }
        match local {
            Ok(Some(now)) if verified_base_image.as_ref().is_some_and(|v| *v != now) => {
                return fail(
                    "kvm_disk_rebuild_refused",
                    "refusing to start the KVM runner: the catalog image changed while its base.id was checked",
                );
            }
            Ok(Some(_)) => {}
            Ok(None) => {
                return fail(
                    "slot_image_missing",
                    format!(
                        "slot image {} is not available for linux/{guest_arch}",
                        choice.image
                    ),
                );
            }
            Err(e) => return fail("docker_unavailable", e.message),
        }
        if let Some(ex) = existing {
            if let Err(e) = self.engine.remove(&ex.id, true).await {
                return fail("slot_container_remove_failed", e.to_string());
            }
        }
        let _ = std::fs::remove_file(&paths.worker_socket);
        let _ = std::fs::remove_file(&paths.kernel_socket);
        if kvm {
            let kvm_dir = self.project_root.join("vms").join(&id).join("kvm");
            let _ = std::fs::DirBuilder::new()
                .recursive(true)
                .mode_compat(0o700)
                .create(&kvm_dir);
            if let (Some(u), Some(g)) = (uid, gid) {
                let _ = std::os::unix::fs::chown(&kvm_dir, Some(u), Some(g));
            }
        }
        // `slotGuestBinMountArgs` (:1480): stage host binaries mounted into the container.
        let helper = self.project_root.join("bin").join("kin-oauth-auth");
        let exists = |p: &Path| p.exists().then(|| p.to_string_lossy().into_owned());
        let staged = (mount_kernel.then(|| kernel_bin.clone()), exists(&helper));
        if staged.0.is_some() || staged.1.is_some() {
            if let Err(e) = vm2_slot::guest_bin::ensure_slot_guest_bin_dir(
                &self.root(),
                staged.0.as_deref(),
                staged.1.as_deref(),
            ) {
                return refuse(e.to_string());
            }
        }
        let etc_dir = Path::new(&computer.dir).join("system").join("etc");
        let regular_etc_targets = if kvm {
            false
        } else {
            image_label(&self.engine, &choice.image, REGULAR_ETC_TARGETS_LABEL)
                .await
                .is_some_and(|v| v == "1")
        };
        let active_crag_caps = self.active_crag_caps(&js, &rjs, &home);
        let mode = vm2_slot::kind::ModeOpts::default();
        let custom_os = vm2_slot::kind::is_custom_os_slot(&js, &mode, &self.env);
        let custom_kvm = kvm && vm2_slot::kind::is_custom_kvm_mode(&js, &mode, &self.env);
        let v4_custom_docker = vm2_slot::spec::is_v4_custom_os_docker_slot(
            &js,
            &rjs,
            active_crag_caps.as_ref(),
            &self.env,
        );
        let mut custom = vm2_slot::spec::CustomFacts::default();
        if !node && (custom_os || custom_kvm) {
            let store_dir = if kvm {
                vm2_slot::spec::shared_store_base(&host, &self.env)
            } else {
                vm2_slot::spec::shared_store_dir(&host, &self.env, &js)
            };
            let store_mount_check = self.ensure_shared_store_mounted(&host, &store_dir);
            if v4_custom_docker || custom_kvm {
                if let Err(r) = store_mount_check {
                    return r;
                }
            }
            let kernel = s(vm, "kernel");
            let auto_create =
                !store_dir.is_empty() && vm2_slot::kind::is_crag_debian13_kernel(&kernel);
            if store_mount_check.is_ok()
                && !store_dir.is_empty()
                && (std::fs::symlink_metadata(&store_dir).is_ok() || auto_create)
            {
                if !preserve_crag && !is_codex && (crag || custom_kvm) {
                    if let Err((code, err)) = self.host.sync_shared_store(
                        vm,
                        Path::new(&store_dir),
                        None,
                        auto_create,
                        false,
                    ) {
                        if v4_custom_docker || custom_kvm {
                            return fail(&code, err);
                        }
                        tracing::warn!(
                            vm = %id,
                            code = %code,
                            error = %err,
                            "[boot] shared store sync failed before container create"
                        );
                    }
                }
                custom.store_dir = Path::new(&store_dir).is_dir();
            }
            custom.managed_settings = Path::new(&computer.dir)
                .join("system")
                .join("etc")
                .join("claude-code")
                .join("managed-settings.d")
                .is_dir();
            if custom_kvm {
                let assets_dir = vm2_slot::spec::crag_debian13_os_dir(&host, &self.env);
                if let Ok(rd) = std::fs::read_dir(&assets_dir) {
                    custom.os_assets = rd
                        .flatten()
                        .filter_map(|e| {
                            e.file_type()
                                .ok()
                                .filter(|t| t.is_file() || t.is_symlink())
                                .map(|_| e.file_name().to_string_lossy().into_owned())
                        })
                        .collect();
                }
                custom.os_assets.sort();
                let kvm_dir = self.project_root.join("vms").join(&id).join("kvm");
                custom.agent_token = match vm2_slot::slot_agent::ensure_slot_agent_token(&kvm_dir) {
                    Ok(tok) => tok,
                    Err(e) => return fail("agent_token_error", e.to_string()),
                };
                custom.vsock_cid = match allocate_custom_vsock_cid(&self.root(), &id, &host, &accel)
                {
                    Ok(cid) => cid,
                    Err((code, msg)) => return fail(&code, msg),
                };
            }
        }
        let slot = vm2_slot::spec::SlotFacts {
            computer_mac: computer.mac.clone(),
            computer_hostname: computer.hostname.clone(),
            wrap_kernel: wrap_kernel.exists(),
            regular_etc_targets,
            etc_regular_files: ETC_TARGETS
                .iter()
                .filter(|f| {
                    std::fs::symlink_metadata(etc_dir.join(f))
                        .is_ok_and(|m| m.file_type().is_file())
                })
                .map(|f| (*f).to_owned())
                .collect(),
            active_crag_caps,
            smbios_args: std::fs::read_to_string(
                self.project_root
                    .join("vms")
                    .join(&id)
                    .join("kvm/fingerprint/qemu-smbios.args"),
            )
            .ok(),
            fallback_uuid: vm2_slot::lifecycle::power::uuid_v4(),
            accel: accel.clone(),
            custom,
            physical_persona: if !kvm && !node && host.linux {
                let fp_dir = Path::new(&computer.dir);
                let (proc_cpuinfo, proc_meminfo) =
                    vm2_slot::spec::ensure_persona_proc_files(fp_dir);
                let is_reg =
                    |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_file());
                vm2_slot::spec::PhysicalPersonaFacts {
                    sys_dmi_id: fp_dir.join("system").join("dmi").join("id").is_dir(),
                    usr_lib_os_release: is_reg(&etc_dir.join("os-release")),
                    etc_timezone: is_reg(&etc_dir.join("timezone")),
                    proc_cpuinfo,
                    proc_meminfo,
                    host_alias: !computer.hostname.trim().is_empty(),
                }
            } else {
                vm2_slot::spec::PhysicalPersonaFacts::default()
            },
        };
        // `dockerSlotUserArgs` (vm-runtime.mjs:1559): a custom-username Docker slot bind-mounts
        // `runtime-etc/{passwd,group}` as `/etc/passwd` / `/etc/group`, so they must exist as
        // regular files before `docker run`; otherwise the daemon creates directories there and
        // runc refuses to mount a directory onto a file (`runtime_start_failed`).
        if !kvm
            && !node
            && vm2_slot::kind::slot_user(&js, &vm2_slot::kind::ModeOpts::default(), &self.env)
                != vm2_slot::kind::DEFAULT_SLOT_USER
        {
            let owner = vm2_slot::owner::slot_runtime_owner(&js, &self.env);
            if let Err(e) = vm2_slot::identity::projection::ensure_docker_slot_passwd_files(
                &self.root(),
                &js,
                &JsValue::from(owner.uid),
                &JsValue::from(owner.gid),
                "",
                "",
                &self.env,
            ) {
                return refuse(e);
            }
        }
        let spec = match vm2_slot::spec::build_spec(&vm2_slot::spec::SpecInput {
            vm: &js,
            routing: &rjs,
            env: &self.env,
            host: &host,
            slot: &slot,
            zone: &prepared.zone,
            image: choice,
        }) {
            Ok(s) => s,
            Err(e) => return refuse(e.to_string()),
        };
        let cid = match self.engine.create(&spec).await {
            Ok(id) => id,
            Err(e) => return refuse(e.to_string()),
        };
        if let Err(e) = self.start_container(&cid, &id, kvm && !node).await {
            return refuse(e);
        }
        let info = self
            .inspect(&name)
            .await
            .ok()
            .flatten()
            .map(|d| d.inspected.info);
        if let Err(r) = self.kvm_bind_chown(&name, vm).await {
            return r;
        }
        self.runtime_patch(
            vm,
            info.as_ref(),
            &mem,
            merge(merge(json!({ "container_id": cid }), accel_extra), worker),
        );
        json!({ "ok": true, "action": "created", "runtime": vm["runtime"] })
    }

    /// `reloadSlotWorker` (see slotexec module docs).
    pub async fn reload(&self, vm: &mut Value) -> Value {
        let js_init = from_serde(vm);
        if vm2_slot::kind::uses_host_codex_runtime(&js_init, &self.env) {
            return json!({ "ok": true, "host": true, "action": "reloaded", "runtime": vm["runtime"], "restart_kernel": true });
        }
        let id = s(vm, "id");
        let name = vm2_slot::naming::container_name(&id);
        let existing = match self.inspect(&name).await {
            Ok(e) => e,
            Err(r) => return r,
        };
        let Some(ex) = existing.filter(|e| e.inspected.info.running) else {
            return self.start(vm, false).await;
        };
        let routing = self.host.routing();
        let rjs = from_serde(&routing);
        let js = from_serde(vm);
        let host = match self.resolve_host_facts().await {
            Ok(h) => h,
            Err(r) => return r,
        };
        let paths = vm2_slot::naming::slot_paths(&self.root(), &id, &js, &self.env);
        let home = self.project_root.join("vms").join(&id).join("cli-home");
        let pre_caps = self.active_crag_caps(&js, &rjs, &home);
        let ctx = vm2_slot::recreate::RecreateCtx {
            op: vm2_slot::recreate::RecreateOp::Reload,
            vm: &js,
            routing: &rjs,
            env: &self.env,
            host: &host,
            kernel_socket_exists: Path::new(&paths.kernel_socket).exists(),
            license_scope_host: false,
            target_image_id: None,
            accel: None,
            active_crag_caps: pre_caps.as_ref(),
            cid_claim: vm2_slot::recreate::CidClaim::default(),
        };
        let desired = vm2_slot::recreate::Desired::for_vm(&js, &self.env);
        match vm2_slot::recreate::evaluate(Some(&ex.inspected), &desired, &ctx) {
            Ok(r) if r.recreate() => {
                let mut out = self.start(vm, true).await;
                if out["ok"] == true {
                    out["action"] = json!("reloaded");
                }
                return out;
            }
            Ok(_) => {}
            Err(e) => return fail("slot_recreate_refused", e.to_string()),
        }
        let pool_config = self.egress.pool_config().await;
        let eg = self.egress.check_for_vm(vm, pool_config.as_ref()).await;
        if eg.get("ok") != Some(&Value::Bool(true)) {
            return eg;
        }
        let worker = match self.worker_files(
            vm,
            &routing,
            None,
            ex.inspected.info.network_mode.clone(),
            host.vhost_vsock_usable,
            crate::cp_wire::egress::ipv6_enabled(pool_config.as_ref()),
        ) {
            Ok(w) => w,
            Err(r) => return r,
        };
        let mem = vm2_slot::capacity::slot_memory(&js, &rjs);
        self.runtime_patch(vm, Some(&ex.inspected.info), &mem, worker);
        json!({ "ok": true, "action": "reloaded", "runtime": vm["runtime"], "restart_kernel": true })
    }
}

trait ModeCompat {
    fn mode_compat(&mut self, mode: u32) -> &mut Self;
}
impl ModeCompat for std::fs::DirBuilder {
    fn mode_compat(&mut self, mode: u32) -> &mut Self {
        use std::os::unix::fs::DirBuilderExt as _;
        self.mode(mode)
    }
}

/// `allocateCid(vm.id)` for a custom-EROFS KVM slot when vhost-vsock is usable.
fn allocate_custom_vsock_cid(
    root_str: &str,
    id: &str,
    host: &HostFacts,
    accel: &str,
) -> Result<Option<u32>, (String, String)> {
    if accel != "kvm" || !host.vhost_vsock_usable {
        return Ok(None);
    }
    let lease_file = vm2_slot::vsock_cid::default_vsock_lease_file(Path::new(root_str));
    let leases = vm2_slot::vsock_cid::CidLeases::new(
        lease_file,
        &vm2_slot::util::SystemClock,
        &vm2_slot::vsock_cid::default_is_pid_alive,
    );
    let outcome = leases
        .allocate(id, None)
        .map_err(|e| ("vsock_cid_error".to_owned(), e.to_string()))?;
    if !outcome.ok() {
        let code = outcome.code().unwrap_or("vsock_cid_error").to_owned();
        let err = outcome
            .0
            .get("error")
            .map(JsValue::to_js_string)
            .unwrap_or_else(|| "failed to allocate vsock CID".to_owned());
        return Err((code, err));
    }
    Ok(outcome
        .cid()
        .and_then(|c| u32::try_from(c).ok())
        .filter(|c| *c >= 1000))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeSet, HashMap};
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;
    use vm2_slot::identity::computer::ComputerTool;
    use vm2_slot::identity::source::{FixedPepper, SlotIdentity};
    use vm2_slot::machine_spec::SystemRandom;
    use vm2_slot::util::FixedClock;
    use vm2_slot::vm_file::VmStore;

    fn uniq_temp_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "vm2-boot-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct UnusedComputerTool;
    impl ComputerTool for UnusedComputerTool {
        fn bin(&self) -> String {
            "/nonexistent/kin-computer".into()
        }
        fn exists(&self) -> bool {
            false
        }
        fn create_flags(&self) -> Option<BTreeSet<String>> {
            None
        }
        fn run(&self, _argv: &[String], _timeout_ms: u64) -> Result<(), String> {
            Err("computer tool should not be invoked when fingerprint dir is seeded".into())
        }
    }

    #[derive(Clone, Debug)]
    struct SyncCall {
        store_dir: PathBuf,
        src_override: Option<PathBuf>,
        create_if_missing: bool,
        allow_previous_claude: bool,
    }

    struct TestBootHost {
        root: PathBuf,
        env: SlotEnv,
        dev_kvm: std::sync::atomic::AtomicBool,
        layout_calls: AtomicUsize,
        sync_calls: StdMutex<Vec<SyncCall>>,
        fail_sync_for: StdMutex<Vec<PathBuf>>,
        fail_all_sync: std::sync::atomic::AtomicBool,
        layout_caps: StdMutex<Option<Value>>,
    }

    impl TestBootHost {
        fn new(root: PathBuf, env: SlotEnv) -> Self {
            Self {
                root,
                env,
                dev_kvm: std::sync::atomic::AtomicBool::new(false),
                layout_calls: AtomicUsize::new(0),
                sync_calls: StdMutex::new(Vec::new()),
                fail_sync_for: StdMutex::new(Vec::new()),
                fail_all_sync: std::sync::atomic::AtomicBool::new(false),
                layout_caps: StdMutex::new(None),
            }
        }
    }

    fn seed_fake_store_claude(store_dir: &Path) {
        let ver_dir = store_dir.join("claude").join("versions").join("2.1.321");
        std::fs::create_dir_all(&ver_dir).unwrap();
        let bin = ver_dir.join("claude");
        if bin.exists() {
            let _ = std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o644));
            let _ = std::fs::remove_file(&bin);
        }
        std::fs::write(&bin, "#!/bin/sh\necho \"2.1.321 (Claude Code)\"\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o555)).unwrap();
        let link = store_dir.join("claude").join("current");
        let _ = std::fs::remove_file(&link);
        symlink("versions/2.1.321/claude", &link).unwrap();
    }

    impl BootHost for TestBootHost {
        fn routing(&self) -> Value {
            json!({
                "inference": {
                    "dataplane": "crag",
                    "crag_kernel_version": "v2"
                }
            })
        }
        fn check_license(&self, _vm: &Value, _dataplane: &str) -> Value {
            json!({ "ok": true, "license": { "scope": "slot" } })
        }
        fn project_universal(&self, _vm: &Value) {}
        fn installed_crag_entry(&self, vm: &Value) -> Value {
            let id = s(vm, "id");
            let wrapper = self
                .root
                .join("vms")
                .join(&id)
                .join("cli-home")
                .join(".kin")
                .join("kin-kernel");
            if wrapper.is_file() {
                json!({ "ok": true, "wrapper": true })
            } else {
                json!({ "ok": false, "code": "crag_v2_package_missing", "error": "missing" })
            }
        }
        fn kvm_probe<'a>(&'a self, _routing: &'a Value) -> vm2_hostports::BoxFut<'a, Value> {
            Box::pin(async { json!({ "ok": false }) })
        }
        fn layout(
            &self,
            vm: &Value,
            _dataplane: &str,
            _uid: Option<u32>,
            _gid: Option<u32>,
        ) -> Value {
            self.layout_calls.fetch_add(1, Ordering::SeqCst);
            let id = s(vm, "id");
            let kin_dir = self
                .root
                .join("vms")
                .join(&id)
                .join("cli-home")
                .join(".kin");
            let crag_dir = kin_dir.join("crag-v2");
            std::fs::create_dir_all(&crag_dir).unwrap();
            let wrapper = kin_dir.join("kin-kernel");
            std::fs::write(
                &wrapper,
                vm2_hostports::node_boot::crag_v2_kernel_wrapper_script(),
            )
            .unwrap();
            std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
            let caps =
                self.layout_caps.lock().unwrap().clone().unwrap_or_else(|| {
                    json!(["headless_claude_bridge_v1", "native_multisession_v1"])
                });
            std::fs::write(
                crag_dir.join("manifest.json"),
                serde_json::to_vec(&json!({
                    "family": "crag",
                    "version": "v2",
                    "arch": "amd64",
                    "cragVersion": "5.1.0",
                    "capabilities": caps,
                    "officialClaude": {
                        "version": "2.1.321",
                        "bundled": true,
                        "path": "claude-code-2.1.321/claude"
                    }
                }))
                .unwrap(),
            )
            .unwrap();
            json!({ "ok": true, "changed": true, "kernel_changed": true })
        }
        fn sync_shared_store(
            &self,
            _vm: &Value,
            store_dir: &Path,
            src_override: Option<&Path>,
            create_if_missing: bool,
            allow_previous_claude: bool,
        ) -> Result<(), (String, String)> {
            self.sync_calls.lock().unwrap().push(SyncCall {
                store_dir: store_dir.to_path_buf(),
                src_override: src_override.map(Path::to_path_buf),
                create_if_missing,
                allow_previous_claude,
            });
            if self.fail_all_sync.load(Ordering::SeqCst)
                || src_override.is_some_and(|p| {
                    self.fail_sync_for
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|bad| bad == p)
                })
            {
                return Err((
                    "crag_v2_store_claude_sync_failed".into(),
                    "injected store sync failure".into(),
                ));
            }
            if create_if_missing || store_dir.exists() {
                seed_fake_store_claude(store_dir);
            }
            Ok(())
        }
        fn claude_ownership(&self, _home: &Path, _uid: u32, _gid: u32) -> Result<(), String> {
            Ok(())
        }
        fn host_facts(&self) -> HostFacts {
            crate::cp_wire::slotexec::host_facts(&self.root, &self.env)
        }
        fn dev_kvm(&self) -> bool {
            self.dev_kvm.load(Ordering::SeqCst)
        }
        fn model_policy_models(&self) -> Option<Value> {
            None
        }
        fn process_arch(&self) -> &'static str {
            "x64"
        }
    }

    struct MockBootDocker {
        task: tokio::task::JoinHandle<()>,
        socket: PathBuf,
        pulls: Arc<StdMutex<Vec<String>>>,
        created_bodies: Arc<StdMutex<Vec<Value>>>,
        removed_ids: Arc<StdMutex<Vec<String>>>,
        started_ids: Arc<StdMutex<Vec<String>>>,
        inspect_fail_counts: Arc<StdMutex<HashMap<String, usize>>>,
    }

    impl Drop for MockBootDocker {
        fn drop(&mut self) {
            self.task.abort();
            let _ = std::fs::remove_file(&self.socket);
        }
    }

    async fn read_http(stream: &mut tokio::net::UnixStream) -> Option<(String, String, Vec<u8>)> {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let head_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            let n = stream.read(&mut tmp).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
        let mut lines = head.split("\r\n");
        let first = lines.next()?;
        let mut parts = first.split_whitespace();
        let method = parts.next()?.to_owned();
        let path = parts.next()?.to_owned();
        let mut content_len = 0usize;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("content-length") {
                    content_len = v.trim().parse().unwrap_or(0);
                }
            }
        }
        let body_start = head_end + 4;
        while buf.len() < body_start + content_len {
            let n = stream.read(&mut tmp).await.ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let body = buf[body_start..(body_start + content_len).min(buf.len())].to_vec();
        Some((method, path, body))
    }

    fn http_resp(status: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    fn create_mounts_to_inspect_mounts(parsed: &Value) -> Value {
        let items = parsed
            .pointer("/HostConfig/Mounts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Value::Array(
            items
                .into_iter()
                .map(|m| {
                    let ro = m.get("ReadOnly").and_then(Value::as_bool).unwrap_or(false);
                    json!({
                        "Type": m.get("Type").cloned().unwrap_or_else(|| json!("bind")),
                        "Source": m.get("Source").cloned().unwrap_or_else(|| json!("")),
                        "Destination": m.get("Target").cloned().unwrap_or_else(|| json!("")),
                        "RW": !ro,
                    })
                })
                .collect(),
        )
    }

    fn start_mock_boot_docker(
        socket: &Path,
        initial_containers: HashMap<String, Value>,
    ) -> MockBootDocker {
        start_mock_boot_docker_with_failures(socket, initial_containers, HashMap::new())
    }

    fn start_mock_boot_docker_with_failures(
        socket: &Path,
        initial_containers: HashMap<String, Value>,
        initial_inspect_failures: HashMap<String, usize>,
    ) -> MockBootDocker {
        let _ = std::fs::remove_file(socket);
        let listener = UnixListener::bind(socket).unwrap();
        let containers = Arc::new(StdMutex::new(initial_containers));
        let pulls = Arc::new(StdMutex::new(Vec::new()));
        let created_bodies = Arc::new(StdMutex::new(Vec::new()));
        let removed_ids = Arc::new(StdMutex::new(Vec::new()));
        let started_ids = Arc::new(StdMutex::new(Vec::new()));
        let inspect_fail_counts = Arc::new(StdMutex::new(initial_inspect_failures));
        let seq = Arc::new(AtomicUsize::new(1));

        let c_bg = containers.clone();
        let pulls_bg = pulls.clone();
        let cb_bg = created_bodies.clone();
        let rm_bg = removed_ids.clone();
        let st_bg = started_ids.clone();
        let fl_bg = inspect_fail_counts.clone();
        let seq_bg = seq.clone();

        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let containers = c_bg.clone();
                let pulls = pulls_bg.clone();
                let created_bodies = cb_bg.clone();
                let removed_ids = rm_bg.clone();
                let started_ids = st_bg.clone();
                let inspect_fail_counts = fl_bg.clone();
                let seq = seq_bg.clone();
                tokio::spawn(async move {
                    let Some((method, path, body)) = read_http(&mut stream).await else {
                        return;
                    };
                    let path_only = path.split('?').next().unwrap_or(&path);
                    let resp = if method == "GET" && path_only.starts_with("/networks/") {
                        let name = path_only.trim_start_matches("/networks/");
                        http_resp(
                            "200 OK",
                            &json!({ "Id": "net-1", "Name": name, "Driver": "bridge" }).to_string(),
                        )
                    } else if method == "POST" && path_only == "/images/create" {
                        pulls.lock().unwrap().push(path.clone());
                        if path.contains("denied-registry") {
                            http_resp("200 OK", "{\"error\":\"registry access denied\"}\n")
                        } else {
                            http_resp("200 OK", "{\"status\":\"Downloaded\"}\n")
                        }
                    } else if method == "GET"
                        && (path_only.starts_with("/images/denied-registry")
                            || (path_only.starts_with("/images/cold-registry")
                                && pulls.lock().unwrap().is_empty()))
                    {
                        http_resp("404 Not Found", r#"{"message":"No such image"}"#)
                    } else if method == "GET"
                        && path_only.starts_with("/images/")
                        && path_only.ends_with("/json")
                    {
                        http_resp(
                            "200 OK",
                            &json!({
                                "Id": "sha256:1111111111111111111111111111111111111111111111111111111111111111",
                                "Os": "linux",
                                "Architecture": if path_only.contains("wrong-arch") { "arm64" } else { "amd64" },
                                "Config": {
                                    "Labels": {
                                        "org.vm2api.regular-etc-targets": "1"
                                    }
                                }
                            })
                            .to_string(),
                        )
                    } else if method == "GET"
                        && path_only.starts_with("/containers/")
                        && path_only.ends_with("/json")
                    {
                        let name = path_only
                            .trim_start_matches("/containers/")
                            .trim_end_matches("/json");
                        let should_fail = {
                            let mut map = inspect_fail_counts.lock().unwrap();
                            if let Some(rem) = map.get_mut(name) {
                                if *rem > 0 {
                                    *rem -= 1;
                                    true
                                } else {
                                    false
                                }
                            } else {
                                false
                            }
                        };
                        if should_fail {
                            http_resp(
                                "500 Internal Server Error",
                                r#"{"message":"transient docker daemon error"}"#,
                            )
                        } else if let Some(doc) = containers.lock().unwrap().get(name).cloned() {
                            http_resp("200 OK", &doc.to_string())
                        } else {
                            http_resp(
                                "404 Not Found",
                                &json!({ "message": format!("No such container: {name}") })
                                    .to_string(),
                            )
                        }
                    } else if method == "POST" && path_only == "/containers/create" {
                        let parsed: Value =
                            serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
                        let cname = path
                            .split("name=")
                            .nth(1)
                            .unwrap_or("")
                            .split('&')
                            .next()
                            .unwrap_or("")
                            .to_owned();
                        let cid = format!("{:064x}", seq.fetch_add(1, Ordering::SeqCst));
                        created_bodies.lock().unwrap().push(parsed.clone());
                        if !cname.is_empty() {
                            let mounts = create_mounts_to_inspect_mounts(&parsed);
                            let hc = parsed
                                .get("HostConfig")
                                .cloned()
                                .unwrap_or_else(|| json!({}));
                            containers.lock().unwrap().insert(
                                cname.clone(),
                                json!({
                                    "Id": cid,
                                    "Name": format!("/{cname}"),
                                    "Image": "sha256:1111111111111111111111111111111111111111111111111111111111111111",
                                    "Config": {
                                        "Image": parsed.get("Image").cloned().unwrap_or(Value::Null),
                                        "Hostname": parsed.get("Hostname").cloned().unwrap_or(Value::Null),
                                        "Labels": parsed.get("Labels").cloned().unwrap_or_else(|| json!({})),
                                        "Env": parsed.get("Env").cloned().unwrap_or_else(|| json!([]))
                                    },
                                    "State": { "Running": true, "Restarting": false, "Pid": 4242, "StartedAt": "2026-04-01T00:00:00Z" },
                                    "HostConfig": {
                                        "NetworkMode": hc.get("NetworkMode").cloned().unwrap_or_else(|| json!("kin-eg-px1")),
                                        "RestartPolicy": hc.get("RestartPolicy").cloned().unwrap_or_else(|| json!({ "Name": "no" })),
                                        "SecurityOpt": hc.get("SecurityOpt").cloned().unwrap_or_else(|| json!([])),
                                        "Init": hc.get("Init").cloned().unwrap_or(Value::Bool(false)),
                                        "CapAdd": hc.get("CapAdd").cloned().unwrap_or_else(|| json!([])),
                                        "CapDrop": hc.get("CapDrop").cloned().unwrap_or_else(|| json!([])),
                                        "Privileged": hc.get("Privileged").cloned().unwrap_or(Value::Bool(false)),
                                        "Tmpfs": hc.get("Tmpfs").cloned().unwrap_or_else(|| json!({}))
                                    },
                                    "Mounts": mounts
                                }),
                            );
                        }
                        http_resp("201 Created", &json!({ "Id": cid }).to_string())
                    } else if method == "POST"
                        && path_only.starts_with("/containers/")
                        && path_only.ends_with("/start")
                    {
                        let id = path_only
                            .trim_start_matches("/containers/")
                            .trim_end_matches("/start")
                            .to_owned();
                        started_ids.lock().unwrap().push(id);
                        b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".to_vec()
                    } else if method == "DELETE" && path_only.starts_with("/containers/") {
                        let id = path_only.trim_start_matches("/containers/").to_owned();
                        removed_ids.lock().unwrap().push(id.clone());
                        containers.lock().unwrap().retain(|_, v| {
                            v.get("Id").and_then(Value::as_str) != Some(id.as_str())
                        });
                        b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".to_vec()
                    } else {
                        http_resp("404 Not Found", r#"{"message":"not found"}"#)
                    };
                    let _ = stream.write_all(&resp).await;
                });
            }
        });
        MockBootDocker {
            task,
            socket: socket.to_path_buf(),
            pulls,
            created_bodies,
            removed_ids,
            started_ids,
            inspect_fail_counts,
        }
    }

    fn seed_container_computer(root: &Path, vm_id: &str, hostname: &str) {
        let fp = root.join("vms").join(vm_id).join("kvm").join("fingerprint");
        let etc = fp.join("system").join("etc");
        let hw = fp.join("system").join("hardware");
        let dmi = fp.join("system").join("dmi").join("id");
        let managed = etc.join("claude-code").join("managed-settings.d");
        std::fs::create_dir_all(&managed).unwrap();
        std::fs::create_dir_all(&hw).unwrap();
        std::fs::create_dir_all(&dmi).unwrap();
        std::fs::write(etc.join("hostname"), format!("{hostname}\n")).unwrap();
        std::fs::write(etc.join("machine-id"), "0123456789abcdef0123456789abcdef\n").unwrap();
        std::fs::write(hw.join("mac"), "02:42:ac:11:00:42\n").unwrap();
    }

    fn crag_debian13_docker_vm(vm_id: &str) -> Value {
        json!({
            "id": vm_id,
            "kernel": "crag-debian13",
            "runtime_type": "docker",
            "dataplane": "crag",
            "crag_kernel_version": "v2",
            "proxy_required": false,
            "proxy": { "id": "px1", "host": "127.0.0.1", "port": 1080 },
            "fingerprint": {
                "username": "fthomas10",
                "hostname": "21cf003wus-945ea0",
                "guest_uid": 1000,
                "guest_gid": 1000
            }
        })
    }

    fn build_local_slots(
        root: &Path,
        env: SlotEnv,
        socket: &Path,
    ) -> (LocalSlots, Arc<TestBootHost>) {
        let engine = Arc::new(Engine::unix(socket, "127.0.0.1"));
        let identity = Arc::new(SlotIdentity::new(
            root.to_string_lossy().to_string(),
            Arc::new(UnusedComputerTool),
            Arc::new(SystemRandom),
            env.clone(),
            Arc::new(FixedPepper("test-pepper".into())),
            Arc::new(FixedClock(1_700_000_000_000)),
        ));
        let host = Arc::new(TestBootHost::new(root.to_path_buf(), env.clone()));
        let slots = LocalSlots {
            project_root: root.to_path_buf(),
            env,
            engine: engine.clone(),
            identity,
            vm_store: Arc::new(VmStore::new(
                root.to_string_lossy().to_string(),
                Arc::new(FixedClock(1_700_000_000_000)),
            )),
            host: host.clone(),
            egress: Arc::new(crate::cp_wire::egress::EgressHost::check_only(engine)),
            clock: Arc::new(FixedClock(1_700_000_000_000)),
            self_mounts: tokio::sync::OnceCell::new(),
        };
        (slots, host)
    }

    fn find_mount<'a>(create_body: &'a Value, target: &str) -> Option<&'a Value> {
        create_body
            .pointer("/HostConfig/Mounts")
            .and_then(Value::as_array)?
            .iter()
            .find(|m| m.get("Target").and_then(Value::as_str) == Some(target))
    }

    #[tokio::test]
    async fn fresh_crag_debian13_docker_slot_pulls_missing_amd64_image() {
        let root = uniq_temp_dir("pull");
        let vm_id = "slot-pull";
        seed_container_computer(&root, vm_id, "21cf003wus-945ea0");
        let sock = root.join("d.sock");
        let mock = start_mock_boot_docker(&sock, HashMap::new());
        let env = SlotEnv::empty().with("KIN_OS_REGISTRY", "cold-registry");
        let (slots, _) = build_local_slots(&root, env, &sock);
        let mut vm = crag_debian13_docker_vm(vm_id);
        let res = slots.start(&mut vm, false).await;
        assert_eq!(res["action"], "created", "{res}");
        assert_eq!(
            mock.pulls.lock().unwrap().as_slice(),
            &[
                "/images/create?fromImage=cold-registry%2Fkin-os-debian%3A13-baked&platform=linux%2Famd64"
            ]
        );
        assert_eq!(
            mock.created_bodies.lock().unwrap()[0]["Image"],
            "cold-registry/kin-os-debian:13-baked"
        );
        assert_eq!(mock.started_ids.lock().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn fresh_local_crag_debian13_docker_slot_syncs_store_mounts_it_and_claude_shell_runs() {
        let root = uniq_temp_dir("fresh");
        let vm_id = "slot-fthomas";
        seed_container_computer(&root, vm_id, "21cf003wus-945ea0");
        let sock = root.join("d.sock");
        let mock = start_mock_boot_docker(&sock, HashMap::new());
        let (slots, host) = build_local_slots(&root, SlotEnv::empty(), &sock);

        assert!(
            !root.join("store").exists(),
            "shared store must start absent to exercise auto-create"
        );
        let mut vm = crag_debian13_docker_vm(vm_id);
        let res = slots.start(&mut vm, false).await;
        assert_eq!(res["ok"], true, "boot failed: {res}");
        assert_eq!(res["action"], "created");

        let syncs = host.sync_calls.lock().unwrap().clone();
        assert_eq!(syncs.len(), 1);
        assert_eq!(syncs[0].store_dir, root.join("store"));
        assert!(syncs[0].src_override.is_none());
        assert!(syncs[0].create_if_missing);

        let bodies = mock.created_bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 1);
        let store_mount = find_mount(&bodies[0], "/opt/kin/store")
            .expect("crag-debian13 Docker slot must mount /opt/kin/store");
        assert_eq!(store_mount["Type"], "bind");
        assert_eq!(
            store_mount["Source"],
            root.join("store").to_string_lossy().as_ref()
        );
        assert_eq!(store_mount["ReadOnly"], true);

        let managed_mount = find_mount(&bodies[0], "/etc/claude-code/managed-settings.d")
            .expect("crag-debian13 Docker slot must mount managed-settings.d when present");
        assert_eq!(managed_mount["ReadOnly"], true);
        assert!(
            bodies[0]
                .pointer("/HostConfig/Tmpfs")
                .and_then(|t| t.get("/run/kin/bridge"))
                .is_some(),
            "crag-debian13 Docker slot must mount /run/kin/bridge tmpfs"
        );
        assert_eq!(mock.started_ids.lock().unwrap().len(), 1);

        // Exercise the exact panel shell launcher used when the user runs `claude` inside the slot.
        let synced_claude = root.join("store").join("claude").join("current");
        let ok_launch = vm2_hostports::shell::panel_shell_launch(
            &synced_claude.to_string_lossy(),
            Some(
                &root
                    .join("vms")
                    .join(vm_id)
                    .join("cli-home")
                    .to_string_lossy(),
            ),
        )
        .unwrap();
        let ok_rc = root.join("ok.rc");
        std::fs::write(&ok_rc, &ok_launch.rc).unwrap();
        let ok_out = std::process::Command::new("bash")
            .arg("-c")
            .arg(format!(
                "source '{}' >/dev/null 2>&1; claude --version",
                ok_rc.display()
            ))
            .env("HOME", root.join("vms").join(vm_id).join("cli-home"))
            .output()
            .unwrap();
        assert!(
            ok_out.status.success(),
            "expected synced claude to succeed, stderr={}",
            String::from_utf8_lossy(&ok_out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&ok_out.stdout).contains("2.1.321 (Claude Code)"),
            "unexpected stdout: {}",
            String::from_utf8_lossy(&ok_out.stdout)
        );

        // Contrast against an unmounted empty store path (reproduces the exact reported failure).
        let missing_claude = root.join("unmounted-store").join("claude").join("current");
        let bad_launch = vm2_hostports::shell::panel_shell_launch(
            &missing_claude.to_string_lossy(),
            Some(
                &root
                    .join("vms")
                    .join(vm_id)
                    .join("cli-home")
                    .to_string_lossy(),
            ),
        )
        .unwrap();
        let bad_rc = root.join("bad.rc");
        std::fs::write(&bad_rc, &bad_launch.rc).unwrap();
        let bad_out = std::process::Command::new("bash")
            .arg("-c")
            .arg(format!(
                "source '{}' >/dev/null 2>&1; claude --version",
                bad_rc.display()
            ))
            .env("HOME", root.join("vms").join(vm_id).join("cli-home"))
            .output()
            .unwrap();
        assert_eq!(bad_out.status.code(), Some(127));
        assert!(
            String::from_utf8_lossy(&bad_out.stderr)
                .contains("原生 Claude Code 未安装，请同步客户端"),
            "unexpected stderr: {}",
            String::from_utf8_lossy(&bad_out.stderr)
        );

        // With the container running and kernel.sock alive, neither an idempotent start nor a
        // reload may spuriously recreate the freshly created container.
        let paths = vm2_slot::naming::slot_paths(
            &root.to_string_lossy(),
            vm_id,
            &from_serde(&vm),
            &SlotEnv::empty(),
        );
        std::fs::create_dir_all(Path::new(&paths.kernel_socket).parent().unwrap()).unwrap();
        std::fs::write(&paths.kernel_socket, b"").unwrap();
        let again = slots.start(&mut vm, false).await;
        assert_eq!(again["ok"], true, "idempotent start failed: {again}");
        assert_eq!(again["action"], "already-running");
        let rel = slots.reload(&mut vm).await;
        assert_eq!(rel["ok"], true, "reload failed: {rel}");
        assert_eq!(rel["action"], "reloaded");
        assert_eq!(
            mock.created_bodies.lock().unwrap().len(),
            1,
            "fresh crag-debian13 container must not be recreated on start/reload"
        );
        assert!(mock.removed_ids.lock().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn stopped_crag_debian13_docker_container_missing_store_mount_is_recreated_with_store_mount()
     {
        let root = uniq_temp_dir("recreate");
        let vm_id = "slot-old";
        seed_container_computer(&root, vm_id, "21cf003wus-945ea0");
        let sock = root.join("d.sock");
        let cname = vm2_slot::naming::container_name(vm_id);
        let old_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let mut initial = HashMap::new();
        initial.insert(
            cname.clone(),
            json!({
                "Id": old_id,
                "Name": format!("/{cname}"),
                "Image": "sha256:1111111111111111111111111111111111111111111111111111111111111111",
                "Config": {
                    "Image": vm2_slot::naming::image_for_kernel("crag-debian13", &SlotEnv::empty()),
                    "Hostname": "21cf003wus-945ea0",
                    "Labels": { "kin.vm.runtime": "docker" },
                    "Env": []
                },
                "State": { "Running": false, "Restarting": false, "Pid": 0 },
                "HostConfig": {
                    "NetworkMode": "kin-eg-px1",
                    // The mock rejects updates, so an early policy change fails this test.
                    "RestartPolicy": { "Name": "unless-stopped" }
                },
                "Mounts": []
            }),
        );
        let mock = start_mock_boot_docker(&sock, initial);
        let denied = SlotEnv::empty().with("KIN_OS_REGISTRY", "denied-registry");
        let (slots, _) = build_local_slots(&root, denied, &sock);
        let mut vm = crag_debian13_docker_vm(vm_id);
        let failed = slots.start(&mut vm, true).await;
        assert_eq!(failed["code"], "slot_image_missing", "{failed}");
        let error = failed["error"].as_str().unwrap();
        assert!(
            error.contains("denied-registry/kin-os-debian:13-baked"),
            "{error}"
        );
        assert!(error.contains("registry access denied"), "{error}");
        assert!(mock.removed_ids.lock().unwrap().is_empty());

        // A successful pull still has to pass the platform check before replacement.
        let wrong = SlotEnv::empty().with("KIN_OS_REGISTRY", "wrong-arch");
        let (slots, _) = build_local_slots(&root, wrong, &sock);
        let mut vm = crag_debian13_docker_vm(vm_id);
        let refused = slots.start(&mut vm, true).await;
        assert_eq!(refused["code"], "slot_image_missing", "{refused}");
        assert_eq!(mock.pulls.lock().unwrap().len(), 2);
        assert!(mock.removed_ids.lock().unwrap().is_empty());

        let (slots, _host) = build_local_slots(&root, SlotEnv::empty(), &sock);

        let mut vm = crag_debian13_docker_vm(vm_id);
        let res = slots.start(&mut vm, false).await;
        assert_eq!(res["ok"], true, "boot failed: {res}");
        assert_eq!(res["action"], "created");
        assert_eq!(mock.pulls.lock().unwrap().len(), 2, "cached image");
        assert_eq!(
            mock.removed_ids.lock().unwrap().as_slice(),
            &[old_id.to_string()],
            "legacy container without /opt/kin/store must be removed"
        );
        let bodies = mock.created_bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 1);
        let store_mount = find_mount(&bodies[0], "/opt/kin/store")
            .expect("recreated container must mount /opt/kin/store");
        assert_eq!(store_mount["ReadOnly"], true);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn preserve_crag_syncs_store_from_installed_dir_without_overwriting_from_package_root() {
        let root = uniq_temp_dir("preserve");
        let vm_id = "slot-pres";
        seed_container_computer(&root, vm_id, "21cf003wus-945ea0");
        let kin_dir = root.join("vms").join(vm_id).join("cli-home").join(".kin");
        let installed_dir = kin_dir.join("crag-v2");
        std::fs::create_dir_all(&installed_dir).unwrap();
        let wrapper = kin_dir.join("kin-kernel");
        std::fs::write(
            &wrapper,
            vm2_hostports::node_boot::crag_v2_kernel_wrapper_script(),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            installed_dir.join("manifest.json"),
            serde_json::to_vec(&json!({
                "family": "crag",
                "version": "v2",
                "arch": "amd64",
                "cragVersion": "5.0.9",
                "capabilities": ["headless_claude_bridge_v1"]
            }))
            .unwrap(),
        )
        .unwrap();

        let sock = root.join("d.sock");
        let mock = start_mock_boot_docker(&sock, HashMap::new());
        let (slots, host) = build_local_slots(&root, SlotEnv::empty(), &sock);

        let mut vm = crag_debian13_docker_vm(vm_id);
        vm["kernel_installation"] = json!({ "kernel": "crag" });
        let res = slots.start_with(&mut vm, false, true).await;
        assert_eq!(res["ok"], true, "boot failed: {res}");
        assert_eq!(
            host.layout_calls.load(Ordering::SeqCst),
            0,
            "preserve_crag must skip layout()"
        );
        let syncs = host.sync_calls.lock().unwrap().clone();
        assert_eq!(
            syncs.len(),
            1,
            "preserve_crag must sync once from installed_dir and NOT overwrite from package_root"
        );
        assert_eq!(
            syncs[0].src_override.as_deref(),
            Some(installed_dir.as_path())
        );
        assert!(syncs[0].create_if_missing);
        assert!(syncs[0].allow_previous_claude);

        let bodies = mock.created_bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 1);
        assert!(
            find_mount(&bodies[0], "/opt/kin/store").is_some(),
            "preserve_crag container must still mount /opt/kin/store:ro"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn docker_compose_self_mounts_translate_store_source_without_host_root_env() {
        let root = uniq_temp_dir("selfmnt");
        let vm_id = "slot-compose";
        seed_container_computer(&root, vm_id, "21cf003wus-945ea0");
        let sock = root.join("d.sock");
        let mut initial = HashMap::new();
        initial.insert(
            "vm2api-self".to_owned(),
            json!({
                "Id": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "Name": "/vm2api-self",
                "Config": { "Labels": {}, "Env": [] },
                "State": { "Running": true, "Restarting": false, "Pid": 1 },
                "HostConfig": { "NetworkMode": "host", "RestartPolicy": { "Name": "unless-stopped" } },
                "Mounts": [
                    {
                        "Type": "bind",
                        "Source": "/host-srv/vm2api/store",
                        "Destination": root.join("store").to_string_lossy()
                    },
                    {
                        "Type": "bind",
                        "Source": "/host-srv/vm2api/vms",
                        "Destination": root.join("vms").to_string_lossy()
                    }
                ]
            }),
        );
        let mock = start_mock_boot_docker(&sock, initial);
        let env = SlotEnv::empty().with("VM2API_CONTAINER_NAME", "vm2api-self");
        let (slots, _host) = build_local_slots(&root, env, &sock);

        let mut vm = crag_debian13_docker_vm(vm_id);
        let res = slots.start(&mut vm, false).await;
        assert_eq!(res["ok"], true, "boot failed: {res}");
        let bodies = mock.created_bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 1);
        let store_mount = find_mount(&bodies[0], "/opt/kin/store")
            .expect("crag-debian13 Docker slot must mount /opt/kin/store");
        assert_eq!(
            store_mount["Source"], "/host-srv/vm2api/store",
            "self-mount discovery must translate container store path to host path"
        );
        assert_eq!(store_mount["ReadOnly"], true);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn transient_docker_inspect_failure_fails_closed_without_poisoning_self_mounts_cache() {
        let root = uniq_temp_dir("selfmnt-retry");
        let vm_id = "slot-retry";
        seed_container_computer(&root, vm_id, "21cf003wus-945ea0");
        let sock = root.join("d.sock");
        let mut initial = HashMap::new();
        initial.insert(
            "vm2api-self".to_owned(),
            json!({
                "Id": "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
                "Name": "/vm2api-self",
                "Config": { "Labels": {}, "Env": [] },
                "State": { "Running": true, "Restarting": false, "Pid": 1 },
                "HostConfig": { "NetworkMode": "host", "RestartPolicy": { "Name": "unless-stopped" } },
                "Mounts": [
                    {
                        "Type": "bind",
                        "Source": "/host-srv/vm2api/store",
                        "Destination": root.join("store").to_string_lossy()
                    },
                    {
                        "Type": "bind",
                        "Source": "/host-srv/vm2api/vms",
                        "Destination": root.join("vms").to_string_lossy()
                    }
                ]
            }),
        );
        // Seed a stale sibling `vm2api` container (missing `./store`, e.g. blue/green rollout)
        // to prove a transient 500 on `VM2API_CONTAINER_NAME=vm2api-self` fails closed immediately
        // instead of falling through and caching the sibling container's mounts.
        initial.insert(
            "vm2api".to_owned(),
            json!({
                "Id": "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccd",
                "Name": "/vm2api",
                "Config": { "Labels": {}, "Env": [] },
                "State": { "Running": true, "Restarting": false, "Pid": 2 },
                "HostConfig": { "NetworkMode": "host", "RestartPolicy": { "Name": "unless-stopped" } },
                "Mounts": [
                    {
                        "Type": "bind",
                        "Source": "/stale-sibling/vms",
                        "Destination": root.join("vms").to_string_lossy()
                    }
                ]
            }),
        );
        // Fail the first inspect of `vm2api-self` with HTTP 500; the second must succeed.
        let mut failures = HashMap::new();
        failures.insert("vm2api-self".to_owned(), 1);
        let mock = start_mock_boot_docker_with_failures(&sock, initial, failures);
        let env = SlotEnv::empty().with("VM2API_CONTAINER_NAME", "vm2api-self");
        let (slots, host) = build_local_slots(&root, env, &sock);

        // First boot encounters transient HTTP 500 and MUST fail closed without creating a
        // container with unmapped container paths AND without caching the failure.
        let mut vm = crag_debian13_docker_vm(vm_id);
        let first = slots.start(&mut vm, false).await;
        assert_eq!(
            first["ok"], false,
            "transient self-mount inspect failure must fail closed: {first}"
        );
        assert_eq!(first["code"], "docker_unavailable");
        assert!(
            mock.created_bodies.lock().unwrap().is_empty(),
            "must not create container with unmapped container paths on transient inspect error"
        );
        assert!(
            host.sync_calls.lock().unwrap().is_empty(),
            "must not sync shared store before self-mounts resolve"
        );
        assert_eq!(host.layout_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            *mock
                .inspect_fail_counts
                .lock()
                .unwrap()
                .get("vm2api-self")
                .unwrap(),
            0
        );

        // Next boot retries self-mount discovery and maps `/opt/kin/store` to `/host-srv/vm2api/store`.
        let res = slots.start(&mut vm, false).await;
        assert_eq!(res["ok"], true, "boot failed after retry: {res}");
        let bodies = mock.created_bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 1);
        let store_mount = find_mount(&bodies[0], "/opt/kin/store")
            .expect("crag-debian13 Docker slot must mount /opt/kin/store");
        assert_eq!(
            store_mount["Source"], "/host-srv/vm2api/store",
            "self-mount discovery must recover after a transient Docker inspect error"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn containerized_control_plane_unmounted_store_fails_closed_for_custom_os() {
        let root = uniq_temp_dir("unmounted-store");
        let vm_id = "slot-unmounted";
        seed_container_computer(&root, vm_id, "21cf003wus-945ea0");
        let sock = root.join("d.sock");

        // Upgraded Docker Compose control plane with ./vms and ./data mounted, but missing ./store.
        let mut initial = HashMap::new();
        initial.insert(
            "vm2api-self".to_owned(),
            json!({
                "Id": "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
                "Name": "/vm2api-self",
                "Config": { "Labels": {}, "Env": [] },
                "State": { "Running": true, "Restarting": false, "Pid": 1 },
                "HostConfig": { "NetworkMode": "host", "RestartPolicy": { "Name": "unless-stopped" } },
                "Mounts": [
                    {
                        "Type": "bind",
                        "Source": "/host-srv/vm2api/vms",
                        "Destination": root.join("vms").to_string_lossy()
                    },
                    {
                        "Type": "bind",
                        "Source": "/host-srv/vm2api/data",
                        "Destination": root.join("data").to_string_lossy()
                    }
                ]
            }),
        );
        // Also seed a stopped legacy container for a second slot to verify we don't delete it.
        let existing_vm_id = "slot-existing";
        seed_container_computer(&root, existing_vm_id, "21cf003wus-945ea1");
        let existing_cname = vm2_slot::naming::container_name(existing_vm_id);
        let existing_cid = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
        initial.insert(
            existing_cname.clone(),
            json!({
                "Id": existing_cid,
                "Name": format!("/{existing_cname}"),
                "Image": "sha256:1111111111111111111111111111111111111111111111111111111111111111",
                "Config": {
                    "Image": vm2_slot::naming::image_for_kernel("crag-debian13", &SlotEnv::empty()),
                    "Hostname": "21cf003wus-945ea1",
                    "Labels": { "kin.vm.runtime": "docker" },
                    "Env": []
                },
                "State": { "Running": false, "Restarting": false, "Pid": 0 },
                "HostConfig": {
                    "NetworkMode": "kin-eg-px1",
                    "RestartPolicy": { "Name": "no" }
                },
                "Mounts": []
            }),
        );

        let mock = start_mock_boot_docker(&sock, initial);
        let env = SlotEnv::empty().with("VM2API_CONTAINER_NAME", "vm2api-self");
        let (slots, host) = build_local_slots(&root, env, &sock);

        // 1. Fresh crag-debian13 Docker slot must fail closed with shared_store_not_mounted
        // without creating a container or writing into ephemeral container overlayfs.
        let mut vm = crag_debian13_docker_vm(vm_id);
        let res = slots.start(&mut vm, false).await;
        assert_eq!(
            res["ok"], false,
            "unmounted store must fail closed for crag-debian13: {res}"
        );
        assert_eq!(res["code"], "shared_store_not_mounted");
        let err_msg = res["error"].as_str().unwrap_or("");
        assert!(
            err_msg.contains("./store") && err_msg.contains("VM2API_HOST_ROOT"),
            "error must guide operator to bind-mount ./store or set VM2API_HOST_ROOT: {err_msg}"
        );
        assert!(mock.created_bodies.lock().unwrap().is_empty());
        assert!(host.sync_calls.lock().unwrap().is_empty());
        assert_eq!(host.layout_calls.load(Ordering::SeqCst), 0);
        assert!(
            !root.join("store").exists(),
            "must not write store into ephemeral container overlayfs"
        );

        // 2. Existing container needing recreate must NOT be removed before failing closed.
        let mut existing_vm = crag_debian13_docker_vm(existing_vm_id);
        let res_existing = slots.start(&mut existing_vm, false).await;
        assert_eq!(res_existing["ok"], false);
        assert_eq!(res_existing["code"], "shared_store_not_mounted");
        assert!(
            mock.removed_ids.lock().unwrap().is_empty(),
            "existing container must not be removed when shared_store_not_mounted fires"
        );

        // 3. preserve_crag path also fails closed before syncing into overlayfs.
        let kin_dir = root.join("vms").join(vm_id).join("cli-home").join(".kin");
        std::fs::create_dir_all(kin_dir.join("crag-v2")).unwrap();
        let wrapper = kin_dir.join("kin-kernel");
        std::fs::write(
            &wrapper,
            vm2_hostports::node_boot::crag_v2_kernel_wrapper_script(),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut pres_vm = crag_debian13_docker_vm(vm_id);
        pres_vm["kernel_installation"] = json!({ "kernel": "crag" });
        let res_pres = slots.start_with(&mut pres_vm, false, true).await;
        assert_eq!(res_pres["ok"], false);
        assert_eq!(res_pres["code"], "shared_store_not_mounted");
        assert!(host.sync_calls.lock().unwrap().is_empty());

        // 3b. custom_kvm (crag-debian13 KVM) slot also fails closed when ./store is unmounted.
        let kvm_id = "slot-unmounted-kvm";
        seed_container_computer(&root, kvm_id, "21cf003wus-945ea3");
        let mut kvm_vm = crag_debian13_docker_vm(kvm_id);
        kvm_vm["runtime_type"] = json!("kvm");
        kvm_vm["runtime"] = json!({ "type": "kvm", "accel": "kvm" });
        let res_kvm = slots.start(&mut kvm_vm, false).await;
        assert_eq!(res_kvm["ok"], false);
        assert_eq!(res_kvm["code"], "shared_store_not_mounted");
        assert!(mock.created_bodies.lock().unwrap().is_empty());

        // 4. Legacy non-custom-OS slot on the same Compose stack is NOT blocked.
        let legacy_id = "slot-ubuntu";
        seed_container_computer(&root, legacy_id, "21cf003wus-945ea2");
        let mut legacy_vm = crag_debian13_docker_vm(legacy_id);
        legacy_vm["kernel"] = json!("ubuntu-24.04");
        let res_legacy = slots.start(&mut legacy_vm, false).await;
        assert_eq!(
            res_legacy["ok"], true,
            "legacy non-custom-OS slot must still start without ./store mount: {res_legacy}"
        );
        assert_eq!(mock.created_bodies.lock().unwrap().len(), 1);

        // 5a. Even with VM2API_HOST_ROOT set (as deploy/install.sh writes to .env), partial
        // self_mounts missing ./store MUST STILL fail closed so writes never go to overlayfs.
        let host_root_partial_env = SlotEnv::empty()
            .with("VM2API_CONTAINER_NAME", "vm2api-self")
            .with("VM2API_HOST_ROOT", "/host-srv/vm2api");
        let (slots_hr_partial, host_hr_partial) =
            build_local_slots(&root, host_root_partial_env, &sock);
        let mut vm_partial = crag_debian13_docker_vm(vm_id);
        let res_partial = slots_hr_partial.start(&mut vm_partial, false).await;
        assert_eq!(
            res_partial["ok"], false,
            "VM2API_HOST_ROOT must NOT bypass unmounted store when self_mounts proves ./store is absent: {res_partial}"
        );
        assert_eq!(res_partial["code"], "shared_store_not_mounted");
        assert!(host_hr_partial.sync_calls.lock().unwrap().is_empty());
        assert_eq!(host_hr_partial.layout_calls.load(Ordering::SeqCst), 0);

        // 5b. Legacy V3 slot on disk upgrading to a V4 package in share/crag/kernels/v2/amd64
        // must fail closed BEFORE layout() when ./store is unmounted.
        let upg_id = "slot-v3-to-v4";
        seed_container_computer(&root, upg_id, "21cf003wus-945ea4");
        let upg_crag = root
            .join("vms")
            .join(upg_id)
            .join("cli-home")
            .join(".kin")
            .join("crag-v2");
        std::fs::create_dir_all(&upg_crag).unwrap();
        std::fs::write(
            upg_crag.join("manifest.json"),
            serde_json::to_vec(&json!({
                "family": "crag",
                "version": "v2",
                "arch": "amd64",
                "capabilities": ["official_full"],
                "officialClaude": {
                    "version": "2.1.321",
                    "bundled": true,
                    "path": "claude-code-2.1.321/claude"
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let pkg_v4_dir = root.join("share/crag/kernels/v2/amd64");
        std::fs::create_dir_all(&pkg_v4_dir).unwrap();
        std::fs::write(
            pkg_v4_dir.join("manifest.json"),
            serde_json::to_vec(&json!({
                "family": "crag",
                "version": "v2",
                "arch": "amd64",
                "capabilities": ["official_full", "headless_claude_bridge_v1"],
                "officialClaude": {
                    "version": "2.1.321",
                    "bundled": true,
                    "path": "claude-code-2.1.321/claude"
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let mut upg_vm = crag_debian13_docker_vm(upg_id);
        let res_upg = slots_hr_partial.start(&mut upg_vm, false).await;
        assert_eq!(
            res_upg["ok"], false,
            "V3->V4 upgrade on unmounted store must fail closed before layout(): {res_upg}"
        );
        assert_eq!(res_upg["code"], "shared_store_not_mounted");
        assert_eq!(
            host_hr_partial.layout_calls.load(Ordering::SeqCst),
            0,
            "layout() must not run and pollute overlayfs before shared_store_not_mounted"
        );

        // 5c. When self_mounts is empty (self-inspect unavailable), VM2API_HOST_ROOT covers
        // <project_root>/store and allows crag-debian13 to start, while an unmounted external
        // KIN_SHARED_STORE_DIR still fails closed.
        let host_root_fallback_env = SlotEnv::empty()
            .with("VM2API_CONTAINER_NAME", "vm2api-unlisted")
            .with("VM2API_HOST_ROOT", "/host-srv/vm2api");
        let (slots_hr, _) = build_local_slots(&root, host_root_fallback_env, &sock);
        let mut vm_ok = crag_debian13_docker_vm(vm_id);
        let res_ok = slots_hr.start(&mut vm_ok, false).await;
        assert_eq!(
            res_ok["ok"], true,
            "VM2API_HOST_ROOT fallback must cover project store when self_mounts is empty: {res_ok}"
        );
        let bodies = mock.created_bodies.lock().unwrap().clone();
        let store_mount = find_mount(&bodies[1], "/opt/kin/store").expect(
            "crag-debian13 must mount /opt/kin/store when VM2API_HOST_ROOT fallback applies",
        );
        assert_eq!(store_mount["Source"], "/host-srv/vm2api/store");

        let ext_unmounted = uniq_temp_dir("ext-store-unmounted");
        let host_root_ext_unmounted = SlotEnv::empty()
            .with("VM2API_CONTAINER_NAME", "vm2api-unlisted")
            .with("VM2API_HOST_ROOT", "/host-srv/vm2api")
            .with("KIN_SHARED_STORE_DIR", &ext_unmounted.to_string_lossy());
        let (slots_ext_fail, _) = build_local_slots(&root, host_root_ext_unmounted, &sock);
        let mut vm_ext_fail = crag_debian13_docker_vm("slot-ext-fail");
        seed_container_computer(&root, "slot-ext-fail", "21cf003wus-945ea5");
        let res_ext_fail = slots_ext_fail.start(&mut vm_ext_fail, false).await;
        assert_eq!(res_ext_fail["ok"], false);
        assert_eq!(res_ext_fail["code"], "shared_store_not_mounted");
        let _ = std::fs::remove_dir_all(&ext_unmounted);

        // 5d. KIN_SHARED_STORE_DIR outside project_root that IS bind-mounted in self_mounts
        // succeeds and translates its host path properly.
        let ext_store = uniq_temp_dir("ext-store-mounted");
        let ext_sock = root.join("d-ext.sock");
        let mut ext_initial = HashMap::new();
        ext_initial.insert(
            "vm2api-ext".to_owned(),
            json!({
                "Id": "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
                "Name": "/vm2api-ext",
                "Config": { "Labels": {}, "Env": [] },
                "State": { "Running": true, "Restarting": false, "Pid": 1 },
                "HostConfig": { "NetworkMode": "host", "RestartPolicy": { "Name": "unless-stopped" } },
                "Mounts": [
                    {
                        "Type": "bind",
                        "Source": "/host-srv/vm2api/vms",
                        "Destination": root.join("vms").to_string_lossy()
                    },
                    {
                        "Type": "bind",
                        "Source": "/host-ext/shared-store",
                        "Destination": ext_store.to_string_lossy()
                    }
                ]
            }),
        );
        let ext_mock = start_mock_boot_docker(&ext_sock, ext_initial);
        let ext_env = SlotEnv::empty()
            .with("VM2API_CONTAINER_NAME", "vm2api-ext")
            .with("KIN_SHARED_STORE_DIR", &ext_store.to_string_lossy());
        let (slots_ext_ok, _) = build_local_slots(&root, ext_env, &ext_sock);
        let ext_vm_id = "slot-ext-ok";
        seed_container_computer(&root, ext_vm_id, "21cf003wus-945ea6");
        let mut vm_ext_ok = crag_debian13_docker_vm(ext_vm_id);
        let res_ext_ok = slots_ext_ok.start(&mut vm_ext_ok, false).await;
        assert_eq!(
            res_ext_ok["ok"], true,
            "external bind-mounted KIN_SHARED_STORE_DIR must succeed: {res_ext_ok}"
        );
        let ext_bodies = ext_mock.created_bodies.lock().unwrap().clone();
        let ext_store_mount = find_mount(&ext_bodies[0], "/opt/kin/store")
            .expect("external KIN_SHARED_STORE_DIR must mount /opt/kin/store");
        assert_eq!(
            ext_store_mount["Source"], "/host-ext/shared-store",
            "external KIN_SHARED_STORE_DIR must translate to its host bind source"
        );
        let _ = std::fs::remove_dir_all(&ext_store);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn stopped_v3_crag_debian13_container_upgraded_to_v4_by_layout_is_recreated_with_store_mount()
     {
        let root = uniq_temp_dir("v3-to-v4-recreate");
        let vm_id = "slot-v3-stopped";
        seed_container_computer(&root, vm_id, "21cf003wus-945ea0");
        // Seed disk manifest with legacy V3 caps so pre-layout evaluate() sees V3.
        let crag_dir = root
            .join("vms")
            .join(vm_id)
            .join("cli-home")
            .join(".kin")
            .join("crag-v2");
        std::fs::create_dir_all(&crag_dir).unwrap();
        std::fs::write(
            crag_dir.join("manifest.json"),
            serde_json::to_vec(&json!({
                "family": "crag",
                "version": "v2",
                "arch": "amd64",
                "capabilities": ["official_full"],
                "officialClaude": {
                    "version": "2.1.321",
                    "bundled": true,
                    "path": "claude-code-2.1.321/claude"
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let sock = root.join("d.sock");
        let cname = vm2_slot::naming::container_name(vm_id);
        let old_id = "abababababababababababababababababababababababababababababababab";
        let seccomp_json = vm2_slot::spec::SeccompProfile::CragV2.json();
        let seccomp_opt = format!(
            "seccomp={}",
            vm2_slot::jscompat_local::json::stringify(seccomp_json)
        );
        let mut initial = HashMap::new();
        initial.insert(
            cname.clone(),
            json!({
                "Id": old_id,
                "Name": format!("/{cname}"),
                "Image": "sha256:1111111111111111111111111111111111111111111111111111111111111111",
                "Config": {
                    "Image": vm2_slot::naming::image_for_kernel("crag-debian13", &SlotEnv::empty()),
                    "Hostname": "21cf003wus-945ea0",
                    "Labels": { "kin.vm.runtime": "docker" },
                    "Env": []
                },
                "State": { "Running": false, "Restarting": false, "Pid": 0 },
                "HostConfig": {
                    "NetworkMode": "kin-eg-px1",
                    "RestartPolicy": { "Name": "no" },
                    "Init": true,
                    "SecurityOpt": [seccomp_opt]
                },
                "Mounts": []
            }),
        );
        let mock = start_mock_boot_docker(&sock, initial);
        let (slots, _host) = build_local_slots(&root, SlotEnv::empty(), &sock);

        // layout() upgrades cli-home/.kin/crag-v2/manifest.json from V3 -> V4.
        // Post-layout recreate re-evaluation MUST replace the stopped V3 container with a V4 one.
        let mut vm = crag_debian13_docker_vm(vm_id);
        let res = slots.start(&mut vm, false).await;
        assert_eq!(res["ok"], true, "boot failed: {res}");
        assert_eq!(
            res["action"], "created",
            "stopped V3 container upgraded to V4 by layout() must be recreated, not started as-is"
        );
        assert_eq!(
            mock.removed_ids.lock().unwrap().as_slice(),
            &[old_id.to_string()],
            "legacy V3 stopped container must be removed after V4 upgrade"
        );
        let bodies = mock.created_bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 1);
        let store_mount = find_mount(&bodies[0], "/opt/kin/store")
            .expect("recreated V4 container must mount /opt/kin/store");
        assert_eq!(store_mount["ReadOnly"], true);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn active_crag_caps_prefers_kernel_installation_manifest_over_disk() {
        let root = uniq_temp_dir("caps-prec");
        let sock = root.join("d.sock");
        let mock = start_mock_boot_docker(&sock, HashMap::new());
        let (slots, _host) = build_local_slots(&root, SlotEnv::empty(), &sock);

        // Case A: Disk manifest has V4 caps, while vm.kernel_installation.manifest has legacy caps.
        let vm_id_a = "slot-prec-legacy";
        seed_container_computer(&root, vm_id_a, "21cf003wus-945ea0");
        let home_a = root.join("vms").join(vm_id_a).join("cli-home");
        let kin_a = home_a.join(".kin");
        std::fs::create_dir_all(kin_a.join("crag-v2")).unwrap();
        let wrapper_a = kin_a.join("kin-kernel");
        std::fs::write(
            &wrapper_a,
            vm2_hostports::node_boot::crag_v2_kernel_wrapper_script(),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper_a, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            kin_a.join("crag-v2").join("manifest.json"),
            serde_json::to_vec(&json!({
                "family": "crag",
                "version": "v2",
                "arch": "amd64",
                "capabilities": ["headless_claude_bridge_v1", "native_multisession_v1"],
                "officialClaude": {
                    "version": "2.1.321",
                    "bundled": true,
                    "path": "claude-code-2.1.321/claude"
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let mut vm_a = crag_debian13_docker_vm(vm_id_a);
        vm_a["kernel_installation"] = json!({
            "kernel": "crag",
            "manifest": {
                "capabilities": ["official_full", "zero"],
                "officialClaude": {
                    "version": "2.1.321",
                    "bundled": true,
                    "path": "claude-code-2.1.321/claude"
                }
            }
        });
        let rjs = from_serde(&slots.host.routing());
        let caps_a = slots.active_crag_caps(&from_serde(&vm_a), &rjs, &home_a);
        assert_eq!(
            caps_a.as_ref().map(to_serde),
            Some(json!(["official_full", "zero"])),
            "vm.kernel_installation.manifest.capabilities must override disk manifest"
        );
        let resolved_a = vm2_hostports::slothost::resolve_active_crag_claude(
            &root.to_string_lossy(),
            &vm_a,
            false,
            vm2_hostports::slothost::DEFAULT_CRAG_CLAUDE_VERSION,
            "x64",
            &SlotEnv::empty(),
        );
        assert!(!resolved_a.custom_os);
        let start_a = slots.start(&mut vm_a, false).await;
        assert_eq!(start_a["ok"], true, "boot failed: {start_a}");
        let body_a = mock.created_bodies.lock().unwrap()[0].clone();
        assert!(
            find_mount(&body_a, "/opt/kin/store").is_none(),
            "boot.rs must agree with slothost.rs and skip /opt/kin/store when kernel_installation.manifest omits headless_claude_bridge_v1"
        );
        let paths_a = vm2_slot::naming::slot_paths(
            &root.to_string_lossy(),
            vm_id_a,
            &from_serde(&vm_a),
            &SlotEnv::empty(),
        );
        std::fs::create_dir_all(Path::new(&paths_a.kernel_socket).parent().unwrap()).unwrap();
        std::fs::write(&paths_a.kernel_socket, b"").unwrap();
        let rel_a = slots.reload(&mut vm_a).await;
        assert_eq!(rel_a["ok"], true, "reload A failed: {rel_a}");
        assert_eq!(rel_a["action"], "reloaded");
        assert!(mock.removed_ids.lock().unwrap().is_empty());

        // Case B: Disk manifest has legacy caps, while vm.kernel_installation.manifest has V4 caps.
        let vm_id_b = "slot-prec-v4";
        seed_container_computer(&root, vm_id_b, "21cf003wus-945ea1");
        let home_b = root.join("vms").join(vm_id_b).join("cli-home");
        let kin_b = home_b.join(".kin");
        std::fs::create_dir_all(kin_b.join("crag-v2")).unwrap();
        let wrapper_b = kin_b.join("kin-kernel");
        std::fs::write(
            &wrapper_b,
            vm2_hostports::node_boot::crag_v2_kernel_wrapper_script(),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper_b, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            kin_b.join("crag-v2").join("manifest.json"),
            serde_json::to_vec(&json!({
                "family": "crag",
                "version": "v2",
                "arch": "amd64",
                "capabilities": ["official_full"],
                "officialClaude": {
                    "version": "2.1.321",
                    "bundled": true,
                    "path": "claude-code-2.1.321/claude"
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let mut vm_b = crag_debian13_docker_vm(vm_id_b);
        vm_b["kernel_installation"] = json!({
            "kernel": "crag",
            "manifest": {
                "capabilities": ["headless_claude_bridge_v1", "native_multisession_v1"],
                "officialClaude": {
                    "version": "2.1.321",
                    "bundled": true,
                    "path": "claude-code-2.1.321/claude"
                }
            }
        });
        let caps_b = slots.active_crag_caps(&from_serde(&vm_b), &rjs, &home_b);
        assert_eq!(
            caps_b.as_ref().map(to_serde),
            Some(json!([
                "headless_claude_bridge_v1",
                "native_multisession_v1"
            ])),
            "vm.kernel_installation.manifest.capabilities must override legacy disk manifest"
        );
        let resolved_b = vm2_hostports::slothost::resolve_active_crag_claude(
            &root.to_string_lossy(),
            &vm_b,
            false,
            vm2_hostports::slothost::DEFAULT_CRAG_CLAUDE_VERSION,
            "x64",
            &SlotEnv::empty(),
        );
        assert!(resolved_b.custom_os);
        let start_b = slots.start(&mut vm_b, false).await;
        assert_eq!(start_b["ok"], true, "boot failed: {start_b}");
        let body_b = mock.created_bodies.lock().unwrap()[1].clone();
        assert!(
            find_mount(&body_b, "/opt/kin/store").is_some(),
            "boot.rs must agree with slothost.rs and mount /opt/kin/store when kernel_installation.manifest has headless_claude_bridge_v1"
        );
        let paths_b = vm2_slot::naming::slot_paths(
            &root.to_string_lossy(),
            vm_id_b,
            &from_serde(&vm_b),
            &SlotEnv::empty(),
        );
        std::fs::create_dir_all(Path::new(&paths_b.kernel_socket).parent().unwrap()).unwrap();
        std::fs::write(&paths_b.kernel_socket, b"").unwrap();
        let rel_b = slots.reload(&mut vm_b).await;
        assert_eq!(rel_b["ok"], true, "reload B failed: {rel_b}");
        assert_eq!(rel_b["action"], "reloaded");
        assert!(mock.removed_ids.lock().unwrap().is_empty());

        // Case C: Slot disk manifest has explicit legacy caps (even without officialClaude),
        // while host package cache has V4 caps — boot.rs and slothost.rs must both pick the
        // slot's installed manifest over the host package cache.
        let vm_id_c = "slot-prec-slot-disk";
        let home_c = root.join("vms").join(vm_id_c).join("cli-home");
        std::fs::create_dir_all(home_c.join(".kin").join("crag-v2")).unwrap();
        std::fs::write(
            home_c.join(".kin").join("crag-v2").join("manifest.json"),
            serde_json::to_vec(&json!({
                "family": "crag",
                "version": "v2",
                "capabilities": ["official_full"]
            }))
            .unwrap(),
        )
        .unwrap();
        let pkg_v4 = root.join("share/crag/kernels/v2/amd64");
        std::fs::create_dir_all(&pkg_v4).unwrap();
        std::fs::write(
            pkg_v4.join("manifest.json"),
            serde_json::to_vec(&json!({
                "family": "crag",
                "version": "v2",
                "arch": "amd64",
                "capabilities": ["headless_claude_bridge_v1"],
                "officialClaude": {
                    "version": "2.1.321",
                    "bundled": true,
                    "path": "claude-code-2.1.321/claude"
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let vm_c = crag_debian13_docker_vm(vm_id_c);
        let caps_c = slots.active_crag_caps(&from_serde(&vm_c), &rjs, &home_c);
        assert_eq!(
            caps_c.as_ref().map(to_serde),
            Some(json!(["official_full"]))
        );
        let resolved_c = vm2_hostports::slothost::resolve_active_crag_claude(
            &root.to_string_lossy(),
            &vm_c,
            false,
            vm2_hostports::slothost::DEFAULT_CRAG_CLAUDE_VERSION,
            "x64",
            &SlotEnv::empty(),
        );
        assert!(!resolved_c.custom_os);
        assert!(!vm2_slot::spec::is_v4_custom_os_docker_slot(
            &from_serde(&vm_c),
            &rjs,
            caps_c.as_ref(),
            &SlotEnv::empty(),
        ));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn preserve_crag_falls_back_from_corrupt_store_to_installed_dir_and_fails_closed_on_store_error()
     {
        let root = uniq_temp_dir("preserve-fallback");
        let vm_id = "slot-pres-fb";
        seed_container_computer(&root, vm_id, "21cf003wus-945ea0");
        let kin_dir = root.join("vms").join(vm_id).join("cli-home").join(".kin");
        let installed_dir = kin_dir.join("crag-v2");
        std::fs::create_dir_all(&installed_dir).unwrap();
        let wrapper = kin_dir.join("kin-kernel");
        std::fs::write(
            &wrapper,
            vm2_hostports::node_boot::crag_v2_kernel_wrapper_script(),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            installed_dir.join("manifest.json"),
            serde_json::to_vec(&json!({
                "family": "crag",
                "version": "v2",
                "arch": "amd64",
                "cragVersion": "5.0.9",
                "capabilities": ["headless_claude_bridge_v1"]
            }))
            .unwrap(),
        )
        .unwrap();

        // Seed a store/crag/current whose manifest exists but whose sync fails (simulating corrupt files).
        let bad_store_ver = root
            .join("store")
            .join("crag")
            .join("versions")
            .join("5.0.8");
        std::fs::create_dir_all(&bad_store_ver).unwrap();
        std::fs::write(bad_store_ver.join("manifest.json"), b"{}").unwrap();
        symlink(
            "versions/5.0.8",
            root.join("store").join("crag").join("current"),
        )
        .unwrap();
        let bad_store_canon = std::fs::canonicalize(&bad_store_ver).unwrap();

        let sock = root.join("d.sock");
        let mock = start_mock_boot_docker(&sock, HashMap::new());
        let (slots, host) = build_local_slots(&root, SlotEnv::empty(), &sock);
        host.fail_sync_for
            .lock()
            .unwrap()
            .push(bad_store_ver.clone());
        host.fail_sync_for.lock().unwrap().push(bad_store_canon);

        let mut vm = crag_debian13_docker_vm(vm_id);
        vm["kernel_installation"] = json!({ "kernel": "crag" });
        let res = slots.start_with(&mut vm, false, false).await;
        assert_eq!(
            res["ok"], true,
            "fallback to installed_dir must succeed: {res}"
        );
        let syncs = host.sync_calls.lock().unwrap().clone();
        assert_eq!(
            syncs.len(),
            2,
            "must try current_store_dir then fall back to installed_dir"
        );
        assert_eq!(
            syncs[1].src_override.as_deref(),
            Some(installed_dir.as_path())
        );

        // Now fail all store syncs on a fresh crag-debian13 Docker slot -> MUST fail closed
        // without creating a broken container missing /opt/kin/store.
        let vm_id_fail = "slot-fail-closed";
        seed_container_computer(&root, vm_id_fail, "21cf003wus-945ea1");
        host.fail_all_sync.store(true, Ordering::SeqCst);
        let mut vm_fail = crag_debian13_docker_vm(vm_id_fail);
        let fail_res = slots.start(&mut vm_fail, false).await;
        assert_eq!(
            fail_res["ok"], false,
            "broken store sync must fail closed: {fail_res}"
        );
        assert_eq!(fail_res["code"], "crag_v2_store_claude_sync_failed");
        assert_eq!(
            mock.created_bodies.lock().unwrap().len(),
            1,
            "failed crag-debian13 Docker slot must not create a container without /opt/kin/store"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn crag_debian13_with_explicit_legacy_caps_does_not_recreate_loop() {
        let root = uniq_temp_dir("legacy-caps");
        let vm_id = "slot-legacy-caps";
        seed_container_computer(&root, vm_id, "21cf003wus-945ea0");
        let sock = root.join("d.sock");
        let mock = start_mock_boot_docker(&sock, HashMap::new());
        let (slots, host) = build_local_slots(&root, SlotEnv::empty(), &sock);
        *host.layout_caps.lock().unwrap() = Some(json!(["official_full"]));

        let mut vm = crag_debian13_docker_vm(vm_id);
        let res = slots.start(&mut vm, false).await;
        assert_eq!(res["ok"], true, "boot failed: {res}");
        let bodies = mock.created_bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 1);
        assert!(
            find_mount(&bodies[0], "/opt/kin/store").is_none(),
            "explicit non-V4 caps must not mount /opt/kin/store"
        );

        // Reload must see the same explicit caps and NOT trigger CustomOsStoreMountMissing!
        let paths = vm2_slot::naming::slot_paths(
            &root.to_string_lossy(),
            vm_id,
            &from_serde(&vm),
            &SlotEnv::empty(),
        );
        std::fs::create_dir_all(Path::new(&paths.kernel_socket).parent().unwrap()).unwrap();
        std::fs::write(&paths.kernel_socket, b"").unwrap();
        let rel = slots.reload(&mut vm).await;
        assert_eq!(rel["ok"], true, "reload failed: {rel}");
        assert_eq!(rel["action"], "reloaded");
        assert_eq!(
            mock.created_bodies.lock().unwrap().len(),
            1,
            "reload must not recreate loop on explicit non-V4 caps"
        );
        assert!(mock.removed_ids.lock().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn container_slot_on_an_ipv6_exit_starts_and_reloads_only_while_ipv6_is_on() {
        let root = uniq_temp_dir("ipv6-exit");
        let vm_id = "slot-v6";
        seed_container_computer(&root, vm_id, "21cf003wus-945ea0");
        let sock = root.join("d.sock");
        let mock = start_mock_boot_docker(&sock, HashMap::new());
        let (mut slots, _host) = build_local_slots(&root, SlotEnv::empty(), &sock);
        let ipv6 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let switch = ipv6.clone();
        slots.egress = Arc::new(crate::cp_wire::egress::EgressHost {
            engine: slots.engine.clone(),
            exec: None,
            pool_config: Some(Arc::new(move || {
                let on = switch.load(Ordering::SeqCst);
                Box::pin(async move {
                    Some(vm2_slot::jscompat_local::json::JsObject::new().with("ipv6_enabled", on))
                })
            })),
        });
        let mut vm = crag_debian13_docker_vm(vm_id);
        vm["proxy"]["host"] = json!("2001:db8::1");

        let refused = slots.start(&mut vm, false).await;
        assert_eq!(refused["error"], "ipv6_disabled", "{refused}");
        assert!(mock.created_bodies.lock().unwrap().is_empty());

        ipv6.store(true, Ordering::SeqCst);
        let started = slots.start(&mut vm, false).await;
        assert_eq!(started["action"], "created", "{started}");
        let paths = vm2_slot::naming::slot_paths(
            &root.to_string_lossy(),
            vm_id,
            &from_serde(&vm),
            &SlotEnv::empty(),
        );
        std::fs::create_dir_all(Path::new(&paths.kernel_socket).parent().unwrap()).unwrap();
        std::fs::write(&paths.kernel_socket, b"").unwrap();
        let reloaded = slots.reload(&mut vm).await;
        assert_eq!(reloaded["action"], "reloaded", "{reloaded}");

        ipv6.store(false, Ordering::SeqCst);
        let refused = slots.reload(&mut vm).await;
        assert_eq!(refused["error"], "ipv6_disabled", "{refused}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mountinfo_extracts_64_hex_docker_container_id() {
        let sample = "512 480 259:2 /var/lib/docker/containers/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/hostname /etc/hostname rw,relatime - ext4 /dev/nvme0n1p2 rw\n";
        assert_eq!(
            extract_docker_container_id_from_mountinfo(sample).as_deref(),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
        assert_eq!(
            extract_docker_container_id_from_mountinfo("1 2 0:1 / / rw - tmpfs tmpfs rw\n"),
            None
        );
    }

    #[test]
    fn worker_files_keep_vsock_port_for_local_kvm_start_and_reload() {
        let root = uniq_temp_dir("worker-vsock");
        let (slots, host) = build_local_slots(&root, SlotEnv::empty(), &root.join("d.sock"));
        host.dev_kvm.store(true, Ordering::SeqCst);
        let mut vm = crag_debian13_docker_vm("slot-vsock");
        vm["runtime_type"] = json!("kvm");
        vm["runtime"] = json!({ "type": "kvm", "accel": "kvm" });
        let config = root.join("vms/slot-vsock/run/kernel.json");
        for accel in [Some("kvm"), None] {
            slots
                .worker_files(&vm, &host.routing(), accel, None, true, false)
                .unwrap();
            let kernel: Value = serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
            assert_eq!(kernel["listen_vsock_port"], 7070);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn allocate_custom_vsock_cid_leases_a_cid_only_when_vhost_vsock_is_usable() {
        let tmp = uniq_temp_dir("custom-vsock-cid");
        let root_str = tmp.to_string_lossy().to_string();
        let mut host = HostFacts {
            project_root: root_str.clone(),
            cwd: "/".into(),
            host_map: Vec::new(),
            running_as_root: false,
            gid: 1000,
            seccomp_dir: String::new(),
            linux: true,
            apparmor_enabled: false,
            userns_restricted: false,
            vhost_vsock_usable: true,
            vsock_device: true,
            lxcfs_files: false,
            sys_dmi_id: false,
            kernel_bin: false,
            oauth_helper: false,
        };
        let cid = allocate_custom_vsock_cid(&root_str, "vm-custom-1", &host, "kvm").unwrap();
        assert!(cid.is_some_and(|c| c >= 1000));
        assert_eq!(
            allocate_custom_vsock_cid(&root_str, "vm-custom-2", &host, "tcg").unwrap(),
            None
        );
        host.vhost_vsock_usable = false;
        assert_eq!(
            allocate_custom_vsock_cid(&root_str, "vm-custom-3", &host, "kvm").unwrap(),
            None
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
