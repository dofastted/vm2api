//! I1b: the slot execution layer behind vm2-slot's lifecycle (`SlotRuntime`).
//!
//! `startSlotReady` / `reloadSlotReady` (slot-runtime.mjs:65/157) run inside the CRAG runtime
//! admission of the process's one `HostSubscription`; node slots go to vm2-cluster's
//! `NodeSlotRuntime` (S10b over vm2-hostports' `HostNodeBootEnv`), local slots to [`LocalSlots`]:
//!
//! * start (`startVmRuntimeAdmitted`, vm-runtime.mjs:1940-2390): license gate, Docker CPU
//!   validation, KVM accelerator, the slot's exit through the egress executor (kept, never
//!   rebound), the rebuild decision of vm2-slot (`recreate::evaluate`; an unpinned KVM runner is
//!   never rebuilt for an image change), layout + worker files, then `docker start` of the
//!   existing container or a new one from vm2-slot's `build_spec`. A replaced runner's image goes
//!   through `runner_image::resolve_runner_image` only; a missing catalog image is refused, never
//!   pulled.
//! * then `attachInferenceRuntime`: eager kernel start through vm2-hostports' `KernelSupervisor`
//!   (health first; restart only when not ready), `no_credential` skip like Node.
//! * reload (`reloadSlotWorker`): a stopped / missing container boots like a start; a running one
//!   gets fresh worker files and a kernel restart; the rebuild reasons of the reload op
//!   (network moved) rebuild through the start path.
//! * destroy: with `reclaim_seat` through `HostSubscription::teardown` + vm2-kernelops'
//!   `destroy_callback` (seat released only after an Engine 404), else the plain confirmed destroy.
//! * seed (`seedFreshCliHome`) is vm2-hostports H-7.

use crate::cp_wire::boot::LocalSlots;
use crate::cp_wire::host::HostPlane;
use crate::cp_wire::telemetry::WorkerHealthCache;
use scheduler_core::SchedulerEngine;
use scheduler_proto::{NodeKey, UnrestRequest};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use vm2_slot::docker_engine::{Engine, UnixConnector};
use vm2_slot::env::SlotEnv;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::lifecycle::{
    Boot, BoxFut, Destroy, Diagnosis, Halt, Reloaded, SlotRuntime, StartOpts, StepError,
};

/// 503 of a step whose owner has not been attached yet (startup race only).
pub const SLOT_RUNTIME_UNWIRED: &str = crate::cp_wire::slots::SLOT_RUNTIME_UNWIRED;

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

// ----------------------------------------------------------------------------- small ports

/// `waitForSlotDrain(poolScheduler, [id])` (vm-registry.mjs:1182, 120 s): the embedded engine's
/// in-flight count of the slot's node reaches 0.
pub async fn wait_slot_drain(sched: &SchedulerEngine, id: &str) -> bool {
    let claude_key = format!("claude_vm:{id}");
    let codex_key = format!("codex_vm:{id}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    loop {
        if sched.node_inflight(&claude_key) == 0 && sched.node_inflight(&codex_key) == 0 {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// `clearRustHealthCache(id)` + `healthCache.delete(id)` + `unrestVmNode(id)`.
pub fn reset_slot_health(sched: &SchedulerEngine, health: &WorkerHealthCache, id: &str) {
    health.forget(id);
    for node_key in [format!("claude_vm:{id}"), format!("codex_vm:{id}")] {
        let _ = sched.unrest(UnrestRequest {
            node_key: NodeKey::from(node_key.as_str()),
            model_scope: None,
            permanent_only: false,
            clear_ban: false,
            credential_replaced: false,
        });
    }
}

/// `vmHasSchedulableCredential(record, projectRoot)`.
pub fn has_schedulable_credential(root: &Path, vm: &Value) -> bool {
    if vm2_slot::kind::is_codex_vm(&from_serde(vm)) {
        if crate::cp_routes::vm_codex::has_codex_credential(root, vm) {
            return true;
        }
        let id = s(vm, "id");
        if id.is_empty() {
            return false;
        }
        let slot_dir = root.join("vms").join(&id);
        return std::fs::metadata(slot_dir.join("cli-home").join(".codex").join("auth.json"))
            .map(|m| m.len() > 8)
            .unwrap_or(false);
    }
    if vm.pointer("/claude/has_access") == Some(&Value::Bool(true)) || vm["has_token"] == true {
        return true;
    }
    let id = s(vm, "id");
    if id.is_empty() {
        return false;
    }
    let base = root.join("vms").join(&id).join("cli-home").join(".claude");
    ["credentials.json", ".credentials.json"].iter().any(|f| {
        std::fs::metadata(base.join(f))
            .map(|m| m.len() > 8)
            .unwrap_or(false)
    })
}

/// The image id a local slot's container should run (`resolveLocalImageId(<target tag>)`);
/// `None` = unknown (never "outdated").
pub fn local_target_image_id(
    engine: &Arc<Engine<UnixConnector>>,
    vm: &Value,
    env: &SlotEnv,
) -> Option<String> {
    if vm2_hostports::host::node_id(vm).is_some() {
        return None;
    }
    let js = from_serde(vm);
    let choice = vm2_slot::spec::start_image(&js, env);
    let engine = engine.clone();
    let run = move || {
        tokio::runtime::Handle::current()
            .block_on(async move { engine.image_id_or_null(&choice.image).await.ok().flatten() })
    };
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(run)
        }
        _ => None,
    }
}

/// Desktop records over the slot files (+ PG mirror).
pub struct RecordsDesktop {
    pub vm_store: Arc<vm2_slot::vm_file::VmStore>,
    pub mirror: Arc<vm2_slot::pg_mirror::PgVmMirror>,
}

impl vm2_hostports::desktop::DesktopRecords for RecordsDesktop {
    fn get(&self, id: &str) -> Option<Value> {
        self.vm_store.read(id).ok().flatten().map(|o| val(&o))
    }
    fn patch_desktop<'a>(
        &'a self,
        id: &'a str,
        desktop: Value,
    ) -> vm2_hostports::BoxFut<'a, Option<Value>> {
        Box::pin(async move {
            let d = from_serde(&desktop);
            let out = self
                .vm_store
                .patch(id, |vm| {
                    let mut o = vm.clone();
                    o.set("desktop", d.clone());
                    vm2_slot::vm_file::Patch::Assign(o)
                })
                .ok()
                .flatten()?;
            let _ = vm2_slot::lifecycle::VmPgMirror::upsert(self.mirror.as_ref(), &out).await;
            Some(val(&out))
        })
    }
}

/// Host facts the container spec reads (Node probes them at call time).
pub fn host_facts(project_root: &Path, env: &SlotEnv) -> vm2_slot::spec::HostFacts {
    let exists = |p: &str| Path::new(p).exists();
    let read = |p: &str| std::fs::read_to_string(p).unwrap_or_default();
    let root = project_root.to_string_lossy().to_string();
    let kernel_bin = env.trimmed("KIN_KERNEL_BIN");
    let host_root = {
        let primary = env.trimmed("VM2API_HOST_ROOT");
        if primary.is_empty() {
            env.trimmed("KIN_HOST_ROOT")
        } else {
            primary
        }
    };
    vm2_slot::spec::HostFacts {
        project_root: root.clone(),
        cwd: "/".into(),
        host_map: vm2_slot::host_path::build_host_map(&root, &host_root, &[], "/"),
        // SAFETY: getuid / getgid have no preconditions.
        running_as_root: unsafe { libc::getuid() } == 0,
        gid: unsafe { libc::getgid() },
        seccomp_dir: project_root
            .join("crates/control-plane/vm2-slot/data/slotdrv")
            .to_string_lossy()
            .into_owned(),
        linux: cfg!(target_os = "linux"),
        apparmor_enabled: read(concat!("/sys/module", "/apparmor/parameters/enabled")).trim()
            == "Y",
        userns_restricted: read(concat!(
            "/proc/sys",
            "/kernel/apparmor_restrict_unprivileged_userns"
        ))
        .trim()
            == "1",
        vhost_vsock_usable: std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(concat!("/dev", "/vhost-vsock"))
            .is_ok(),
        vsock_device: exists(concat!("/dev", "/vsock")),
        lxcfs_files: ["cpuinfo", "meminfo", "stat", "uptime"]
            .iter()
            .all(|f| exists(&format!("{}/{f}", concat!("/var/lib", "/lxcfs/proc")))),
        sys_dmi_id: Path::new(vm2_slot::spec::SYS_DMI_ID).is_dir(),
        kernel_bin: !kernel_bin.is_empty() && exists(&kernel_bin),
        oauth_helper: project_root.join("bin/kin-oauth-auth").exists(),
    }
}

impl HostPlane {
    /// `materializeResolvedKernel(projectRoot, vm, { uid, gid, routing })`.
    pub fn exec_deps_layout(
        &self,
        vm: &Value,
        dataplane: &str,
        uid: Option<u32>,
        gid: Option<u32>,
    ) -> Value {
        let lic = self.license.clone();
        let check = move |v: &Value| lic.check_license(v, "crag", false);
        let routing = vm2_slot::json_bridge::from_serde(&(self.routing)());
        let ctx = vm2_hostports::materialize::LayoutCtx {
            project_root: &self.project_root,
            wrap: &self.wrap,
            package: &self.package,
            check_license: &check,
            routing: &routing,
        };
        vm2_hostports::materialize::materialize_dataplane(&ctx, vm, dataplane, uid, gid)
    }
}

// ----------------------------------------------------------------------------- the runtime

/// vm2-slot's `SlotRuntime` for every slot of the process (see module docs).
pub struct EngineSlotRuntime {
    /// PROBE: exit geo for `fill_timezone` (set once the probe loop exists).
    pub probe: OnceLock<Arc<vm2_proxyprobe::probe::ProbeLoop>>,
    pub engine: Arc<Engine<UnixConnector>>,
    pub identity: Arc<vm2_slot::identity::source::SlotIdentity>,
    pub project_root: PathBuf,
    pub sched: Arc<SchedulerEngine>,
    pub env: SlotEnv,
    /// Set once the host plane exists (it reads the lifecycle this runtime belongs to).
    pub host: OnceLock<Arc<HostPlane>>,
    pub local: OnceLock<Arc<LocalSlots>>,
    pub node: OnceLock<Arc<vm2_cluster::node_runtime::NodeSlotRuntime>>,
    /// The credential single writer (`prepare_kernel_start` of a kernel start; set by `cp_wire::slots`).
    pub refresh: OnceLock<Arc<vm2_oauth::refresh::RefreshCoordinator>>,
    /// S9's idle-reload queue (`requestKernelReloadWhenIdle`).
    pub idle_reload: OnceLock<Arc<vm2_slotjobs::idle_reload::IdleReload>>,
}

/// [`crate::cp_wire::inference::InferenceHost`] of the process.
struct HostInference<'a> {
    host: &'a HostPlane,
    rt: &'a EngineSlotRuntime,
}

impl crate::cp_wire::inference::InferenceHost for HostInference<'_> {
    fn check_license(&self, vm: &Value, dataplane: &str) -> Value {
        self.host.license.check_license(vm, dataplane, true)
    }
    fn installed_crag_entry(&self, vm: &Value) -> Value {
        use crate::cp_wire::boot::BootHost as _;
        match self.rt.host.get() {
            Some(h) => crate::cp_wire::boot::HostBoot(h.clone()).installed_crag_entry(vm),
            None => json!({ "ok": false, "code": "crag_v2_package_missing" }),
        }
    }
    fn materialize(&self, vm: &Value, dataplane: &str) -> Value {
        self.host.exec_deps_layout(vm, dataplane, None, None)
    }
    /// `containerHasKernelMount(name)`: a mount at `/usr/local/bin/kin-kernel` or `/usr/local/bin`.
    fn container_has_kernel_mount<'b>(&'b self, vm: &'b Value) -> vm2_hostports::BoxFut<'b, bool> {
        Box::pin(async move {
            let name = vm2_slot::naming::container_name(&s(vm, "id"));
            let Ok(Some(doc)) = self.rt.engine.inspect_container(&name).await else {
                return false;
            };
            let dests: Vec<String> = match doc.get("Mounts") {
                Some(JsValue::Array(a)) => a
                    .iter()
                    .filter_map(|m| m.get("Destination").map(JsValue::to_js_string))
                    .collect(),
                _ => Vec::new(),
            };
            let bin = concat!("/usr", "/local/bin");
            dests
                .iter()
                .any(|d| d == bin || *d == format!("{bin}/kin-kernel"))
        })
    }
    fn prepare_credentials<'b>(
        &'b self,
        vm: &'b Value,
        tier: Option<Value>,
        source: Option<String>,
    ) -> vm2_hostports::BoxFut<'b, ()> {
        Box::pin(async move {
            let Some(refresh) = self.rt.refresh.get() else {
                return;
            };
            let id = s(vm, "id");
            let slot = vm2_oauth::refresh::SlotRef {
                home_dir: self.rt.project_root.join("vms").join(&id).join("cli-home"),
                vm_id: id,
                egress: vm2_oauth::worker::EgressView::Unbound,
            };
            let _ = refresh
                .prepare_kernel_start(&slot, tier.as_ref(), source.as_deref())
                .await;
        })
    }
    fn health<'b>(&'b self, vm: &'b Value, timeout_ms: u64) -> vm2_hostports::BoxFut<'b, Value> {
        Box::pin(self.host.supervisor.health(vm, timeout_ms))
    }
    /// The kernel's own `/health` counters decide `occupied`.
    fn hop_inflight(&self, _vm: &Value) -> f64 {
        0.0
    }
    fn overlap(&self) -> bool {
        false
    }
    fn request_idle_reload(&self, vm: &Value) {
        if let Some(r) = self.rt.idle_reload.get() {
            // Fire and forget (Node does not await `done` either).
            drop(r.request(obj(vm), false, None));
        }
    }
    fn reconcile<'b>(&'b self, vm: &'b Value) -> vm2_hostports::BoxFut<'b, Value> {
        Box::pin(self.host.supervisor.reconcile(vm))
    }
    fn launch<'b>(
        &'b self,
        vm: &'b Value,
        o: vm2_hostports::kernel::LaunchOpts,
        _facts: Value,
    ) -> vm2_hostports::BoxFut<'b, Value> {
        Box::pin(async move { self.host.supervisor.start(vm, &o).await })
    }
    fn ensure_codex_kernel<'b>(
        &'b self,
        vm: &'b Value,
        routing: &'b Value,
    ) -> vm2_hostports::BoxFut<'b, Option<Value>> {
        Box::pin(async move {
            Some(ensure_codex_via_supervisor(&self.host.codex_supervisor, vm, routing).await)
        })
    }
}

pub(crate) async fn ensure_codex_via_supervisor(
    sup: &crate::codex_supervisor::CodexKernelSupervisor,
    vm: &Value,
    routing: &Value,
) -> Value {
    match sup.ensure_codex_kernel(vm, routing).await {
        Ok(handle) => json!({
            "ok": true,
            "engine": "codex",
            "kernel": {
                "ok": true,
                "mode": handle.mode.as_str(),
                "socket_path": handle.socket_path.to_string_lossy(),
                "account_ref": handle.account_ref,
                "env_generation": handle.env_generation,
                "pid": handle.pid,
                "abi_version": handle.abi_version,
            }
        }),
        Err(err) if err == "node_egress_unavailable" => json!({
            "ok": false,
            "code": err,
            "error": crate::codex_supervisor::NODE_EGRESS_MESSAGE,
            "engine": "codex",
        }),
        Err(err) => json!({
            "ok": false,
            "code": "codex_kernel_start_failed",
            "error": err,
            "engine": "codex",
        }),
    }
}

fn unwired_boot() -> Boot {
    Boot {
        ok: false,
        status: Some(503),
        code: Some(SLOT_RUNTIME_UNWIRED.into()),
        error: Some("kin-gateway: the slot execution layer is not attached yet".into()),
        ..Boot::default()
    }
}

/// `startSlotReady`'s result object → the lifecycle's [`Boot`].
pub fn boot_of(r: &Value) -> Boot {
    let ok = r["ok"] == true;
    let rust = r.get("rust");
    let rust_failed =
        r["rust_ok"] == false || rust.is_some_and(|x| x["ok"] == false && x["skipped"] != true);
    let runtime = r
        .get("runtime")
        .or_else(|| r.pointer("/docker/runtime"))
        .filter(|v| v.is_object())
        .map(obj);
    Boot {
        ok,
        status: (!ok).then(|| r["status"].as_u64().map_or(500, |n| n as u16)),
        code: r["code"].as_str().map(str::to_owned),
        error: r["error"].as_str().map(str::to_owned),
        runtime,
        kernel_ok: rust_failed.then_some(false),
        kernel_code: rust.and_then(|x| x["code"].as_str()).map(str::to_owned),
        kernel_error: rust.and_then(|x| x["error"].as_str()).map(str::to_owned),
        kernel_skipped: rust
            .filter(|x| x["skipped"] == true)
            .and_then(|x| x["reason"].as_str())
            .map(str::to_owned),
        public_view: vm2_slot::lifecycle::public_slot_boot(&from_serde(r)),
    }
}

impl EngineSlotRuntime {
    fn parts(&self) -> Option<(&Arc<HostPlane>, &Arc<LocalSlots>)> {
        Some((self.host.get()?, self.local.get()?))
    }

    fn is_node(vm: &Value) -> bool {
        is_node_slot(vm)
    }

    /// `ensureSlotInferenceRuntimeAdmitted` (slot-runtime.mjs:253) after a boot.
    async fn attach_inference(
        &self,
        host: &HostPlane,
        vm: &Value,
        boot: Value,
        force_restart: bool,
        attach: &crate::cp_wire::inference::AttachOpts,
    ) -> Value {
        if !force_restart {
            let mut v = vm.clone();
            let mut out = crate::cp_wire::inference::attach_inference_runtime(
                &HostInference { host, rt: self },
                &self.project_root,
                &self.env,
                &mut v,
                &(host.routing)(),
                boot,
                attach,
            )
            .await;
            if let (Some(w), Some(rt)) = (
                v.pointer("/runtime/worker").cloned(),
                out.get_mut("runtime").filter(|r| r.is_object()),
            ) {
                rt["worker"] = w;
            }
            return out;
        }
        let routing = (host.routing)();
        let rjs = from_serde(&routing);
        let js = from_serde(vm);
        let lic = host.license.check_license(
            vm,
            vm2_slot::engine::resolve_kernel_dataplane(&js, &rjs).unwrap_or(""),
            true,
        );
        let rust = if lic.get("ok") == Some(&Value::Bool(false)) {
            lic
        } else if routing.pointer("/inference/eager_start") == Some(&Value::Bool(false)) {
            if vm2_slot::kind::is_codex_vm(&js) {
                json!({ "ok": true, "skipped": true, "reason": "eager_start_off", "engine": "codex" })
            } else {
                json!({ "ok": true, "skipped": true, "reason": "eager_start_off" })
            }
        } else if vm2_slot::kind::is_codex_vm(&js) {
            ensure_codex_via_supervisor(&host.codex_supervisor, vm, &routing).await
        } else if !has_schedulable_credential(&self.project_root, vm) {
            json!({ "ok": true, "skipped": true, "reason": "no_credential", "engine": "rust" })
        } else {
            let healthy = !force_restart && {
                let h = host.supervisor.health(vm, 1500).await;
                vm2_hostports::kernel::runtime_ready(&h, false)
            };
            if healthy {
                json!({ "ok": true, "engine": "rust", "action": "already-running" })
            } else {
                let r = host.supervisor.restart(vm, 30_000, false).await;
                if r["ok"] == true {
                    json!({ "ok": true, "engine": "rust", "rust": r })
                } else {
                    let reason = r["reason"].as_str().unwrap_or("");
                    json!({
                        "ok": false,
                        "code": if reason == "health_timeout" { "kernel_health_timeout" } else { "kernel_start_failed" },
                        "error": r["error"].as_str().or(r["reason"].as_str()).unwrap_or("Rust kernel failed to start"),
                        "rust": r,
                    })
                }
            }
        };
        let mut out = boot;
        let rust_ok = rust["ok"] != false || rust["skipped"] == true;
        out["rust"] = rust;
        out["rust_ok"] = json!(rust_ok);
        out
    }

    async fn start_value(&self, vm: &JsObject, opts: &StartOpts) -> Value {
        let Some((host, local)) = self.parts() else {
            return json!({ "ok": false, "status": 503, "code": SLOT_RUNTIME_UNWIRED });
        };
        let mut v = val(vm);
        let sub = host.subscription.clone();
        let bind = opts.bind_subscription;
        let desired = v.clone();
        let attach = crate::cp_wire::inference::AttachOpts {
            allow_missing_credential: opts.allow_missing_credential,
            use_installed_crag: opts.use_installed_crag,
            ..Default::default()
        };
        let run = async {
            if Self::is_node(&desired) {
                let Some(node) = self.node.get() else {
                    return json!({ "ok": false, "status": 503, "code": SLOT_RUNTIME_UNWIRED });
                };
                let r = node
                    .start(
                        vm,
                        &vm2_cluster::node_boot::StartArgs {
                            recreate: opts.recreate,
                            pinned_image_id: opts.pinned_image_id.clone(),
                        },
                    )
                    .await;
                let boot = json!({ "ok": r.ok, "code": r.code, "error": r.error, "action": r.action, "runtime": r.runtime });
                if !r.ok {
                    return boot;
                }
                if let Some(rt) = r.runtime.clone() {
                    v["runtime"] = rt;
                }
                let mut out = self.attach_inference(host, &v, boot, false, &attach).await;
                if vm2_slot::kind::is_codex_vm(&from_serde(&v)) && out["rust_ok"] == false {
                    out["ok"] = json!(false);
                    out["code"] = out["rust"]["code"].clone();
                    out["error"] = out["rust"]["error"].clone();
                }
                return out;
            }
            let js_desired = from_serde(&desired);
            if vm2_slot::kind::uses_host_codex_runtime(&js_desired, &self.env) {
                let routing = (host.routing)();
                let eager = routing.pointer("/inference/eager_start") != Some(&Value::Bool(false));
                let kernel = if !eager {
                    json!({ "ok": true, "skipped": true, "reason": "eager_start_off", "engine": "codex" })
                } else {
                    ensure_codex_via_supervisor(&host.codex_supervisor, &v, &routing).await
                };
                if kernel["ok"] != true {
                    return kernel;
                }
                let runtime = if vm2_slot::kind::is_host_runtime(&js_desired) {
                    let mut rt = v
                        .get("runtime")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    rt.insert("type".into(), json!("host"));
                    rt.insert("stopped".into(), json!(false));
                    Value::Object(rt)
                } else {
                    v.get("runtime")
                        .filter(|r| r.is_object())
                        .cloned()
                        .unwrap_or_else(|| json!({ "type": "host", "stopped": false }))
                };
                let action = if kernel["skipped"] == true {
                    "host-ready"
                } else {
                    "started"
                };
                return json!({
                    "ok": true,
                    "engine": "codex",
                    "host": true,
                    "action": action,
                    "runtime": runtime,
                    "kernel": kernel,
                });
            }
            let boot = local
                .start_with(&mut v, opts.recreate, opts.use_installed_crag)
                .await;
            if boot["ok"] != true {
                return boot;
            }
            let mut out = self.attach_inference(host, &v, boot, false, &attach).await;
            if vm2_slot::kind::is_codex_vm(&from_serde(&v)) && out["rust_ok"] == false {
                out["ok"] = json!(false);
                out["code"] = out["rust"]["code"].clone();
                out["error"] = out["rust"]["error"].clone();
            }
            out
        };
        admitted(host, &sub, &desired, bind, run).await
    }
}

/// `withCragRuntimeAdmission` (slot-runtime-admission.mjs:16): only a slot whose resolved data
/// plane is CRAG goes through the subscription's runtime admission.
async fn admitted<F: std::future::Future<Output = Value>>(
    host: &HostPlane,
    sub: &vm2_crag::subscription::HostSubscription,
    vm: &Value,
    bind: bool,
    run: F,
) -> Value {
    let crag =
        vm2_slot::engine::resolve_kernel_dataplane(&from_serde(vm), &from_serde(&(host.routing)()))
            == Some("crag");
    if !crag {
        return run.await;
    }
    sub.with_runtime_admission(vm, false, bind, || run).await
}

async fn destroy_with_subscription<D, Fut>(
    sub: Option<&vm2_crag::subscription::HostSubscription>,
    reclaim_seat: bool,
    v: &Value,
    run_destroy: D,
) -> Destroy
where
    D: FnOnce(bool) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Destroy> + Send + 'static,
{
    let Some(sub) = sub.filter(|_| reclaim_seat) else {
        return run_destroy(reclaim_seat).await;
    };
    let cb = move |reclaim: bool| -> vm2_crag::subscription::BoxFut<
        'static,
        vm2_crag::CragResult<vm2_crag::subscription::roster::TeardownResult>,
    > {
        Box::pin(async move {
            let d = run_destroy(reclaim).await;
            let mut extra = serde_json::Map::new();
            if let Some(st) = d.http_status {
                extra.insert("http_status".into(), json!(st));
            }
            if let Some(code) = d.code {
                extra.insert("code".into(), Value::String(code));
            }
            if let Some(error) = d.error {
                extra.insert("error".into(), Value::String(error));
            }
            extra.insert("action".into(), Value::String(d.action));
            Ok(vm2_crag::subscription::roster::TeardownResult {
                ok: d.ok,
                teardown_confirmed: d.ok,
                reclaim_pending: d.reclaim_pending,
                extra,
            })
        })
    };
    match sub.teardown(v, cb).await {
        Ok(r) => {
            let ok = r.ok && r.teardown_confirmed;
            let http_status = (!ok).then(|| {
                r.extra
                    .get("http_status")
                    .and_then(Value::as_u64)
                    .map(|st| st as u16)
                    .unwrap_or(500)
            });
            Destroy {
                ok,
                http_status,
                code: r
                    .extra
                    .get("code")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                error: r
                    .extra
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                action: r
                    .extra
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                reclaim_pending: r.reclaim_pending,
            }
        }
        Err(e) => Destroy {
            ok: false,
            http_status: Some(e.status.unwrap_or(500)),
            code: Some(e.code),
            error: Some(e.message),
            action: String::new(),
            reclaim_pending: false,
        },
    }
}

impl SlotRuntime for EngineSlotRuntime {
    fn start_ready<'a>(&'a self, vm: &'a JsObject, opts: StartOpts) -> BoxFut<'a, Boot> {
        Box::pin(async move {
            if self.parts().is_none() {
                return unwired_boot();
            }
            let r = self.start_value(vm, &opts).await;
            boot_of(&r)
        })
    }

    fn stop<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Halt> {
        Box::pin(async move {
            let v = val(vm);
            let js = JsValue::Object(vm.clone());
            // Stop the control-plane Codex kernel before halting local or remote node containers
            // (`slot-runtime.mjs:110-124`).
            if vm2_slot::kind::is_codex_vm(&js) {
                let id = s(&v, "id");
                if let Some(host) = self.host.get() {
                    if let Err(e) = host.codex_supervisor.stop_codex_kernel_and_wait(&id).await {
                        return Halt {
                            ok: false,
                            error: Some(e),
                            action: String::new(),
                            runtime: None,
                            public_view: None,
                        };
                    }
                }
                if vm2_slot::kind::is_host_runtime(&js) {
                    let rt = obj(&json!({ "type": "host", "pid": Value::Null, "stopped": true }));
                    return Halt {
                        ok: true,
                        error: None,
                        action: "stopped".into(),
                        runtime: Some(rt),
                        public_view: None,
                    };
                }
            }
            if let Some(host) = self.host.get() {
                if v.pointer("/desktop/enabled") == Some(&Value::Bool(true)) {
                    let _ = host.desktop.stop_vm(&v).await;
                }
            }
            if Self::is_node(&v) {
                if let Some(n) = self.node.get() {
                    return n.stop(vm).await;
                }
            }
            match vm2_slot::teardown::stop_slot(self.engine.as_ref(), &js).await {
                Ok(o) => Halt {
                    ok: true,
                    error: None,
                    action: match o {
                        vm2_slot::teardown::StopOutcome::Absent => "absent",
                        vm2_slot::teardown::StopOutcome::AlreadyStopped => "already-stopped",
                        vm2_slot::teardown::StopOutcome::Stopped => "stopped",
                    }
                    .into(),
                    runtime: None,
                    public_view: None,
                },
                Err(e) => Halt {
                    ok: false,
                    error: Some(e.to_string()),
                    action: String::new(),
                    runtime: None,
                    public_view: None,
                },
            }
        })
    }

    fn reload<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Reloaded> {
        Box::pin(async move {
            let Some((host, local)) = self.parts() else {
                return Reloaded {
                    ok: false,
                    code: Some(SLOT_RUNTIME_UNWIRED.into()),
                    error: Some("kin-gateway: the slot execution layer is not attached yet".into()),
                    action: String::new(),
                    runtime: None,
                };
            };
            let mut v = val(vm);
            let desired = v.clone();
            let run = async {
                let js_desired = from_serde(&desired);
                if Self::is_node(&desired) {
                    let Some(node) = self.node.get() else {
                        return json!({ "ok": false, "code": SLOT_RUNTIME_UNWIRED });
                    };
                    let r = node.reload_node(vm).await;
                    let boot = json!({ "ok": r.ok, "code": r.code, "error": r.error, "action": r.action, "runtime": r.runtime });
                    if !r.ok {
                        return boot;
                    }
                    if let Some(rt) = r.runtime.clone() {
                        v["runtime"] = rt;
                    }
                    if vm2_slot::kind::is_codex_vm(&js_desired) {
                        let id = s(&desired, "id");
                        if let Err(e) = host.codex_supervisor.stop_codex_kernel_and_wait(&id).await
                        {
                            return json!({
                                "ok": false,
                                "code": "codex_kernel_reload_failed",
                                "error": format!("Codex kernel reload failed ({e})"),
                            });
                        }
                    }
                    let mut out = self
                        .attach_inference(host, &v, boot, false, &Default::default())
                        .await;
                    if out["rust_ok"] == false {
                        out["ok"] = json!(false);
                        out["code"] = out["rust"]["code"].clone();
                        out["error"] = out["rust"]["error"].clone();
                    }
                    return out;
                }
                if vm2_slot::kind::uses_host_codex_runtime(&js_desired, &self.env) {
                    let id = s(&desired, "id");
                    if let Err(e) = host.codex_supervisor.stop_codex_kernel_and_wait(&id).await {
                        return json!({
                            "ok": false,
                            "code": "codex_kernel_reload_failed",
                            "error": format!("Codex kernel reload failed ({e})"),
                        });
                    }
                    let routing = (host.routing)();
                    let eager =
                        routing.pointer("/inference/eager_start") != Some(&Value::Bool(false));
                    let kernel = if !eager {
                        json!({ "ok": true, "skipped": true, "reason": "eager_start_off", "engine": "codex" })
                    } else {
                        ensure_codex_via_supervisor(&host.codex_supervisor, &v, &routing).await
                    };
                    let runtime = if vm2_slot::kind::is_host_runtime(&js_desired) {
                        let mut rt = v
                            .get("runtime")
                            .and_then(Value::as_object)
                            .cloned()
                            .unwrap_or_default();
                        rt.insert("type".into(), json!("host"));
                        rt.insert("stopped".into(), json!(false));
                        Value::Object(rt)
                    } else {
                        v.get("runtime").cloned().unwrap_or(Value::Null)
                    };
                    if kernel["ok"] == false {
                        return json!({
                            "ok": false,
                            "host": true,
                            "action": "reloaded",
                            "runtime": runtime,
                            "code": kernel["code"],
                            "error": kernel["error"],
                            "kernel": kernel,
                            "rust": kernel,
                            "rust_ok": false,
                        });
                    }
                    return json!({
                        "ok": true,
                        "host": true,
                        "engine": "codex",
                        "action": "reloaded",
                        "runtime": runtime,
                        "kernel": kernel,
                    });
                }
                if vm2_slot::kind::is_codex_vm(&js_desired) {
                    let id = s(&desired, "id");
                    if let Err(e) = host.codex_supervisor.stop_codex_kernel_and_wait(&id).await {
                        return json!({
                            "ok": false,
                            "code": "codex_kernel_reload_failed",
                            "error": format!("Codex kernel reload failed ({e})"),
                        });
                    }
                }
                let boot = local.reload(&mut v).await;
                if boot["ok"] != true {
                    return boot;
                }
                let restart = boot["restart_kernel"] == true;
                let mut out = self
                    .attach_inference(host, &v, boot, restart, &Default::default())
                    .await;
                if let Value::Object(m) = &mut out {
                    m.remove("restart_kernel");
                }
                if out["rust_ok"] == false {
                    out["ok"] = json!(false);
                    out["code"] = out["rust"]["code"].clone();
                    out["error"] = out["rust"]["error"].clone();
                }
                out
            };
            let r = admitted(host, &host.subscription, &desired, false, run).await;
            Reloaded {
                ok: r["ok"] == true,
                code: r["code"].as_str().map(str::to_owned),
                error: r["error"].as_str().map(str::to_owned),
                action: r["action"].as_str().unwrap_or("").to_owned(),
                runtime: r.get("runtime").filter(|v| v.is_object()).map(obj),
            }
        })
    }

    /// Confirmed teardown only: `ok` after an Engine 404 (removed or absent). With
    /// `reclaim_seat` the CRAG H2 seat is released by the subscription only after that.
    fn destroy<'a>(&'a self, vm: &'a JsObject, reclaim_seat: bool) -> BoxFut<'a, Destroy> {
        Box::pin(async move {
            let v = val(vm);
            let js = JsValue::Object(vm.clone());
            // Stop the control-plane Codex kernel before tearing down local or remote containers
            // (`slot-runtime.mjs:127-152`).
            if vm2_slot::kind::is_codex_vm(&js) {
                let id = s(&v, "id");
                if let Some(host) = self.host.get() {
                    if let Err(e) = host.codex_supervisor.stop_codex_kernel_and_wait(&id).await {
                        return Destroy {
                            ok: false,
                            http_status: Some(500),
                            code: Some("codex_kernel_stop_failed".into()),
                            error: Some(e),
                            action: String::new(),
                            reclaim_pending: false,
                        };
                    }
                }
                if vm2_slot::kind::is_host_runtime(&js) {
                    return Destroy {
                        ok: true,
                        http_status: None,
                        code: None,
                        error: None,
                        action: "absent".into(),
                        reclaim_pending: false,
                    };
                }
            }
            if let Some(host) = self.host.get() {
                if v.get("desktop").is_some() {
                    let _ = host.desktop.destroy_vm(&v).await;
                }
            }
            if Self::is_node(&v) {
                if let Some(n) = self.node.get() {
                    let n = Arc::clone(n);
                    let vm_owned = vm.clone();
                    return destroy_with_subscription(
                        self.host.get().map(|h| h.subscription.as_ref()),
                        reclaim_seat,
                        &v,
                        move |reclaim| async move { n.destroy(&vm_owned, reclaim).await },
                    )
                    .await;
                }
            }
            let r = match (reclaim_seat, self.host.get()) {
                (true, Some(host)) => {
                    let cb =
                        vm2_kernelops::teardown::destroy_callback(self.engine.clone(), v.clone());
                    match host.subscription.teardown(&v, cb).await {
                        Ok(r) => r,
                        Err(e) => {
                            return Destroy {
                                ok: false,
                                http_status: Some(e.status.unwrap_or(500)),
                                code: Some(e.code),
                                error: Some(e.message),
                                action: String::new(),
                                reclaim_pending: false,
                            };
                        }
                    }
                }
                _ => vm2_kernelops::teardown::destroy_confirmed(self.engine.as_ref(), &v).await,
            };
            let ok = r.ok && r.teardown_confirmed;
            Destroy {
                ok,
                http_status: (!ok).then_some(500),
                code: r
                    .extra
                    .get("code")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                error: r
                    .extra
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                action: r
                    .extra
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                reclaim_pending: r.reclaim_pending,
            }
        })
    }

    fn release_stopped_seat<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let Some(host) = self.host.get() else {
                return;
            };
            let id = s(&val(vm), "id");
            if let Err(e) = host.subscription.release_stopped_seat(&id).await {
                tracing::warn!(target: "crag-subscription", vm = %id, code = %e.code, "stopped slot seat not released yet");
            }
        })
    }

    /// `diagnoseSlotServices`: the container and the kernel's authenticated `/health`.
    fn diagnose<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Diagnosis> {
        Box::pin(async move {
            let v = val(vm);
            let js = JsValue::Object(vm.clone());
            if vm2_slot::kind::is_codex_vm(&js) {
                let id = s(&v, "id");
                let is_node = Self::is_node(&v);
                let host_codex =
                    !is_node && vm2_slot::kind::uses_host_codex_runtime(&js, &self.env);
                let mut checks = Vec::new();
                let mut container_ok = true;
                if is_node {
                    if let Some(n) = self.node.get() {
                        let remote = n.diagnose(vm).await;
                        container_ok = remote.ok;
                        checks.extend(remote.checks);
                    } else {
                        container_ok = false;
                        checks.push((
                            "container".to_owned(),
                            "error".to_owned(),
                            Some(SLOT_RUNTIME_UNWIRED.to_owned()),
                        ));
                    }
                } else if !host_codex {
                    let name = vm2_slot::naming::container_name(&id);
                    container_ok = matches!(
                        self.engine.inspect_container(&name).await,
                        Ok(Some(d)) if d.get("State").and_then(|x| x.get("Running")).is_some_and(|r| r.truthy())
                    );
                    checks.push((
                        "container".to_owned(),
                        if container_ok { "ok" } else { "error" }.to_owned(),
                        (!container_ok).then(|| "container_not_running".to_owned()),
                    ));
                }
                let mut kernel_ok = false;
                if let Some(host) = self.host.get() {
                    let h = crate::cp_wire::diagnose::codex_kernel_health_for_vm(
                        &host.codex_supervisor,
                        &v,
                    )
                    .await;
                    let (ok, status, code) = codex_kernel_slotexec_check(&h);
                    kernel_ok = ok;
                    checks.push(("kernel".into(), status.into(), code.map(str::to_owned)));
                }
                let ok = container_ok && kernel_ok;
                return Diagnosis {
                    ok,
                    checks,
                    raw: from_serde(&json!({ "ok": ok })),
                };
            }
            if Self::is_node(&v) {
                if let Some(n) = self.node.get() {
                    return n.diagnose(vm).await;
                }
            }
            let name = vm2_slot::naming::container_name(&s(&v, "id"));
            let running = matches!(
                self.engine.inspect_container(&name).await,
                Ok(Some(d)) if d.get("State").and_then(|x| x.get("Running")).is_some_and(|r| r.truthy())
            );
            let mut checks = vec![(
                "container".to_owned(),
                if running { "ok" } else { "error" }.to_owned(),
                (!running).then(|| "container_not_running".to_owned()),
            )];
            let mut kernel_ok = false;
            if let Some(host) = self.host.get() {
                let h = host.supervisor.health(&v, 3000).await;
                kernel_ok = vm2_hostports::kernel::runtime_ready(&h, true);
                checks.push((
                    "kernel".into(),
                    if kernel_ok { "ok" } else { "error" }.into(),
                    (!kernel_ok).then(|| "kernel_unhealthy".into()),
                ));
            }
            let ok = running && kernel_ok;
            Diagnosis {
                ok,
                checks,
                raw: from_serde(&json!({ "ok": ok })),
            }
        })
    }

    /// `seedFreshCliHome(projectRoot, vm, { routing })` (vm2-hostports, I2b).
    fn seed_fresh_home<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Result<(), StepError>> {
        self.seed_fresh_home_with(vm, false)
    }

    /// `seedFreshCliHome(projectRoot, vm, { routing, preinstallBoth })` of a create.
    fn seed_fresh_home_with<'a>(
        &'a self,
        vm: &'a JsObject,
        preinstall_both: bool,
    ) -> BoxFut<'a, Result<(), StepError>> {
        Box::pin(async move {
            let Some(host) = self.host.get() else {
                return Err(StepError::new(
                    503,
                    SLOT_RUNTIME_UNWIRED,
                    "kin-gateway: host plane not attached",
                ));
            };
            host.exec_deps
                .seed_fresh_home(&val(vm), preinstall_both)
                .map_err(|(code, msg)| StepError::new(500, &code, &msg))
        })
    }

    fn check_crag_license(&self, vm: &JsObject) -> Result<(), StepError> {
        let Some(host) = self.host.get() else {
            return Ok(());
        };
        let v = val(vm);
        let dp = vm2_slot::engine::resolve_kernel_dataplane(
            &from_serde(&v),
            &from_serde(&(host.routing)()),
        )
        .unwrap_or("")
        .to_owned();
        let r = host.license.check_license(&v, &dp, true);
        // A slot whose seat was released by its stop takes one again in the start admission.
        let rebinds = r["code"]
            .as_str()
            .is_some_and(|c| host.subscription.rebinds_on_start(&s(&v, "id"), c));
        if r.get("ok") == Some(&Value::Bool(false)) && !rebinds {
            return Err(StepError::new(
                r["status"].as_u64().map_or(409, |n| n as u16),
                r["code"].as_str().unwrap_or("crag_license_required"),
                r["error"].as_str().unwrap_or("CRAG license check failed"),
            ));
        }
        Ok(())
    }

    /// `fillVmTimezoneFromExit(projectRoot, proxyPool, id)` (proxy-timezone.mjs:94): a slot with a
    /// bound exit and no valid zone takes the exit's (`timezone_source: 'proxy_geo'`).
    fn fill_timezone<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let Some(lp) = self.probe.get() else {
                return;
            };
            let store = vm2_slot::vm_file::VmStore::new(
                self.project_root.to_string_lossy().into_owned(),
                Arc::new(vm2_slot::util::SystemClock),
            );
            let Some(vm) = store.read(vm_id).ok().flatten() else {
                return;
            };
            let Some(zone) = vm2_proxyprobe::wiring::timezone_from_exit(lp, &vm).await else {
                return;
            };
            let z = zone.clone();
            let _ = store.patch(vm_id, move |r| {
                r.set("timezone", z.clone());
                r.set("timezone_source", "proxy_geo");
                if let Some(JsValue::Object(fp)) = r.get_mut("fingerprint") {
                    fp.set("timezone", z.clone());
                }
                let loc = r.get("locale").cloned();
                if let Some(JsValue::Object(mp)) = r.get_mut("machine_profile") {
                    mp.set("timezone", z.clone());
                    if let Some(l) = loc.filter(JsValue::truthy) {
                        mp.set("locale", l);
                    }
                }
                vm2_slot::vm_file::Patch::Mutated
            });
            if let Some(updated) = store.read(vm_id).ok().flatten() {
                sync_slot_timezone_identity_files(
                    &self.project_root,
                    &JsValue::Object(updated),
                    &zone,
                );
            }
            tracing::info!(vm = %vm_id, timezone = %zone, "[slot-timezone] filled from exit geo");
        })
    }

    fn wait_drained<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Result<(), StepError>> {
        Box::pin(async move {
            let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
            if wait_slot_drain(&self.sched, &id).await {
                Ok(())
            } else {
                Err(StepError::new(
                    409,
                    "slot_drain_timeout",
                    "slot still has requests in flight",
                ))
            }
        })
    }

    fn maintain(&self) -> Option<&dyn vm2_slot::lifecycle::ports::MaintainPort> {
        self.local.get().map(|_| self as _)
    }

    fn validate_machine(&self, vm: &JsObject) -> Result<(), StepError> {
        let js = JsValue::Object(vm.clone());
        if vm2_slot::kind::is_kvm_runtime(&js) || vm2_slot::kind::is_host_runtime(&js) {
            return Ok(());
        }
        vm2_slot::capacity::slot_docker_cpus(&js)
            .map(|_| ())
            .map_err(|e| StepError::new(400, "invalid_machine", &e.to_string()))
    }
}

/// `vmNodeId(vm) !== null` (placement.mjs:55: any truthy `node_id`, numbers and blank strings
/// included): the slot belongs to the cluster path. A record with a `node_id` the cluster cannot
/// resolve then fails there instead of booting on this host.
pub fn is_node_slot(vm: &Value) -> bool {
    match vm.get("node_id") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(_) => true,
    }
}

/// Synchronize `system/etc/{timezone,localtime}` and `10-slot-preset.json` after `fill_timezone`
/// patches a slot record. Skips gracefully when the slot directory does not exist or is read-only.
fn sync_slot_timezone_identity_files(project_root: &Path, vm: &JsValue, zone: &str) {
    let id = vm
        .get("id")
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string)
        .unwrap_or_default();
    if id.is_empty() || !project_root.join("vms").join(&id).is_dir() {
        return;
    }
    let root = project_root.to_string_lossy();
    let tz_val = JsValue::from(zone);
    let res = vm2_slot::identity::projection::sync_slot_identity_timezone_and_preset(
        &root,
        vm,
        &vm2_slot::identity::projection::PresetOpts {
            timezone: Some(&tz_val),
            ..Default::default()
        },
    );
    if res.get("ok") != Some(&JsValue::Bool(true)) {
        tracing::debug!(
            vm = %id,
            timezone = %zone,
            reason = %res.get("reason").map(JsValue::to_js_string).unwrap_or_default(),
            "[slot-timezone] skipped identity file sync"
        );
    }
}

/// Map a `codex_kernel_health*` fact to `(kernel_ok, check_status, check_code)` for
/// `SlotRuntime::diagnose` (used by recovery & migration readiness gates in `lifecycle/power.rs`).
pub(crate) fn codex_kernel_slotexec_check(h: &Value) -> (bool, &'static str, Option<&'static str>) {
    let kernel_ok = h.get("ok") == Some(&Value::Bool(true));
    let fallback = kernel_ok && h.get("shared_account").is_some();
    let status = match (kernel_ok, fallback) {
        (true, false) => "ok",
        (true, true) => "warn",
        (false, _) => "error",
    };
    let code = match (kernel_ok, fallback) {
        (true, false) => None,
        (true, true) => Some("codex_kernel_per_slot_fallback"),
        (false, _) => Some("codex_kernel_unhealthy"),
    };
    (kernel_ok, status, code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn has_schedulable_credential_supports_codex_and_claude_slots() {
        let dir = std::env::temp_dir().join(format!(
            "kin-slotexec-cred-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.as_path();

        let codex_no_cred = json!({
            "id": "vm-cx-1",
            "platform": "openai",
            "claude": { "refresh_error": "credential_required" },
        });
        assert!(!has_schedulable_credential(root, &codex_no_cred));

        let codex_flag = json!({
            "id": "vm-cx-1",
            "codex_kernel": true,
            "codex": { "has_access": true },
        });
        assert!(has_schedulable_credential(root, &codex_flag));

        crate::cp_routes::vm_codex::write_codex_accounts(
            root,
            "vm-cx-1",
            &[json!({ "id": "acc1", "refresh_token": "rt-only" })],
        )
        .unwrap();
        assert!(has_schedulable_credential(root, &codex_no_cred));

        let claude_no_cred = json!({ "id": "vm-cl-1" });
        assert!(!has_schedulable_credential(root, &claude_no_cred));
        let claude_flag = json!({ "id": "vm-cl-1", "claude": { "has_access": true } });
        assert!(has_schedulable_credential(root, &claude_flag));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_slot_proxy_distinguishes_remote_node_local_egress() {
        let remote_bound_proxy = json!({
            "id": "vm-cx-r1",
            "node_id": "node-1",
            "proxy": {
                "id": "px-1",
                "url": "socks5://10.0.0.5:1080"
            }
        });
        let (url, required) = crate::codex_supervisor::resolve_slot_proxy(&remote_bound_proxy);
        assert_eq!(url, "socks5h://10.0.0.5:1080");
        assert!(required);

        let remote_local_exit = json!({
            "id": "vm-cx-r2",
            "node_id": "node-1",
            "proxy": { "id": "px-local-node-1", "type": "local" }
        });
        let (url2, required2) = crate::codex_supervisor::resolve_slot_proxy(&remote_local_exit);
        assert!(url2.is_empty());
        assert!(!required2);
    }

    #[tokio::test]
    async fn codex_supervisor_stop_and_health_use_shared_daemon_uds() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;

        let dir = std::env::temp_dir().join(format!(
            "kin-slotexec-codex-uds-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..10]
        ));
        let sup = crate::codex_supervisor::CodexKernelSupervisor::new(dir.clone());
        let shared = sup.shared_paths();
        std::fs::create_dir_all(shared.sock_path.parent().unwrap()).unwrap();
        std::fs::write(&shared.token_path, "tok-test").unwrap();

        let listener = UnixListener::bind(&shared.sock_path).unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_srv = Arc::clone(&seen);
        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 2048];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("").to_owned();
                seen_srv.lock().unwrap().push(first_line.clone());
                let body = if first_line.starts_with("GET /internal/v1/accounts ") {
                    r#"{"accounts":[{"ref":"vm-cx-remote","env_generation":1,"state":"ready"}]}"#
                } else if first_line.starts_with("GET ") {
                    r#"{"ok":true,"ready":true}"#
                } else {
                    r#"{"ok":true,"removed":true,"tombstone_generation":2}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let health = sup.account_health("vm-cx-remote").await;
        assert!(health.ok);
        assert_eq!(health.status, 200);

        sup.stop_codex_kernel_and_wait("vm-cx-remote")
            .await
            .expect("stop shared codex account succeeds");
        let _ = server.await;

        let reqs = seen.lock().unwrap().clone();
        assert_eq!(reqs.len(), 3, "got {:?}", reqs);
        assert!(
            reqs[0].starts_with("GET /internal/v1/accounts/vm-cx-remote/health "),
            "got {:?}",
            reqs[0]
        );
        assert!(
            reqs[1].starts_with("GET /internal/v1/accounts "),
            "got {:?}",
            reqs[1]
        );
        assert!(
            reqs[2].starts_with("DELETE /internal/v1/accounts/vm-cx-remote"),
            "got {:?}",
            reqs[2]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_slot_timezone_identity_files_writes_etc_and_preset_and_skips_missing_slot() {
        let dir = std::env::temp_dir().join(format!(
            "kin-slotexec-tz-sync-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..10]
        ));
        let slot_dir = dir.join("vms").join("vm-tz-1");
        std::fs::create_dir_all(&slot_dir).unwrap();
        let vm = from_serde(&json!({
            "id": "vm-tz-1",
            "locale": "ja_JP.UTF-8",
            "seed_policy": { "telemetry_disabled": false }
        }));
        sync_slot_timezone_identity_files(&dir, &vm, "Asia/Tokyo");

        let fp_dir = slot_dir.join("kvm").join("fingerprint");
        let tz_text = std::fs::read_to_string(fp_dir.join("system/etc/timezone")).unwrap();
        assert_eq!(tz_text.trim(), "Asia/Tokyo");
        let preset_raw = std::fs::read_to_string(
            fp_dir.join("system/etc/claude-code/managed-settings.d/10-slot-preset.json"),
        )
        .unwrap();
        let preset: Value = serde_json::from_str(&preset_raw).unwrap();
        assert_eq!(preset["env"]["TZ"], "Asia/Tokyo");
        // No kernel means the default ubuntu-24.04 image, which only compiles C.UTF-8.
        assert_eq!(preset["env"]["LANG"], "C.UTF-8");
        assert_eq!(preset["env"]["LC_ALL"], "C.UTF-8");

        // Missing slot directory must be skipped cleanly without recreating vms/<id>.
        let missing_vm = from_serde(&json!({ "id": "vm-tz-missing" }));
        sync_slot_timezone_identity_files(&dir, &missing_vm, "America/New_York");
        assert!(!dir.join("vms").join("vm-tz-missing").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn destroy_with_subscription_releases_remote_seat_and_preserves_failure_status() {
        use std::sync::Mutex;
        use vm2_crag::error::CragResult;
        use vm2_crag::fetch::{Fetch, FetchRequest, FetchResponse};
        use vm2_crag::license::{
            ActivateOpts, HostClaims, LicenseBackend, LicenseError, LicenseView, RosterEntry,
            SlotLimit, TargetIds,
        };
        use vm2_crag::subscription::{
            BoxFut, HostSubscription, ReadyOpts, RuntimeSnapshot, SnapshotArgs, SubscriptionConfig,
            SubscriptionHost,
        };

        let permit = "a".repeat(64);
        let dir = std::env::temp_dir().join(format!(
            "kin-slotexec-node-teardown-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..10]
        ));
        std::fs::create_dir_all(&dir).unwrap();

        struct MockAuth {
            actions: Mutex<Vec<String>>,
        }
        impl Fetch for MockAuth {
            fn fetch(
                &self,
                req: FetchRequest,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = Result<FetchResponse, vm2_crag::fetch::FetchError>,
                        > + Send
                        + '_,
                >,
            > {
                Box::pin(async move {
                    let action = req.url.rsplit('/').next().unwrap_or("").to_string();
                    self.actions.lock().unwrap().push(action);
                    Ok(FetchResponse {
                        status: 200,
                        headers: vec![("content-type".into(), "application/json".into())],
                        body: br#"{"ok":true,"data":{"entitlement":"ENT-EMPTY","revision":2,"expires_at":4102444800,"slot_limit":2}}"#.to_vec(),
                    })
                })
            }
        }

        struct MockHost;
        impl SubscriptionHost for MockHost {
            fn list_targets(&self) -> BoxFut<'_, CragResult<Vec<Value>>> {
                Box::pin(async { Ok(vec![]) })
            }
            fn assert_ready<'a>(
                &'a self,
                _: &'a Value,
                _: ReadyOpts,
            ) -> BoxFut<'a, CragResult<bool>> {
                Box::pin(async { Ok(true) })
            }
            fn publish_kvm_binding<'a>(
                &'a self,
                _: &'a Value,
                _: bool,
            ) -> BoxFut<'a, CragResult<bool>> {
                Box::pin(async { Ok(true) })
            }
            fn block_kvm_binding<'a>(&'a self, _: &'a Value) -> BoxFut<'a, CragResult<bool>> {
                Box::pin(async { Ok(true) })
            }
            fn publish_cluster_binding<'a>(
                &'a self,
                _: &'a Value,
                _: bool,
            ) -> BoxFut<'a, CragResult<bool>> {
                Box::pin(async { Ok(true) })
            }
            fn hold_publications(&self) -> Box<dyn FnOnce() + Send> {
                Box::new(|| {})
            }
            fn forget_kvm_publications(&self) {}
            fn vm_lock_busy(&self, _: &str) -> bool {
                false
            }
            fn resolve_dataplane(&self, _: &Value) -> String {
                "crag".into()
            }
            fn runtime_snapshot(&self, _: SnapshotArgs) -> BoxFut<'_, CragResult<RuntimeSnapshot>> {
                Box::pin(async { Ok(RuntimeSnapshot::default()) })
            }
            fn confirm_reclaimable_stop<'a>(&'a self, _: &'a Value) -> BoxFut<'a, bool> {
                Box::pin(async { true })
            }
        }

        struct MockLicense {
            permit: String,
        }
        impl LicenseBackend for MockLicense {
            fn verify_host_entitlement(
                &self,
                code: &str,
                host_id: &str,
                _allow_expired: bool,
                _vm: Option<&Value>,
            ) -> Result<HostClaims, LicenseError> {
                let roster = if code == "ENT-EMPTY" {
                    vec![]
                } else {
                    vec![RosterEntry {
                        seat: 1,
                        permit_sha256: self.permit.clone(),
                    }]
                };
                Ok(HostClaims {
                    version: 2,
                    product: "crag-v2".into(),
                    host_id: host_id.to_string(),
                    revision: if code == "ENT-EMPTY" { 2 } else { 1 },
                    issued_at: 1_700_000_000,
                    expires_at: 4_102_444_800,
                    slot_limit: SlotLimit::Count(2),
                    roster: Some(roster),
                })
            }
            fn target_ids(
                &self,
                _vm: Option<&Value>,
                _prefer_installed: bool,
            ) -> Result<TargetIds, LicenseError> {
                Ok(TargetIds {
                    payload_key_id: "pk1".into(),
                    issuer_id: "iss1".into(),
                })
            }
            fn get_license(&self, _: &Value, _: bool) -> LicenseView {
                LicenseView::failure("remote-1", "license_required")
            }
            fn prepare_binding(&self, _: &Value, _: bool) -> Result<String, LicenseError> {
                Ok("mc".into())
            }
            fn activate_binding(
                &self,
                _: &Value,
                _: &str,
                _: &ActivateOpts,
            ) -> Result<LicenseView, LicenseError> {
                Ok(LicenseView::failure("remote-1", "license_required"))
            }
            fn release_candidate(
                &self,
                _: &Value,
                _: Option<&str>,
                _: bool,
            ) -> Result<Option<String>, LicenseError> {
                Ok(Some(self.permit.clone()))
            }
            fn remove_reclaimed_permit(&self, _: &Value, _: &str) -> CragResult<bool> {
                Ok(true)
            }
            fn host_package_digest(&self) -> CragResult<String> {
                Ok("0".repeat(64))
            }
            fn standard_enrollment(
                &self,
                _: &TargetIds,
                _: bool,
            ) -> CragResult<serde_json::Map<String, Value>> {
                Ok(serde_json::Map::new())
            }
        }

        let auth = Arc::new(MockAuth {
            actions: Mutex::new(vec![]),
        });
        let mut env = vm2_crag::env::HostEnv::system();
        env.linux = true;
        env.fs_magic = Arc::new(|_| Some(0xef53));
        let mid_file = dir.join("machine-id");
        std::fs::write(&mid_file, "11111111111111111111111111111111\n").unwrap();
        let host_id = vm2_crag::host_id::host_id_from_raw("11111111111111111111111111111111");
        let mut sources = vm2_crag::host_id::IdentitySources::system();
        sources.machine_id_files = Some(vec![mid_file.clone()]);
        let sub = HostSubscription::new(
            SubscriptionConfig {
                project_root: dir.clone(),
                kin_data_dir: None,
                origin: "http://127.0.0.1:1".into(),
                sources,
            },
            env,
            auth.clone(),
            Arc::new(MockHost),
            Arc::new(MockLicense {
                permit: permit.clone(),
            }),
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755));
            let _ = std::fs::set_permissions(&mid_file, std::fs::Permissions::from_mode(0o644));
            for p in [
                dir.join("src"),
                sub.paths().data_dir.clone(),
                sub.paths().base.clone(),
                sub.paths().public_dir.clone(),
            ] {
                std::fs::create_dir_all(&p).unwrap();
                let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755));
            }
            std::fs::create_dir_all(&sub.paths().private_dir).unwrap();
            let _ = std::fs::set_permissions(
                &sub.paths().private_dir,
                std::fs::Permissions::from_mode(0o700),
            );
            std::fs::write(&sub.paths().host_file, &host_id).unwrap();
            std::fs::write(&sub.paths().key_file, "A".repeat(43)).unwrap();
            std::fs::write(&sub.paths().entitlement_file, "ENT-FULL").unwrap();
            let _ = std::fs::set_permissions(
                &sub.paths().key_file,
                std::fs::Permissions::from_mode(0o600),
            );
            let _ = std::fs::set_permissions(
                &sub.paths().host_file,
                std::fs::Permissions::from_mode(0o644),
            );
            let _ = std::fs::set_permissions(
                &sub.paths().entitlement_file,
                std::fs::Permissions::from_mode(0o644),
            );
        }

        let remote_vm = json!({ "id": "remote-1", "node_id": "node-1", "status": "running" });

        // 1. Failed remote destroy must NOT release the seat and must preserve 502 + code/error.
        let failed = destroy_with_subscription(Some(&sub), true, &remote_vm, |_| async {
            Destroy {
                ok: false,
                http_status: Some(502),
                code: Some("node_unreachable".into()),
                error: Some("ssh offline".into()),
                action: "failed".into(),
                reclaim_pending: false,
            }
        })
        .await;
        assert!(!failed.ok);
        assert_eq!(failed.http_status, Some(502));
        assert_eq!(failed.code.as_deref(), Some("node_unreachable"));
        assert_eq!(failed.error.as_deref(), Some("ssh offline"));
        assert!(auth.actions.lock().unwrap().is_empty());

        // 2. Confirmed remote destroy must release the H2 seat at the Authority.
        let ok = destroy_with_subscription(Some(&sub), true, &remote_vm, |_| async {
            Destroy {
                ok: true,
                http_status: None,
                code: None,
                error: None,
                action: "removed".into(),
                reclaim_pending: false,
            }
        })
        .await;
        assert!(ok.ok, "expected ok destroy, got {ok:?}");
        assert_eq!(ok.action, "removed");
        assert_eq!(auth.actions.lock().unwrap().as_slice(), &["release"]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
