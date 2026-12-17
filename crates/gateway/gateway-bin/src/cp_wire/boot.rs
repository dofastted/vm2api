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
//! * a missing slot image is refused, never pulled (I1b-03).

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

/// Name prefix of the throwaway container [`image_base_id`] reads an image through.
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
///
/// The Engine API reads files only out of containers, so the file is copied out of a throwaway
/// container that is created from the image but **never started** (no mounts, no network, labelled
/// and named [`BASE_PROBE_PREFIX`]…) and removed again (with its anonymous volumes) whatever the
/// outcome. `Ok(None)` when the image has no such file (a 404 that names the path); any other
/// failure is an error, never "no base".
async fn image_base_id(
    engine: &Engine<UnixConnector>,
    image: &str,
) -> Result<Option<String>, DockerError> {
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
        vm2_slot::docker_engine::encode_uri_component(KVM_BASE_ID_PATH)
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
        200 => Ok(tar_first_file(&res.body)
            .map(|b| String::from_utf8_lossy(&b).trim().to_owned())
            .filter(|b| !b.is_empty())),
        404 if vm2_slot::docker_engine::docker_message(&res).contains(KVM_BASE_ID_PATH) => Ok(None),
        s => Err(DockerError::Api {
            status: s,
            message: vm2_slot::docker_engine::docker_message(&res),
        }),
    }
}

impl LocalSlots {
    fn root(&self) -> String {
        self.project_root.to_string_lossy().to_string()
    }

    async fn inspect(&self, name: &str) -> Result<Option<ContainerDetails>, Value> {
        match self.engine.inspect(name).await {
            Ok(d) => Ok(Some(d)),
            Err(DockerError::NotFound) => Ok(None),
            Err(e) => Err(fail("docker_unavailable", e.to_string())),
        }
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
            vhost_vsock_usable: false,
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
                ipv6_enabled: false,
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
        let image = vm2_slot::spec::start_image(&js, &self.env).image;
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
        let eg = self.egress.ensure_for_vm(vm).await;
        if eg["ok"] != true {
            return eg;
        }
        // :2033 the existing container (a daemon error is not "missing").
        let existing = match self.inspect(&name).await {
            Ok(e) => e,
            Err(r) => return r,
        };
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
        // :2037 restart policy of the existing container.
        let js = from_serde(vm);
        if let Some(ex) = &existing {
            let policy = vm2_slot::spec::slot_restart_policy(&js, &rjs);
            if ex.inspected.info.restart_policy.as_deref() != Some(policy) {
                let req = UpdateRequest {
                    restart_policy: Some(policy.to_owned()),
                    ..UpdateRequest::default()
                };
                if let Err(e) = self.engine.update(&name, &req).await {
                    return refuse(e.to_string());
                }
            }
        }
        // :2040-2055 + :2101-2123 the rebuild decision.
        let host = self.host.host_facts();
        let paths = vm2_slot::naming::slot_paths(&self.root(), &id, &js, &self.env);
        let target_id = match &existing {
            Some(ex) if !ex.inspected.info.running && pinned.is_none() => {
                self.engine.image_id_or_null(&image).await.ok().flatten()
            }
            _ => None,
        };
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
            cid_claim: vm2_slot::recreate::CidClaim::default(),
        };
        let desired = vm2_slot::recreate::Desired::for_vm(&js, &self.env);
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
        let replace = report.recreate();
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
                let image_id = match self.engine.image_id_or_null(&image).await {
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
        // :2093 worker files.
        let worker = match self.worker_files(vm, &routing, kvm.then_some(accel.as_str()), None) {
            Ok(w) => w,
            Err(r) => return r,
        };
        if let (Some(u), Some(g)) = (uid, gid) {
            let _ = std::os::unix::fs::chown(&home, Some(u), Some(g));
        }
        // :2124 replace the container only (host bind mounts stay). The old runner's inspect
        // data is kept: a rebuilt unpinned runner inherits its image ID (D11).
        let mut old_info = None;
        let mut existing = existing;
        if replace {
            if let Some(ex) = existing.take() {
                if let Err(e) = self.engine.remove(&ex.id, true).await {
                    return fail("slot_container_remove_failed", e.to_string());
                }
                old_info = Some(ex.inspected.info);
            }
        }
        // :2145 start the stopped container.
        if existing.is_some() {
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
        // a missing catalog image is refused, never pulled (I1b-03).
        let choice = match vm2_slot::runner_image::resolve_runner_image(
            self.engine.as_ref(),
            &js,
            &self.env,
            old_info.as_ref(),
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
        if choice.source == vm2_slot::spec::ImageSource::Catalog {
            match self.engine.image_id_or_null(&choice.image).await {
                // The tag moved after the overlay guard read its base: check again next start.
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
                        format!("slot image {} is not present on this host", choice.image),
                    );
                }
                Err(e) => return fail("docker_unavailable", e.message),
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
        let active_crag_caps = vm2_slot::kernel_config::active_crag_manifest_for_slot(
            &self.root(),
            &js,
            "",
            &self.env,
            self.host.process_arch(),
        )
        .and_then(|m| m.get("capabilities").cloned());
        let custom = match build_local_custom_facts(
            &self.project_root,
            &self.root(),
            &id,
            &js,
            &self.env,
            &host,
            &computer.dir,
            kvm,
            &accel,
        ) {
            Ok(c) => c,
            Err((code, msg)) => return fail(&code, msg),
        };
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
        let host = self.host.host_facts();
        let paths = vm2_slot::naming::slot_paths(&self.root(), &id, &js, &self.env);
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
        let eg = self.egress.check_for_vm(vm).await;
        if eg.get("ok") != Some(&Value::Bool(true)) {
            return eg;
        }
        let worker =
            match self.worker_files(vm, &routing, None, ex.inspected.info.network_mode.clone()) {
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

#[allow(clippy::too_many_arguments)]
fn build_local_custom_facts(
    project_root: &Path,
    root_str: &str,
    id: &str,
    js: &JsValue,
    env: &SlotEnv,
    host: &HostFacts,
    computer_dir: &str,
    kvm: bool,
    accel: &str,
) -> Result<vm2_slot::spec::CustomFacts, (String, String)> {
    let mode = vm2_slot::kind::ModeOpts::default();
    let custom_kvm = kvm && vm2_slot::kind::is_custom_kvm_mode(js, &mode, env);
    let store_dir = Path::new(&vm2_slot::spec::shared_store_dir(host, env)).is_dir();
    let managed_settings = Path::new(computer_dir)
        .join("system")
        .join("etc")
        .join("claude-code")
        .join("managed-settings.d")
        .is_dir();
    let mut os_assets = Vec::new();
    if custom_kvm {
        let assets_dir = vm2_slot::spec::crag_debian13_os_dir(host, env);
        if let Ok(entries) = std::fs::read_dir(&assets_dir) {
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str() {
                    os_assets.push(name.to_owned());
                }
            }
            os_assets.sort();
        }
    }
    let agent_token = if custom_kvm {
        let kvm_dir = project_root.join("vms").join(id).join("kvm");
        vm2_slot::slot_agent::ensure_slot_agent_token(&kvm_dir)
            .map_err(|e| ("agent_token_error".to_owned(), e.to_string()))?
    } else {
        String::new()
    };
    let vsock_cid = if custom_kvm && accel == "kvm" && host.vhost_vsock_usable {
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
        outcome
            .cid()
            .and_then(|c| u32::try_from(c).ok())
            .filter(|c| *c >= 1000)
    } else {
        None
    };
    Ok(vm2_slot::spec::CustomFacts {
        store_dir,
        os_assets,
        managed_settings,
        agent_token,
        vsock_cid,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_local_custom_facts_populates_store_managed_settings_assets_and_vsock_cid() {
        let tmp =
            std::env::temp_dir().join(format!("kin-boot-custom-facts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let root_str = tmp.to_string_lossy().to_string();
        let vm_id = "vm-custom-1";
        let comp_dir = tmp.join("vms").join(vm_id).join("kvm").join("fingerprint");
        std::fs::create_dir_all(comp_dir.join("system/etc/claude-code/managed-settings.d"))
            .unwrap();
        let store_dir = tmp.join("store");
        std::fs::create_dir_all(&store_dir).unwrap();
        let assets_dir = tmp.join("share/os/crag-debian13");
        std::fs::create_dir_all(&assets_dir).unwrap();
        std::fs::write(assets_dir.join("kin-kvm-debian-13.erofs"), b"erofs").unwrap();
        std::fs::write(assets_dir.join("vmlinuz"), b"vmlinuz").unwrap();

        let env = SlotEnv::default();
        let host = HostFacts {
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
            worker_bin: false,
            kernel_bin: false,
            oauth_helper: false,
        };
        let vm = from_serde(&json!({
            "id": vm_id,
            "runtime": "kvm",
            "kernel": "crag-debian13",
            "kvm_mode": "custom-erofs",
        }));
        let custom = build_local_custom_facts(
            &tmp,
            &root_str,
            vm_id,
            &vm,
            &env,
            &host,
            &comp_dir.to_string_lossy(),
            true,
            "kvm",
        )
        .unwrap();
        assert!(custom.store_dir);
        assert!(custom.managed_settings);
        assert!(!custom.agent_token.is_empty());
        assert!(custom.vsock_cid.is_some_and(|c| c >= 1000));
        assert!(
            custom
                .os_assets
                .iter()
                .any(|a| a == "kin-kvm-debian-13.erofs")
        );
        assert!(custom.os_assets.iter().any(|a| a == "vmlinuz"));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
