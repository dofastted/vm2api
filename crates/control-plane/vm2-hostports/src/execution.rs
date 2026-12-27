//! vm2-kernelops' [`KernelExecution`] — the slot-side execution layer the kernel installer,
//! kernel switch, fleet sync, dataplane batch and official-CC bootstrap drive — assembled from
//! this crate's pieces:
//!
//! | sub-port | implementation |
//! |---|---|
//! | `InstallOps` | [`HostInstallOps`] (layout, kernel restart, image check, stop / start through the lifecycle's runtime, admission / binding through `HostSubscription`, watchdog through vm2-slot's `WatchdogPort`) |
//! | `KernelSwitchRuntime` | [`HostSwitchRuntime`] |
//! | `FleetOps` | [`HostFleetOps`] |
//! | `OfficialCcExec` | [`HostOfficialCc`] |
//! | `DataplaneOps` | [`HostDataplaneOps`] |
//!
//! The seed publication (`initializeSlotSeedFiles`, [`crate::seed`]) and the CRAG rollback copy
//! (`prepareCragRollback` / `restoreCragRollback`, [`crate::rollback`]) are real (I2b). Steps
//! whose Node module has no Rust port yet answer a coded refusal instead of pretending
//! (DIFFERENCES H-7).
//! Hard rules: an unpinned local KVM runner is never image-outdated
//! (`naming::slot_container_image_mismatch`); a runner is never created here.

use crate::BoxFut;
use crate::host::{DockerHosts, node_id};
use crate::kernel::KernelSupervisor;
use crate::materialize::{LayoutCtx, materialize_dataplane};
use serde_json::{Value, json};
use std::sync::Arc;
use vm2_kernelops::install::{InstallOps, Rollback, StartOpts as InstallStart};
use vm2_kernelops::installer::KernelExecution;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::lifecycle::kernel_switch::{
    KernelRestart, KernelSwitchRuntime, LayoutFailure, ReleaseOutcome,
};

fn obj(v: &Value) -> JsObject {
    match from_serde(v) {
        JsValue::Object(o) => o,
        _ => JsObject::new(),
    }
}

fn val(o: &JsObject) -> Value {
    to_serde(&JsValue::Object(o.clone()))
}

fn unported(what: &str) -> Value {
    json!({ "ok": false, "code": format!("{what}_unported"), "error": format!("vm2d: {what} is not ported yet (vm2-hostports DIFFERENCES H-7)") })
}

/// The image id a slot's container should run (`None` = unknown).
pub type TargetImageFn = Arc<dyn Fn(&Value) -> Option<String> + Send + Sync>;
/// `installKernelTargets({ targets })` (the journalled installer).
pub type InstallFn = Arc<dyn Fn(Vec<Value>) -> BoxFut<'static, Value> + Send + Sync>;
/// `runKernelSync({ ids, routingConfig })`.
pub type KernelSyncFn = Arc<dyn Fn(Vec<String>, Value) -> BoxFut<'static, Value> + Send + Sync>;

/// Everything the execution layer reads (vm2d builds one).
#[derive(Clone)]
pub struct ExecDeps {
    pub project_root: std::path::PathBuf,
    pub env: vm2_slot::env::SlotEnv,
    pub docker: Arc<dyn DockerHosts>,
    pub kernel: Arc<KernelSupervisor>,
    pub wrap: vm2_kernelops::wrap::WrapFiles,
    pub package: Arc<vm2_crag::package::FsPackageTrust>,
    pub license: Arc<vm2_crag::license::slot::FsLicense>,
    /// The process's one CRAG host subscription (admission, install binding, stopped release).
    pub subscription: Option<Arc<vm2_crag::subscription::HostSubscription>>,
    /// The lifecycle (record reads, the runtime's start / stop).
    pub lifecycle: Arc<vm2_slot::lifecycle::SlotLifecycle>,
    /// `routing.json` as loaded.
    pub routing: Arc<dyn Fn() -> Value + Send + Sync>,
    /// `waitForSlotDrain(poolScheduler, [id])` → drained.
    pub wait_drain: Arc<dyn Fn(String) -> BoxFut<'static, bool> + Send + Sync>,
    /// `clearRustHealthCache(id)` + `poolScheduler.healthCache.delete(id)` + `unrestVmNode(id)`.
    pub reset_health: Arc<dyn Fn(&str) + Send + Sync>,
    /// `vmHasSchedulableCredential(record, projectRoot)`.
    pub schedulable_credential: Arc<dyn Fn(&Value) -> bool + Send + Sync>,
    /// The image the slot's container should run (resolved from the local daemon; `None` =
    /// unknown → never outdated).
    pub target_image_id: TargetImageFn,
    pub now_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
    /// `slotHost(vm)` for the seed publication (node slots once vm2d attaches the node runtime).
    pub seed_hosts: Arc<crate::seed::SeedHosts>,
    /// `getModelPolicy().models` for kernel.json `model_effort` (rust-kernel-supervisor.mjs:112
    /// `modelEffortTable`). vm2d passes the live model policy store (CATALOG); `None` keeps the
    /// table empty like a process without a policy.
    pub model_policy_models: ModelPolicyModels,
    /// Late-bound hooks for native telemetry (`kernel_telemetry_apply`, proxy geo lookup,
    /// inflight counter, darwin host check).
    pub telemetry_hooks: Arc<std::sync::OnceLock<crate::telemetry::TelemetryHooks>>,
    /// Late-bound hooks for Official CC bootstrap (`RefreshCoordinator` OAuth ops + `on_stats`).
    pub official_cc_hooks: Arc<std::sync::OnceLock<crate::official_cc::OfficialCcHooks>>,
}

/// The live `getModelPolicy().models` (`None` = no policy).
#[derive(Clone, Default)]
pub struct ModelPolicyModels(pub Option<Arc<dyn Fn() -> Option<Value> + Send + Sync>>);

impl ModelPolicyModels {
    fn get(&self) -> Option<JsObject> {
        let v = self.0.as_ref()?()?;
        match from_serde(&v) {
            JsValue::Object(o) => Some(o),
            _ => None,
        }
    }
}

impl ExecDeps {
    fn routing_js(&self) -> JsValue {
        from_serde(&(self.routing)())
    }

    fn dataplane_of(&self, vm: &Value) -> String {
        vm2_slot::engine::resolve_kernel_dataplane(&from_serde(vm), &self.routing_js())
            .unwrap_or("")
            .to_owned()
    }

    fn check_license(&self, vm: &Value, prefer_installed: bool) -> Value {
        let dp = self.dataplane_of(vm);
        self.license.check_license(vm, &dp, prefer_installed)
    }

    fn layout(&self, vm: &Value, dataplane: &str, uid: Option<u32>, gid: Option<u32>) -> Value {
        let lic = self.license.clone();
        let check = move |v: &Value| lic.check_license(v, "crag", false);
        let routing = self.routing_js();
        let ctx = LayoutCtx {
            project_root: &self.project_root,
            wrap: &self.wrap,
            package: &self.package,
            check_license: &check,
            routing: &routing,
        };
        materialize_dataplane(&ctx, vm, dataplane, uid, gid)
    }

    pub fn telemetry_hooks(&self) -> crate::telemetry::TelemetryHooks {
        self.telemetry_hooks.get().cloned().unwrap_or_default()
    }

    pub fn official_cc_hooks(&self) -> crate::official_cc::OfficialCcHooks {
        self.official_cc_hooks.get().cloned().unwrap_or_default()
    }

    pub(crate) fn clone_for_task(&self) -> Self {
        self.clone()
    }

    /// The host facts `kernel.json` of `vm` is planned with.
    fn with_kernel_ctx<T>(
        &self,
        vm: &Value,
        f: impl FnOnce(&vm2_slot::kernel_config::KernelCtx<'_>) -> T,
    ) -> T {
        let root = self.project_root.to_string_lossy().to_string();
        let models = self.model_policy_models.get();
        let ctx = vm2_slot::kernel_config::KernelCtx {
            project_root: &root,
            env: &self.env,
            routing_file: None,
            model_policy_models: models.as_ref(),
            process_arch: if cfg!(target_arch = "aarch64") {
                "arm64"
            } else {
                "x64"
            },
            dev_kvm: std::path::Path::new(concat!("/dev", "/kvm")).exists(),
            // Node slots are reached through their agent, not this host's vsock.
            vhost_vsock_usable: node_id(vm).is_none()
                && vm2_slot::kernel_config::host_vhost_vsock_usable(),
            crag_claude_version: crate::slothost::DEFAULT_CRAG_CLAUDE_VERSION,
            host: if node_id(vm).is_some() {
                vm2_cluster::node_boot::node_host_shape()
            } else {
                vm2_slot::kernel_config::HostShape::default()
            },
            privilege: vm2_slot::runfiles::Privilege::current(),
        };
        f(&ctx)
    }

    /// Whose identity this slot's telemetry would report (`KernelPlan::guest_identity`).
    pub fn guest_identity(
        &self,
        vm: &Value,
        routing: &Value,
    ) -> vm2_slot::kernel_config::GuestIdentity {
        let js = from_serde(vm);
        let opts = vm2_slot::kernel_config::KernelOpts {
            routing: Some(from_serde(routing)),
            ..Default::default()
        };
        self.with_kernel_ctx(vm, |ctx| {
            vm2_slot::kernel_config::plan_kernel_config(ctx, &js, &js, &JsObject::new(), "", &opts)
                .guest_identity
        })
    }

    fn kernel_ctx_write_routing(
        &self,
        vm: &Value,
        routing: JsValue,
    ) -> Result<(String, String, bool), String> {
        let js = from_serde(vm);
        let owner = vm2_slot::owner::runtime_file_owner(&js, &self.env);
        let tz = vm
            .get("timezone")
            .and_then(Value::as_str)
            .map(str::to_owned);
        self.with_kernel_ctx(vm, |ctx| {
            vm2_slot::kernel_config::write_kernel_config(
                ctx,
                &js,
                None,
                &vm2_slot::kernel_config::KernelOpts {
                    timezone: tz,
                    routing: Some(routing),
                    publish: false,
                    ..Default::default()
                },
                owner,
                &vm2_slot::util::SystemClock,
            )
        })
        .map(|k| (k.config_path, k.run_dir, k.changed))
        .map_err(|e| e.to_string())
    }

    pub fn write_kernel_config_with_routing(
        &self,
        vm: &Value,
        routing: &Value,
    ) -> Result<bool, String> {
        self.kernel_ctx_write_routing(vm, from_serde(routing))
            .map(|(_, _, changed)| changed)
    }

    fn kernel_ctx_write(&self, vm: &Value) -> Result<(String, String), String> {
        self.kernel_ctx_write_routing(vm, self.routing_js())
            .map(|(cfg, run, _)| (cfg, run))
    }

    /// `initializeSlotSeedFiles(projectRoot, vm, slotHost(vm), { routing, cragNativeTelemetry })`.
    pub async fn initialize_seed(
        &self,
        vm: &Value,
        routing: Option<Value>,
        crag_native_telemetry: Option<bool>,
    ) -> Result<(), crate::seed::SeedError> {
        crate::seed::initialize_for(
            &self.project_root,
            &self.env,
            &self.seed_hosts,
            &obj(vm),
            &crate::seed::InitOpts {
                routing: routing.as_ref().map(from_serde),
                disable_nonessential_traffic: None,
                crag_native_telemetry,
            },
        )
        .await
        .map(|_| ())
    }

    /// `seedFreshCliHome(projectRoot, vm, { routing, preinstallBoth })` (vm/vm-recreate.mjs:136):
    /// the seed files of a rebuilt / new home and, for a local slot, its kernel layout.
    /// `Err((code, message))` = Node's throw.
    pub fn seed_fresh_home(
        &self,
        vm: &Value,
        preinstall_both: bool,
    ) -> Result<(), (String, String)> {
        self.seed_fresh_home_at(vm, preinstall_both, (self.now_ms)())
    }

    /// [`Self::seed_fresh_home`] with the seed clock (`kin-seed.json` `seeded_at`) given.
    pub fn seed_fresh_home_at(
        &self,
        vm: &Value,
        preinstall_both: bool,
        now_ms: i64,
    ) -> Result<(), (String, String)> {
        let js = from_serde(vm);
        if vm2_slot::kind::runtime_kind(&js) == vm2_slot::kind::RuntimeKind::Host {
            return Ok(());
        }
        let routing = (self.routing)();
        let dp = self.dataplane_of(vm);
        let crag = dp == "crag";
        let root = self.project_root.to_string_lossy().to_string();
        let clock = vm2_slot::util::FixedClock(now_ms);
        let cx = crate::seed::SeedCtx {
            project_root: &root,
            env: &self.env,
            clock: &clock,
        };
        let obj_vm = obj(vm);
        crate::seed::write_slot_seed_files(
            &cx,
            &obj_vm,
            None,
            &crate::seed::WriteOpts {
                crag_native_telemetry: crag,
                routing: Some(from_serde(&routing)),
                ..Default::default()
            },
        )
        .map_err(|e| (e.code_or("seed_failed"), e.message))?;
        // Cluster payloads go in slot-bin, not the control plane's .kin home.
        if node_id(vm).is_some() {
            return Ok(());
        }
        let require = |r: Value| -> Result<Value, (String, String)> {
            if r.get("ok") == Some(&Value::Bool(false)) {
                let code = r
                    .get("code")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let msg = r
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| code.clone());
                return Err((code, msg));
            }
            Ok(r)
        };
        let (u, g) = self.owner_of(vm);
        let lic = self.license.clone();
        let check = move |v: &Value| lic.check_license(v, "crag", false);
        let routing = self.routing_js();
        let ctx = LayoutCtx {
            project_root: &self.project_root,
            wrap: &self.wrap,
            package: &self.package,
            check_license: &check,
            routing: &routing,
        };
        let kvm = vm2_slot::kind::is_kvm_runtime(&js);
        if preinstall_both {
            let wrap = require(crate::materialize::materialize_wrap_cli(&ctx, vm, u, g))?;
            let dest =
                std::path::PathBuf::from(wrap.get("dest").and_then(Value::as_str).unwrap_or(""));
            let cli = std::fs::metadata(dest.join(vm2_kernelops::wrap::WRAP_CLI_BIN))
                .is_ok_and(|m| m.is_file());
            if wrap.get("kernel_bin") != Some(&Value::Bool(true))
                || wrap.get("wrapper") != Some(&Value::Bool(true))
                || !cli
            {
                return Err((
                    "kernel_materialize_failed".into(),
                    "cli-node 安装不完整".into(),
                ));
            }
            if !kvm {
                require(crate::materialize::materialize_crag_v2(
                    &ctx, vm, u, g, false,
                ))?;
            }
        } else {
            let required = crag || (kvm && !vm2_slot::kind::is_codex_vm(&js));
            let laid =
                materialize_dataplane(&ctx, vm, if dp.is_empty() { "wrap" } else { &dp }, u, g);
            if required {
                require(laid)?;
            }
        }
        Ok(())
    }

    /// `collectSlotIdentity(projectRoot, vm)` over this host (`crate::identity`).
    pub async fn collect_identity(&self, vm: &Value) -> Value {
        let host = ExecIdentityHost { deps: self };
        crate::identity::collect_slot_identity(&self.project_root, vm, &host, None).await
    }

    fn owner_of(&self, vm: &Value) -> (Option<u32>, Option<u32>) {
        let o = vm2_slot::owner::slot_runtime_owner(&from_serde(vm), &self.env);
        let c = |x: f64| (x.fract() == 0.0 && x >= 0.0).then_some(x as u32);
        (c(o.uid), c(o.gid))
    }
}

/// `collectSlotIdentity`'s host: the guest script through the slot's daemon (`docker exec`, KVM
/// through `kin-guest-exec`), `syncNativeTelemetry` = rewrite kernel.json, `syncRun` = the
/// supervisor's node `run/` push.
struct ExecIdentityHost<'a> {
    deps: &'a ExecDeps,
}

impl crate::identity::IdentityHost for ExecIdentityHost<'_> {
    fn read_guest<'a>(&'a self, vm: &'a Value, timeout_ms: u64) -> BoxFut<'a, Value> {
        Box::pin(async move {
            let fail = |code: &str, message: String| json!({ "ok": false, "status": 502, "body": { "error": { "code": code, "message": message } } });
            let js = from_serde(vm);
            let argv = vec![
                "sh".to_owned(),
                "-c".to_owned(),
                crate::identity::READ_IDENTITY.to_owned(),
            ];
            let spec = vm2_slot::slot_exec::slot_exec_spec(&js, &argv, &Default::default());
            let container = vm2_slot::slot_exec::slot_exec_container(&js);
            let d = match self.deps.docker.docker_for(vm).await {
                Ok(d) => d,
                Err(e) => return fail("guest_identity_exec_failed", e.chars().take(300).collect()),
            };
            match d
                .exec_capture(
                    &container,
                    &spec,
                    std::time::Duration::from_millis(timeout_ms),
                    64 * 1024,
                )
                .await
            {
                Ok(out) if out.exit_code == 0 => {
                    let kind = match vm2_slot::kind::runtime_kind(&js) {
                        vm2_slot::kind::RuntimeKind::Kvm => "kvm",
                        vm2_slot::kind::RuntimeKind::Host => "host",
                        vm2_slot::kind::RuntimeKind::Docker => "docker",
                    };
                    let now = vm2_slot::util::iso_from_ms((self.deps.now_ms)());
                    crate::identity::guest_identity_answer(&out.stdout_text(), kind, &now)
                }
                Ok(out) => {
                    let err = out.stderr_text();
                    let t = vm2_slot::jscompat_local::json::js_trim(&err);
                    let msg = if t.is_empty() {
                        format!("Command failed with exit code {}", out.exit_code)
                    } else {
                        t.to_owned()
                    };
                    fail(
                        "guest_identity_exec_failed",
                        msg.chars().take(300).collect(),
                    )
                }
                Err(e) if e.code == "docker_timeout" => fail(
                    "guest_identity_timeout",
                    e.message.chars().take(300).collect(),
                ),
                Err(e) => fail(
                    "guest_identity_exec_failed",
                    e.message.chars().take(300).collect(),
                ),
            }
        })
    }
    fn sync_telemetry(&self, vm: &Value) -> Result<Value, String> {
        // `syncNativeTelemetry(vm, projectRoot)` (vm-runtime.mjs:943).
        let js = from_serde(vm);
        let native = false;
        let supported = !vm2_slot::kind::is_codex_vm(&js) && !native;
        let pol = vm2_slot::lifecycle::remove::default_seed_policy(
            js.get("seed_policy").and_then(JsValue::as_object),
        );
        let enabled = supported && crate::seed::is_telemetry_enabled(&pol);
        if !supported {
            return Ok(
                json!({ "wrote": false, "supported": supported, "enabled": enabled, "error": "telemetry_unsupported" }),
            );
        }
        self.deps.kernel_ctx_write(vm)?;
        Ok(json!({ "wrote": true, "supported": supported, "enabled": enabled, "changed": false }))
    }
    fn sync_run<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Result<(), String>> {
        self.deps.kernel.hooks.sync_run(vm)
    }
    fn now_iso(&self) -> String {
        vm2_slot::util::iso_from_ms((self.deps.now_ms)())
    }
}

/// The installer's execution layer.
pub struct HostInstallOps {
    pub deps: Arc<ExecDeps>,
    pub bind: bool,
}

impl InstallOps for HostInstallOps {
    fn dataplane(&self, vm: &Value) -> Option<String> {
        let d = self.deps.dataplane_of(vm);
        (!d.is_empty()).then_some(d)
    }
    fn is_custom_kvm(&self, vm: &Value) -> bool {
        vm2_slot::kind::is_custom_kvm_mode(&from_serde(vm), &Default::default(), &self.deps.env)
    }
    fn catalog(&self, desired: &Value) -> Vec<Value> {
        let cat = vm2_crag::kernel_catalog::CatalogEnv {
            package: self.deps.package.env().clone(),
            wrap_cli_root: self.deps.wrap.catalog.wrap_cli_root.clone(),
            kernel_bin: self.deps.wrap.catalog.kernel_bin.clone(),
        };
        cat.describe_for_slot(self.deps.package.digests(), Some(desired))
            .as_array()
            .cloned()
            .unwrap_or_default()
    }
    fn check_license(&self, vm: &Value, prefer_installed: bool) -> Value {
        self.deps.check_license(vm, prefer_installed)
    }
    fn wait_drain<'a>(&'a self, id: &'a str) -> BoxFut<'a, Value> {
        Box::pin(async move { json!({ "ok": (self.deps.wait_drain)(id.to_owned()).await }) })
    }
    fn kernel_health<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Value> {
        Box::pin(async move { self.deps.kernel.health(vm, 3000).await })
    }
    fn native_drained<'a>(&'a self, _vm: &'a Value) -> BoxFut<'a, Value> {
        // `checkNativeSlotDrained`: macOS native nodes only (never in vm2d).
        Box::pin(async { json!({ "ok": true }) })
    }
    fn prepare_rollback(&self, vm: &Value) -> Result<Option<Rollback>, String> {
        // `prepareCragRollback(projectRoot, vm, routing, checkCragLicense)`: a verified copy of
        // the installed CRAG distribution files, or a refusal (never an upgrade without one).
        let check = |v: &Value| self.deps.check_license(v, true);
        crate::rollback::prepare_crag_rollback(
            &self.deps.project_root,
            &self.deps.package,
            vm,
            &self.deps.routing_js(),
            &check,
        )
    }
    fn restore_rollback<'a>(
        &'a self,
        vm: &'a Value,
        rollback: &'a Rollback,
        boot_attempted: bool,
        hot_reload: bool,
    ) -> BoxFut<'a, Option<Value>> {
        Box::pin(async move {
            let adapter = HostRestore { ops: self };
            crate::rollback::restore_crag_rollback(
                &self.deps.package,
                &adapter,
                vm,
                rollback,
                boot_attempted,
                hot_reload,
            )
            .await
        })
    }
    fn inspect_container(&self, vm: &Value) -> Option<Value> {
        let docker = self.deps.docker.clone();
        let name = vm2_slot::slot_exec::slot_exec_container(&from_serde(vm));
        let v = vm.clone();
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async move {
                let d = docker.docker_for(&v).await.ok()?;
                d.inspect_container(&name).await.ok().flatten()
            })
        })
    }
    fn image_outdated(&self, container: Option<&Value>, vm: &Value) -> bool {
        let existing = container
            .and_then(|c| c.get("Image"))
            .and_then(Value::as_str);
        let target = (self.deps.target_image_id)(vm);
        vm2_slot::naming::slot_container_image_mismatch(
            &from_serde(vm),
            existing,
            target.as_deref(),
        )
    }
    fn stop<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Value> {
        Box::pin(async move {
            let h = self.deps.lifecycle.deps.runtime.stop(&obj(vm)).await;
            json!({ "ok": h.ok, "error": h.error, "action": h.action })
        })
    }
    fn suspend_restart<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Value> {
        Box::pin(async move {
            // `suspendVmRuntimeRestart`: restart policy `no` on the (stopped) container.
            let Ok(d) = self.deps.docker.docker_for(vm).await else {
                return json!({ "ok": false, "code": "kernel_restart_policy_failed" });
            };
            let name = vm2_slot::naming::container_name(
                vm.get("id").and_then(Value::as_str).unwrap_or(""),
            );
            match d.inspect_container(&name).await {
                Ok(None) => json!({ "ok": true }),
                Ok(Some(doc))
                    if doc
                        .get("HostConfig")
                        .and_then(|h| h.get("RestartPolicy"))
                        .and_then(|r| r.get("Name"))
                        .and_then(Value::as_str)
                        == Some("no") =>
                {
                    json!({ "ok": true })
                }
                Ok(Some(_)) => match d
                    .update_container(&name, &json!({ "RestartPolicy": { "Name": "no" } }))
                    .await
                {
                    Ok(()) => json!({ "ok": true }),
                    Err(e) => {
                        json!({ "ok": false, "code": "kernel_restart_policy_failed", "error": e.message })
                    }
                },
                Err(e) => {
                    json!({ "ok": false, "code": "kernel_restart_policy_failed", "error": e.message })
                }
            }
        })
    }
    fn materialize<'a>(&'a self, vm: &'a Value, uid: f64, gid: f64) -> BoxFut<'a, Value> {
        Box::pin(async move {
            let dp = self.deps.dataplane_of(vm);
            let c = |x: f64| (x.fract() == 0.0 && x >= 0.0).then_some(x as u32);
            self.deps
                .layout(vm, if dp.is_empty() { "wrap" } else { &dp }, c(uid), c(gid))
        })
    }
    fn deploy_baked<'a>(&'a self, vm: &'a Value, kernel: &'a str) -> BoxFut<'a, Value> {
        // `deployBakedKernel` → `pushKernelSelection(vm, projectRoot, kernel)` (node slots), a
        // throw mapped to `{ ok: false, code: error.code || 'kernel_materialize_failed', error }`.
        Box::pin(async move {
            let fail = |code: &str, error: &str| {
                let units: Vec<u16> = error.encode_utf16().take(300).collect();
                json!({ "ok": false, "code": if code.is_empty() { "kernel_materialize_failed" } else { code }, "error": String::from_utf16_lossy(&units) })
            };
            let Some(node_id) = node_id(vm) else {
                return json!({ "ok": false, "code": "not_cluster_slot", "error": "不是集群槽" });
            };
            let Some(node) = self.deps.seed_hosts.node.get() else {
                return fail("node_not_ready", "cluster node runtime is not attached");
            };
            let ns = match vm2_cluster::remote_slot::NodeSession::open(&node.mgr, &node_id).await {
                Ok(ns) => ns,
                Err(e) => return fail(&e.code, &e.message),
            };
            let bs = vm2_cluster::node_boot::BootSession {
                ns: &ns,
                rng: node.rng.as_ref(),
            };
            match vm2_cluster::node_boot::push_kernel_selection(
                &bs,
                &node.state,
                node.env.as_ref(),
                &from_serde(vm),
                kernel,
            )
            .await
            {
                Ok(v) => v,
                Err(e) => fail(&e.code, &e.message),
            }
        })
    }
    fn seed<'a>(&'a self, vm: &'a Value, native_telemetry: bool) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            self.deps
                .initialize_seed(vm, Some((self.deps.routing)()), Some(native_telemetry))
                .await
                .map_err(|e| e.code_or("kernel_seed_failed"))
        })
    }
    fn write_kernel_config(&self, vm: &Value) -> Result<Option<(String, String)>, String> {
        self.deps.kernel_ctx_write(vm).map(Some)
    }
    fn prepare_native_dirs(&self, run_dir: &str, uid: f64, gid: f64) -> Result<(), String> {
        // `prepareNativeDirectories(runDir, owner)` (kernel-install.mjs:307).
        let lower = run_dir.to_ascii_lowercase();
        let mnt = lower.strip_prefix("/mnt/").is_some_and(|r| {
            let b = r.as_bytes();
            !b.is_empty() && b[0].is_ascii_alphabetic() && (b.len() == 1 || b[1] == b'/')
        });
        if run_dir.is_empty() || !run_dir.starts_with('/') || mnt {
            return Err("crag_v2_private_directory_invalid".into());
        }
        let owner = vm2_slot::owner::FileOwner::Slot(vm2_slot::owner::SlotOwner { uid, gid });
        let privilege = vm2_slot::runfiles::Privilege::current();
        for name in ["crag-native-assets", "work"] {
            let dir = format!("{}/{name}", run_dir.trim_end_matches('/'));
            vm2_slot::kernel_config::ensure_host_private_dir(&dir, owner, privilege).map_err(
                |e| crate::seed::errno_code(&e).unwrap_or_else(|| "kernel_config_failed".into()),
            )?;
        }
        Ok(())
    }
    fn active_manifest(&self, vm: &Value) -> Option<Value> {
        let root = self.deps.project_root.to_string_lossy().to_string();
        let home = self
            .deps
            .project_root
            .join("vms")
            .join(vm.get("id").and_then(Value::as_str).unwrap_or(""))
            .join("cli-home");
        vm2_slot::kernel_config::active_crag_manifest_for_slot(
            &root,
            &from_serde(vm),
            &home.to_string_lossy(),
            &self.deps.env,
            if cfg!(target_arch = "aarch64") {
                "arm64"
            } else {
                "x64"
            },
        )
        .map(|o| val(&o))
    }
    fn start<'a>(&'a self, vm: &'a Value, opts: InstallStart) -> BoxFut<'a, Value> {
        Box::pin(async move {
            let b = self
                .deps
                .lifecycle
                .deps
                .runtime
                .start_ready(
                    &obj(vm),
                    vm2_slot::lifecycle::StartOpts {
                        recreate: opts.recreate,
                        // kernel-install.mjs:240-241 / :866-868: the install's own boot and the
                        // CRAG rollback boot run without a credential on the installed tree.
                        allow_missing_credential: opts.allow_missing_credential,
                        use_installed_crag: opts.use_installed_crag,
                        ..Default::default()
                    },
                )
                .await;
            // Node's `{ ...boot, rust, rust_ok }`: a started kernel is `rust.ok === true`, which is
            // what `restoreCragRollback` requires (kernel-install.mjs:243-247; SLOTFIX 12-13).
            crate::install_boot::start_ready_answer(&b)
        })
    }
    fn restart_kernel<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Value> {
        Box::pin(async move { self.deps.kernel.restart(vm, 30_000, true).await })
    }
    fn cancel_kernel_start(&self, id: &str) {
        self.deps.kernel.cancel(id);
    }
    fn has_schedulable_credential(&self, vm: &Value) -> bool {
        (self.deps.schedulable_credential)(vm)
    }
    fn runtime_admission<'a>(
        &'a self,
        desired: &'a Value,
        run: BoxFut<'a, Value>,
    ) -> BoxFut<'a, Value> {
        // `withCragRuntimeAdmission(desired, projectRoot, { routing, install: true }, run)`
        // (kernel-install.mjs:946 → slot-runtime-admission.mjs:16): only a desired CRAG data
        // plane goes through the subscription, so a switch back to wrap is not seat-checked.
        // The switch's own slot start / rollback restart re-enter this admission instead of
        // being refused by it (`HostSubscription::with_runtime_admission`, CRAGFIX 12-12).
        Box::pin(async move {
            match &self.deps.subscription {
                Some(s) if self.deps.dataplane_of(desired) == "crag" => {
                    s.with_runtime_admission(desired, true, self.bind, || run)
                        .await
                }
                _ => run.await,
            }
        })
    }
    fn authorize_install<'a>(
        &'a self,
        desired: &'a Value,
        allow_legacy_reissue: bool,
    ) -> Option<BoxFut<'a, Result<(), String>>> {
        if !self.bind {
            return None;
        }
        let s = self.deps.subscription.clone()?;
        Some(Box::pin(async move {
            s.authorize_install(desired, allow_legacy_reissue)
                .await
                .map(|_| ())
                .map_err(|e| e.code)
        }))
    }
    fn release_stopped_binding<'a>(
        &'a self,
        vm: &'a Value,
    ) -> Option<BoxFut<'a, Result<Value, String>>> {
        let s = self.deps.subscription.clone()?;
        Some(Box::pin(async move {
            s.release_stopped_binding::<fn() -> BoxFut<'static, bool>>(vm, None)
                .await
                .map(|r| json!({ "released": r.released, "stopped": r.stopped, "reclaim_supported": r.reclaim_supported, "reclaim_pending": r.reclaim_pending }))
                .map_err(|e| e.code)
        }))
    }
    fn watchdog_hold<'a>(&'a self, id: &'a str, owner: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move { self.deps.lifecycle.deps.watchdog.hold(id, owner) })
    }
    fn watchdog_release(&self, id: &str, owner: &str) {
        self.deps.lifecycle.deps.watchdog.release(id, owner)
    }
    fn watchdog_reset(&self, id: &str) {
        let _ = self.deps.lifecycle.deps.watchdog.reset(id);
    }
    fn reset_health(&self, id: &str) {
        (self.deps.reset_health)(id)
    }
    fn now_ms(&self) -> i64 {
        (self.deps.now_ms)()
    }
}

/// `restoreCragRollback`'s ops over the install layer (`stopSlot`, `suspendVmRuntimeRestart`,
/// `startSlotReady(..., { allowMissingCredential, useInstalledCrag })`, `restartRustKernel`,
/// authenticated `rustKernelHealth`, `checkCragLicense({ preferInstalled })`, record patches).
struct HostRestore<'a> {
    ops: &'a HostInstallOps,
}

impl crate::rollback::RestoreOps for HostRestore<'_> {
    fn read_record(&self, id: &str) -> Option<Value> {
        self.ops.deps.lifecycle.read_record(id).map(|r| val(&r))
    }
    fn patch_record<'a>(
        &'a self,
        id: &'a str,
        f: Box<dyn FnOnce(&mut JsObject) + Send + 'a>,
    ) -> BoxFut<'a, Option<Value>> {
        Box::pin(async move {
            self.ops
                .deps
                .lifecycle
                .patch_record(id, move |r| {
                    f(r);
                    vm2_slot::vm_file::Patch::Mutated
                })
                .await
                .ok()
                .flatten()
                .map(|r| val(&r))
        })
    }
    fn stop<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Value> {
        InstallOps::stop(self.ops, vm)
    }
    fn suspend_restart<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Value> {
        InstallOps::suspend_restart(self.ops, vm)
    }
    fn check_license(&self, vm: &Value) -> Value {
        self.ops.deps.check_license(vm, true)
    }
    fn start<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Value> {
        InstallOps::start(
            self.ops,
            vm,
            InstallStart {
                recreate: false,
                allow_missing_credential: true,
                use_installed_crag: true,
            },
        )
    }
    fn restart_kernel<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Value> {
        InstallOps::restart_kernel(self.ops, vm)
    }
    fn health<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Value> {
        Box::pin(async move { self.ops.deps.kernel.health_authenticated(vm).await })
    }
    fn has_credential(&self, record: &Value) -> bool {
        (self.ops.deps.schedulable_credential)(record)
    }
    fn is_custom_kvm(&self, vm: &Value) -> bool {
        InstallOps::is_custom_kvm(self.ops, vm)
    }
    fn now_ms(&self) -> i64 {
        (self.ops.deps.now_ms)()
    }
}

/// The kernel-switch runtime (`kernelPolicyOps`).
pub struct HostSwitchRuntime {
    pub deps: Arc<ExecDeps>,
}

impl KernelSwitchRuntime for HostSwitchRuntime {
    fn project_crag_license<'a>(
        &'a self,
        desired: &'a JsObject,
    ) -> vm2_slot::lifecycle::BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let v = val(desired);
            let Ok(Some(code)) = self.deps.license.read_universal_code() else {
                return Ok(());
            };
            if node_id(&v).is_some() {
                return Err("remote_grant_unwired".into());
            }
            self.deps
                .license
                .project_local_grant(&v, &code)
                .map(|_| ())
                .map_err(|e| e.code)
        })
    }
    fn initialize_seed<'a>(
        &'a self,
        desired: &'a JsObject,
    ) -> vm2_slot::lifecycle::BoxFut<'a, Result<(), ()>> {
        Box::pin(async move {
            self.deps
                .initialize_seed(&val(desired), Some((self.deps.routing)()), None)
                .await
                .map_err(|e| {
                    tracing::warn!(error = %e, code = ?e.code, "[kernel-switch] seed publication failed");
                })
        })
    }
    fn materialize_dataplane<'a>(
        &'a self,
        saved: &'a JsObject,
        dataplane: &'a str,
    ) -> vm2_slot::lifecycle::BoxFut<'a, Result<(), LayoutFailure>> {
        Box::pin(async move {
            let v = val(saved);
            let (u, g) = self.deps.owner_of(&v);
            let r = self.deps.layout(&v, dataplane, u, g);
            if r.get("ok") == Some(&Value::Bool(true)) {
                Ok(())
            } else {
                Err((
                    r.get("code").and_then(Value::as_str).map(str::to_owned),
                    r.get("error").and_then(Value::as_str).map(str::to_owned),
                ))
            }
        })
    }
    fn write_kernel_config<'a>(
        &'a self,
        saved: &'a JsObject,
    ) -> vm2_slot::lifecycle::BoxFut<'a, ()> {
        Box::pin(async move {
            let _ = self.deps.kernel_ctx_write(&val(saved));
        })
    }
    fn restart_kernel<'a>(
        &'a self,
        saved: &'a JsObject,
        bind_subscription: bool,
    ) -> vm2_slot::lifecycle::BoxFut<'a, KernelRestart> {
        Box::pin(async move {
            let v = val(saved);
            let run = async { self.deps.kernel.restart(&v, 30_000, false).await };
            let r = match &self.deps.subscription {
                Some(s) => {
                    s.with_runtime_admission(&v, false, bind_subscription, || run)
                        .await
                }
                None => run.await,
            };
            (
                r.get("ok") == Some(&Value::Bool(true)),
                r.get("reason")
                    .or_else(|| r.get("code"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                r.get("error").and_then(Value::as_str).map(str::to_owned),
            )
        })
    }
    fn release_supported(&self) -> bool {
        self.deps.subscription.is_some()
    }
    fn release_stopped_binding<'a>(
        &'a self,
        saved: &'a JsObject,
    ) -> vm2_slot::lifecycle::BoxFut<'a, Result<ReleaseOutcome, String>> {
        Box::pin(async move {
            let Some(s) = &self.deps.subscription else {
                return Ok(ReleaseOutcome::default());
            };
            s.release_stopped_binding::<fn() -> BoxFut<'static, bool>>(&val(saved), None)
                .await
                .map(|r| ReleaseOutcome {
                    released: r.released,
                    needs_stop: r.stopped,
                    reclaim_pending: r.reclaim_pending,
                })
                .map_err(|e| e.code)
        })
    }
}

/// The fleet layer of `syncInstalledKernels`.
pub struct HostFleetOps {
    pub deps: Arc<ExecDeps>,
    pub installer: Option<InstallFn>,
}

fn js_fail(code: &str) -> JsObject {
    obj(
        &json!({ "ok": false, "code": code, "error": format!("vm2d: {code} (vm2-hostports DIFFERENCES H-7)") }),
    )
}

impl vm2_slot::fleet::FleetOps for HostFleetOps {
    fn reload<'a>(&'a self, vm: &'a JsObject) -> vm2_slot::lifecycle::BoxFut<'a, JsObject> {
        Box::pin(async move {
            let r = self.deps.lifecycle.deps.runtime.reload(vm).await;
            let mut o = JsObject::new().with("ok", r.ok);
            if let Some(c) = r.code {
                o.set("code", c);
            }
            if let Some(e) = r.error {
                o.set("error", e);
            }
            o
        })
    }
    fn wait_ready<'a>(
        &'a self,
        vm: &'a JsObject,
    ) -> vm2_slot::lifecycle::BoxFut<'a, Option<String>> {
        Box::pin(async move {
            let v = val(vm);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            loop {
                let h = self.deps.kernel.health(&v, 1000).await;
                if vm2_kernelops::health::reachable(&h) {
                    return None;
                }
                if std::time::Instant::now() >= deadline {
                    return Some(
                        h.get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("worker not ready")
                            .to_owned(),
                    );
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        })
    }
    fn collect<'a>(&'a self, vm: &'a JsObject) -> vm2_slot::lifecycle::BoxFut<'a, JsObject> {
        Box::pin(async move { obj(&self.deps.collect_identity(&val(vm)).await) })
    }
    fn telemetry<'a>(&'a self, vm: &'a JsObject) -> vm2_slot::lifecycle::BoxFut<'a, JsObject> {
        Box::pin(async move {
            let v = val(vm);
            let routing = (self.deps.routing)();
            let res = crate::telemetry::apply_native_telemetry(
                &self.deps, &v, &routing, false, 6000, true,
            )
            .await;
            obj(&res)
        })
    }
    fn inspect(&self, vm: &JsObject) -> Option<vm2_slot::naming::InspectInfo> {
        let v = val(vm);
        let name =
            vm2_slot::naming::container_name(v.get("id").and_then(Value::as_str).unwrap_or(""));
        let docker = self.deps.docker.clone();
        let doc = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async move {
                let d = docker.docker_for(&v).await.ok()?;
                d.inspect_container(&name).await.ok().flatten()
            })
        })?;
        let line = vm2_slot::docker_engine::render_inspect_line(&from_serde(&doc));
        let name = vm2_slot::naming::container_name(
            val(vm).get("id").and_then(Value::as_str).unwrap_or(""),
        );
        Some(vm2_slot::naming::parse_inspect_stdout(&name, &line, ""))
    }
    fn target_image_id(&self, vm: &JsObject) -> Option<String> {
        (self.deps.target_image_id)(&val(vm))
    }
    fn crag_target(&self, vm: Option<&JsObject>) -> (String, bool) {
        self.deps.package.env().catalog_target(vm.map(val).as_ref())
    }
    fn crag_entry(&self, arch: &str, custom: bool) -> Option<JsObject> {
        let cat = vm2_crag::kernel_catalog::CatalogEnv {
            package: self.deps.package.env().clone(),
            wrap_cli_root: self.deps.wrap.catalog.wrap_cli_root.clone(),
            kernel_bin: self.deps.wrap.catalog.kernel_bin.clone(),
        };
        cat.describe_for_target(self.deps.package.digests(), arch, custom)
            .as_array()?
            .iter()
            .find(|e| e.get("id").and_then(Value::as_str) == Some("crag"))
            .map(obj)
    }
    fn lay_out<'a>(
        &'a self,
        vm: &'a JsObject,
        dataplane: &'a str,
    ) -> vm2_slot::lifecycle::BoxFut<'a, JsObject> {
        Box::pin(async move {
            let v = val(vm);
            let (u, g) = self.deps.owner_of(&v);
            obj(&self.deps.layout(&v, dataplane, u, g))
        })
    }
    fn inspect_kernel<'a>(
        &'a self,
        vm: &'a JsObject,
        dataplane: &'a str,
    ) -> vm2_slot::lifecycle::BoxFut<'a, JsObject> {
        Box::pin(async move {
            // `inspectKernelChanges(projectRoot, [vm], { routing })` (wrap-cli-runtime.mjs:2385).
            let lic = self.deps.license.clone();
            let check = move |v: &Value| lic.check_license(v, "crag", false);
            let routing = self.deps.routing_js();
            let ctx = LayoutCtx {
                project_root: &self.deps.project_root,
                wrap: &self.deps.wrap,
                package: &self.deps.package,
                check_license: &check,
                routing: &routing,
            };
            obj(&crate::materialize::inspect_kernel_change(
                &ctx,
                &val(vm),
                dataplane,
            ))
        })
    }
    fn restart_kernel<'a>(&'a self, vm: &'a JsObject) -> vm2_slot::lifecycle::BoxFut<'a, JsObject> {
        Box::pin(async move {
            let v = val(vm);
            if let Err(e) = self.deps.kernel_ctx_write(&v) {
                return obj(&json!({ "ok": false, "reason": "kernel_config_failed", "error": e }));
            }
            let r = self.deps.kernel.restart(&v, 30_000, false).await;
            obj(
                &json!({ "ok": r["ok"], "reason": r.get("reason").cloned().unwrap_or(Value::Null), "error": r.get("error").cloned().unwrap_or(Value::Null) }),
            )
        })
    }
    fn crag_manifest(&self, vm: &JsObject) -> Option<JsObject> {
        let v = val(vm);
        let root = self.deps.project_root.to_string_lossy().to_string();
        let home = self
            .deps
            .project_root
            .join("vms")
            .join(v.get("id").and_then(Value::as_str).unwrap_or(""))
            .join("cli-home");
        vm2_slot::kernel_config::active_crag_manifest_for_slot(
            &root,
            &from_serde(&v),
            &home.to_string_lossy(),
            &self.deps.env,
            if cfg!(target_arch = "aarch64") {
                "arm64"
            } else {
                "x64"
            },
        )
    }
    fn install<'a>(&'a self, targets: &'a [JsObject]) -> vm2_slot::lifecycle::BoxFut<'a, JsObject> {
        Box::pin(async move {
            match &self.installer {
                Some(f) => obj(&f(targets.iter().map(val).collect()).await),
                None => js_fail("installer_unwired"),
            }
        })
    }
}

/// `sameMemoryLimit(a, b)`.
fn same_memory(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

/// `formatMemoryLimit(bytes)`.
pub fn format_memory_limit(n: f64) -> Option<String> {
    if !n.is_finite() || n <= 0.0 {
        return None;
    }
    let gi = 1024f64.powi(3);
    let mi = 1024f64.powi(2);
    let num = |x: f64| vm2_slot::jscompat_local::json::js_number_to_string(x);
    Some(if n % gi == 0.0 {
        format!("{}g", num(n / gi))
    } else if n % mi == 0.0 {
        format!("{}m", num(n / mi))
    } else {
        format!("{}m", num((n / mi).round().max(1.0)))
    })
}

/// A recorded pid can belong to another process after a restart, so require the resident
/// subcommand and this slot's container as whole arguments. An unreadable `/proc` entry counts as
/// not ours.
fn is_slot_helper(pid: libc::pid_t, container: &str) -> bool {
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let has = |want: &str| cmdline.split(|b| *b == 0).any(|arg| arg == want.as_bytes());
    !container.is_empty() && has(crate::official_cc::RESIDENT_SUBCOMMAND) && has(container)
}

/// `stopHostPidFile(pidFile)`: TERM the recorded pid when it is still this slot's helper, remove
/// the file.
fn stop_host_pid_file(p: &std::path::Path, vm: &Value) {
    let pid = std::fs::read_to_string(p)
        .ok()
        .and_then(|t| t.trim().parse::<f64>().ok())
        .filter(|n| n.is_finite() && *n > 1.0 && n.fract() == 0.0 && *n <= f64::from(i32::MAX));
    if let Some(pid) = pid.map(|n| n as libc::pid_t)
        && is_slot_helper(
            pid,
            &vm2_slot::slot_exec::slot_exec_container(&from_serde(vm)),
        )
    {
        // SAFETY: TERM to the helper pid verified above (Node `process.kill`).
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }
    let _ = std::fs::remove_file(p);
}

/// `officialCcMarkedPidsScript('kill "${d#/proc/}" 2>/dev/null')` (marker `KIN_OFFICIAL_CC=1`).
pub const OFFICIAL_CC_KILL_LEFTOVERS: &str = r#"for d in /proc/[0-9]*; do tr '\0' '\n' < "$d/environ" 2>/dev/null | grep -qx 'KIN_OFFICIAL_CC=1' || continue; kill "${d#/proc/}" 2>/dev/null; done; exit 0"#;

/// The exec that kills marked official-CC processes in a slot.
fn official_cc_leftover_spec(
    vm: &Value,
    env: &vm2_slot::env::SlotEnv,
) -> vm2_slot::docker_engine::ExecSpec {
    let argv = vec![
        "sh".to_owned(),
        "-c".to_owned(),
        OFFICIAL_CC_KILL_LEFTOVERS.to_owned(),
    ];
    let js = from_serde(vm);
    // Docker slots run with `cap_drop: ALL`, so their root cannot read or signal the CLI
    // user's processes; a KVM guest's root can.
    let user = if vm2_slot::kind::is_kvm_runtime(&js) {
        "0".to_owned()
    } else {
        crate::official_cc::official_cc_exec_user(vm, env)
    };
    let opts = vm2_slot::slot_exec::SlotExecOpts {
        user: Some(user),
        ..Default::default()
    };
    vm2_slot::slot_exec::slot_exec_spec(&js, &argv, &opts)
}

impl HostOfficialCc {
    /// `stopOfficialCcLeftovers(vmId, vm)`: `docker exec <slot> sh -c <kill marked pids>`
    /// (10 s, result ignored like Node's callers).
    async fn stop_leftovers(&self, vm: &Value) {
        let js = from_serde(vm);
        let spec = official_cc_leftover_spec(vm, &self.deps.env);
        let container = vm2_slot::slot_exec::slot_exec_container(&js);
        if let Ok(d) = self.deps.docker.docker_for(vm).await {
            let _ = d
                .exec_capture(
                    &container,
                    &spec,
                    std::time::Duration::from_secs(10),
                    64 * 1024,
                )
                .await;
        }
    }

    /// `inspectContainerMemory(id)` (`{{.HostConfig.Memory}}` → `formatMemoryLimit`).
    async fn container_memory(&self, vm: &Value) -> Option<String> {
        let name =
            vm2_slot::naming::container_name(vm.get("id").and_then(Value::as_str).unwrap_or(""));
        let d = self.deps.docker.docker_for(vm).await.ok()?;
        let doc = d.inspect_container(&name).await.ok()??;
        format_memory_limit(doc.pointer("/HostConfig/Memory").and_then(Value::as_f64)?)
    }

    /// `applyContainerMemory(id, memory, vm)`: KVM skipped; else `docker update --memory M
    /// --memory-swap M` → ok.
    async fn apply_memory(&self, vm: &Value, memory: &str) -> bool {
        if vm2_slot::kind::is_kvm_runtime(&from_serde(vm)) {
            return true;
        }
        let mem = memory.trim().to_lowercase();
        let Some(bytes) = vm2_slot::engine_create::ram_in_bytes(&mem) else {
            return false;
        };
        let name =
            vm2_slot::naming::container_name(vm.get("id").and_then(Value::as_str).unwrap_or(""));
        let Ok(d) = self.deps.docker.docker_for(vm).await else {
            return false;
        };
        d.update_container(&name, &json!({ "Memory": bytes, "MemorySwap": bytes }))
            .await
            .is_ok()
    }
}

/// The official-CC bootstrap's in-slot execution layer (`official-cc-bootstrap.mjs` H-20).
pub struct HostOfficialCc {
    pub deps: Arc<ExecDeps>,
}

impl vm2_slot::official_cc::OfficialCcExec for HostOfficialCc {
    fn supported(&self, vm: &JsObject) -> bool {
        node_id(&val(vm)).is_none()
    }
    fn arch_mismatch(&self, vm: &JsObject) -> Option<(String, String)> {
        crate::official_cc::official_cc_arch_mismatch(
            &self.deps.project_root,
            &val(vm),
            &self.deps.env,
            &self.deps.package,
        )
    }
    fn idle_memory<'a>(
        &'a self,
        vm: &'a JsObject,
        init: &'a str,
        resident: bool,
    ) -> vm2_slot::lifecycle::BoxFut<'a, String> {
        // `keepResident ? slotIdleMemory(vm, routing)
        //   : chooseIdleMemory(inspectContainerMemory(id), init, slotIdleMemory(vm, routing))`.
        Box::pin(async move {
            let v = val(vm);
            let idle = vm2_slot::capacity::slot_memory(&from_serde(&v), &self.deps.routing_js());
            if resident {
                return idle;
            }
            let current = self.container_memory(&v).await;
            match current {
                Some(c) if !same_memory(&c, init) => c,
                _ => idle,
            }
        })
    }
    fn raise_memory<'a>(
        &'a self,
        vm: &'a JsObject,
        init: &'a str,
    ) -> vm2_slot::lifecycle::BoxFut<'a, ()> {
        // `stopOfficialCcResident(id, projectRoot)` (host pid files) + `applyContainerMemory(id, init)`.
        Box::pin(async move {
            let v = val(vm);
            let id = v.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
            for name in ["resident", "bridge"] {
                stop_host_pid_file(
                    &self
                        .deps
                        .project_root
                        .join("vms")
                        .join(&id)
                        .join("run")
                        .join(format!("official-cc-{name}.pid")),
                    &v,
                );
            }
            // `stopOfficialCcLeftovers(vmId)` — Node passes only the id here (`{ id }`).
            self.stop_leftovers(&json!({ "id": id })).await;
            let _ = self.apply_memory(&v, init).await;
        })
    }
    fn restore_memory<'a>(
        &'a self,
        vm: &'a JsObject,
        idle: &'a str,
    ) -> vm2_slot::lifecycle::BoxFut<'a, bool> {
        // `restoreSlotMemoryAfterOfficialCc(id, idle, { vm })` → applyContainerMemory ok.
        Box::pin(async move {
            let v = val(vm);
            // `stopOfficialCcLeftovers(vmId, vm)` (keepCli false).
            self.stop_leftovers(&v).await;
            let mem = if idle.is_empty() {
                vm2_slot::capacity::slot_memory(&from_serde(&v), &self.deps.routing_js())
            } else {
                idle.to_owned()
            };
            self.apply_memory(&v, &mem).await
        })
    }
    fn reload_if_desynced<'a>(&'a self, vm: &'a JsObject) -> vm2_slot::lifecycle::BoxFut<'a, ()> {
        Box::pin(async move {
            let v = val(vm);
            if crate::official_cc::is_slot_proxy_desynced(
                &self.deps.project_root,
                &v,
                &self.deps.env,
            ) {
                let _ = self.deps.lifecycle.deps.runtime.reload(vm).await;
            }
        })
    }
    fn force_refresh<'a>(
        &'a self,
        vm: &'a JsObject,
    ) -> vm2_slot::lifecycle::BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let hooks = self.deps.official_cc_hooks();
            let Some(refresh) = hooks.force_refresh else {
                return Err("official_cc_refresh_unwired".to_owned());
            };
            refresh(val(vm), 60_000).await
        })
    }
    fn stage_native_cli<'a>(&'a self, vm: &'a JsObject) -> vm2_slot::lifecycle::BoxFut<'a, bool> {
        Box::pin(async move {
            let v = val(vm);
            if node_id(&v).is_some() {
                return true;
            }
            let mut staged = crate::official_cc::official_cc_native_cli(
                &self.deps.project_root,
                &v,
                &self.deps.env,
            );
            if !staged.exists() {
                let (u, g) = self.deps.owner_of(&v);
                let lic = self.deps.license.clone();
                let check = move |r: &Value| lic.check_license(r, "crag", false);
                let routing = self.deps.routing_js();
                let ctx = LayoutCtx {
                    project_root: &self.deps.project_root,
                    wrap: &self.deps.wrap,
                    package: &self.deps.package,
                    check_license: &check,
                    routing: &routing,
                };
                let env = self.deps.package.env();
                // A published tree of a slot serving CRAG is its inference kernel: only a kernel
                // sync may replace it. Custom-OS slots repair the shared store instead.
                let protected = !env.is_custom_os_slot(Some(&v))
                    && env
                        .installed_root(&v)
                        .is_some_and(|p| p.join("manifest.json").is_file())
                    && crate::materialize::is_crag_inference_slot(env, &v, &routing);
                let vm_id = v.get("id").and_then(Value::as_str).unwrap_or("");
                if protected {
                    tracing::warn!(
                        vm = %vm_id,
                        "[official-cc] native Claude missing on an active CRAG slot; its kernel files were left alone"
                    );
                } else {
                    let r = crate::materialize::materialize_crag_v2(&ctx, &v, u, g, false);
                    if r.get("ok") != Some(&Value::Bool(true)) {
                        tracing::warn!(
                            vm = %vm_id,
                            code = r["code"].as_str().unwrap_or(""),
                            error = r["error"].as_str().unwrap_or(""),
                            "[official-cc] staging the CRAG native Claude failed"
                        );
                    }
                }
                staged = crate::official_cc::official_cc_native_cli(
                    &self.deps.project_root,
                    &v,
                    &self.deps.env,
                );
            }
            staged.exists()
        })
    }
    fn version<'a>(&'a self, vm: &'a JsObject) -> vm2_slot::lifecycle::BoxFut<'a, Option<String>> {
        Box::pin(async move {
            crate::official_cc::run_official_cc_version(
                &self.deps.project_root,
                &val(vm),
                &self.deps.env,
            )
            .await
        })
    }
    fn hello<'a>(
        &'a self,
        vm: &'a JsObject,
        prompt: &'a str,
        timeout_ms: f64,
    ) -> vm2_slot::lifecycle::BoxFut<'a, JsObject> {
        Box::pin(async move {
            let ms = if timeout_ms.is_finite() && timeout_ms > 0.0 {
                timeout_ms as u64
            } else {
                240_000
            };
            let res = crate::official_cc::run_official_cc_turn(
                &self.deps.project_root,
                &val(vm),
                &self.deps.env,
                prompt,
                ms,
            )
            .await;
            obj(&res)
        })
    }
    fn usage<'a>(&'a self, vm: &'a JsObject) -> vm2_slot::lifecycle::BoxFut<'a, JsObject> {
        Box::pin(async move {
            let hooks = self.deps.official_cc_hooks();
            let Some(oauth_op) = hooks.oauth_op else {
                return obj(&json!({
                    "ok": false,
                    "code": 1,
                    "timed_out": false,
                    "error": "official_cc_oauth_unwired",
                    "stats": null,
                    "attempts": 0,
                }));
            };
            let res = crate::official_cc::run_official_cc_usage(&val(vm), &oauth_op, 60_000).await;
            obj(&res)
        })
    }
    fn account<'a>(&'a self, vm: &'a JsObject) -> vm2_slot::lifecycle::BoxFut<'a, JsObject> {
        Box::pin(async move {
            let hooks = self.deps.official_cc_hooks();
            let Some(oauth_op) = hooks.oauth_op else {
                return obj(&json!({
                    "account_tier": null,
                    "subscription_type": null,
                    "rate_limit_tier": null,
                    "subscription_profile": null,
                    "email": null,
                    "account_uuid": null,
                    "org_uuid": null,
                    "profile_ok": false,
                    "profile_error": "official_cc_oauth_unwired",
                    "available_models": null,
                    "models_error": "official_cc_oauth_unwired",
                }));
            };
            let res = crate::official_cc::collect_official_cc_account(
                &val(vm),
                &oauth_op,
                (self.deps.now_ms)(),
            )
            .await;
            obj(&res)
        })
    }
    fn on_stats<'a>(
        &'a self,
        vm_id: &'a str,
        stats: &'a JsObject,
    ) -> vm2_slot::lifecycle::BoxFut<'a, ()> {
        Box::pin(async move {
            let hooks = self.deps.official_cc_hooks();
            if let Some(cb) = hooks.on_stats {
                cb(vm_id.to_owned(), val(stats)).await;
            }
        })
    }
    fn apply_seed<'a>(&'a self, vm: &'a JsObject) -> vm2_slot::lifecycle::BoxFut<'a, bool> {
        // `applySeedAfterOfficialInit(homeDir, vm, null, projectRoot)` →
        // `writeSlotSeedFiles(root, { ...vm, seed_policy: seed }, seed).wrote`.
        Box::pin(async move {
            let pol = vm2_slot::lifecycle::remove::default_seed_policy(
                vm.get("seed_policy")
                    .filter(|v| v.truthy())
                    .and_then(JsValue::as_object),
            );
            let mut v = vm.clone();
            v.set("seed_policy", pol.clone());
            let root = self.deps.project_root.to_string_lossy().to_string();
            let cx = crate::seed::SeedCtx {
                project_root: &root,
                env: &self.deps.env,
                clock: &vm2_slot::util::SystemClock,
            };
            crate::seed::write_slot_seed_files(&cx, &v, Some(&pol), &Default::default())
                .is_ok_and(|r| r.get("wrote") == Some(&JsValue::Bool(true)))
        })
    }
    fn collect_identity<'a>(&'a self, vm: &'a JsObject) -> vm2_slot::lifecycle::BoxFut<'a, ()> {
        Box::pin(async move {
            let _ = self.deps.collect_identity(&val(vm)).await;
        })
    }
    fn keep_resident<'a>(&'a self, vm: &'a JsObject) -> vm2_slot::lifecycle::BoxFut<'a, JsObject> {
        Box::pin(async move {
            let v = val(vm);
            let id = v.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
            let idle = vm2_slot::capacity::slot_memory(&from_serde(&v), &self.deps.routing_js());
            // `restoreSlotMemoryAfterOfficialCc(vmId, idleMemory, { keepCli: true, vm })`
            let _ = self.apply_memory(&v, &idle).await;
            // `persistSlotRuntimeMemory(projectRoot, vmId, idleMemory)`
            if !id.is_empty() && !idle.is_empty() {
                let mem = idle.clone();
                let now_iso = vm2_slot::util::iso_from_ms((self.deps.now_ms)());
                let _ = self
                    .deps
                    .lifecycle
                    .patch_record(&id, move |rec| {
                        let mut rt = rec
                            .get("runtime")
                            .and_then(JsValue::as_object)
                            .cloned()
                            .unwrap_or_default();
                        rt.set("memory", mem.as_str());
                        rec.set("runtime", JsValue::Object(rt));
                        rec.set("updated_at", now_iso.as_str());
                        vm2_slot::vm_file::Patch::Mutated
                    })
                    .await;
            }
            let host_pid = match crate::official_cc::start_official_cc_resident_process(
                &self.deps.project_root,
                &v,
                &self.deps.env,
            ) {
                Ok(pid) => pid,
                Err(e) => {
                    return obj(&json!({
                        "ok": false,
                        "host_pid": null,
                        "guest_pid": null,
                        "error": e,
                    }));
                }
            };
            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
            let (running, guest_pid) = crate::official_cc::inspect_official_cc_resident(&v).await;
            obj(&json!({
                "ok": running,
                "host_pid": host_pid,
                "guest_pid": guest_pid,
                "error": if running { Value::Null } else { json!("resident claude failed to stay running") },
            }))
        })
    }
    fn finalize_telemetry<'a>(
        &'a self,
        vm: &'a JsObject,
    ) -> vm2_slot::lifecycle::BoxFut<'a, Option<JsObject>> {
        Box::pin(async move {
            let v = val(vm);
            let id = v.get("id").and_then(Value::as_str).unwrap_or("");
            if id.is_empty() {
                return None;
            }
            let res = crate::official_cc::finalize_official_cc_telemetry(&self.deps, id).await;
            Some(obj(&res))
        })
    }
}

/// The dataplane batch's extra ops.
pub struct HostDataplaneOps {
    pub deps: Arc<ExecDeps>,
    pub kernel_sync: Option<KernelSyncFn>,
}

impl vm2_kernelops::dataplane::DataplaneOps for HostDataplaneOps {
    fn project_crag_license<'a>(&'a self, desired: &'a Value) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let Ok(Some(code)) = self.deps.license.read_universal_code() else {
                return Ok(());
            };
            if node_id(desired).is_some() {
                return Err("remote_grant_unwired".into());
            }
            self.deps
                .license
                .project_local_grant(desired, &code)
                .map(|_| ())
                .map_err(|e| e.code)
        })
    }
    fn initialize_seed<'a>(
        &'a self,
        desired: &'a Value,
        routing: &'a Value,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            self.deps
                .initialize_seed(desired, Some(routing.clone()), None)
                .await
                .map_err(|e| e.code_or("kernel_seed_failed"))
        })
    }
    fn license_ok(&self, desired: &Value, routing: &Value) -> bool {
        let dp =
            vm2_slot::engine::resolve_kernel_dataplane(&from_serde(desired), &from_serde(routing))
                .unwrap_or("");
        self.deps.license.check_license(desired, dp, true).get("ok") == Some(&Value::Bool(true))
    }
    fn kernel_sync<'a>(&'a self, ids: &'a [String], routing: &'a Value) -> BoxFut<'a, Value> {
        Box::pin(async move {
            match &self.kernel_sync {
                Some(f) => f(ids.to_vec(), routing.clone()).await,
                None => unported("kernel_sync"),
            }
        })
    }
}

/// The composite [`KernelExecution`].
pub struct HostKernelExecution {
    pub deps: Arc<ExecDeps>,
    pub fleet: Arc<HostFleetOps>,
    pub dataplane: Arc<HostDataplaneOps>,
}

impl KernelExecution for HostKernelExecution {
    fn install_ops(&self, bind: bool) -> Arc<dyn InstallOps> {
        Arc::new(HostInstallOps {
            deps: self.deps.clone(),
            bind,
        })
    }
    fn switch_runtime(&self) -> Arc<dyn KernelSwitchRuntime> {
        Arc::new(HostSwitchRuntime {
            deps: self.deps.clone(),
        })
    }
    fn fleet(&self) -> Arc<dyn vm2_slot::fleet::FleetOps> {
        self.fleet.clone()
    }
    fn official_cc(&self) -> Arc<dyn vm2_slot::official_cc::OfficialCcExec> {
        Arc::new(HostOfficialCc {
            deps: self.deps.clone(),
        })
    }
    fn dataplane_ops(&self) -> Arc<dyn vm2_kernelops::dataplane::DataplaneOps> {
        self.dataplane.clone()
    }
    fn licenses(&self, vm: &Value) -> (Value, Value) {
        let (a, _, _) = self.deps.license.get_crag_license(vm, false, true);
        let (b, _, _) = self.deps.license.get_crag_license(vm, false, false);
        (a.0, b.0)
    }
    fn wrap_repair_keep<'a>(
        &'a self,
        vm: &'a Value,
    ) -> BoxFut<'a, Result<(Value, Value), (Value, Value)>> {
        Box::pin(async move {
            let (u, g) = self.deps.owner_of(vm);
            let dp = self.deps.dataplane_of(vm);
            let wrap = self
                .deps
                .layout(vm, if dp.is_empty() { "wrap" } else { &dp }, u, g);
            if wrap.get("ok") != Some(&Value::Bool(true)) {
                return Err((
                    wrap.get("code").cloned().unwrap_or(Value::Null),
                    wrap.get("error").cloned().unwrap_or(Value::Null),
                ));
            }
            if let Err(e) = self.deps.kernel_ctx_write(vm) {
                return Err((json!("kernel_config_failed"), json!(e)));
            }
            let kernel = self.deps.kernel.restart(vm, 30_000, true).await;
            Ok((wrap, kernel))
        })
    }
    fn refresh_cluster_slot<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Value> {
        // `refreshClusterSlotPayloads(projectRoot, [vm], { routing })` → its item
        // (`refreshNodeSlotPayload`: a running slot under the CRAG runtime admission).
        Box::pin(async move {
            let id = vm.get("id").cloned().unwrap_or(Value::Null);
            let Some(node) = self.deps.seed_hosts.node.get() else {
                return json!({ "id": id, "ok": false, "code": "node_not_ready", "error": "cluster node runtime is not attached" });
            };
            if node_id(vm).is_none() {
                return json!({ "id": id, "ok": false, "code": "not_cluster_slot", "error": "不是集群槽" });
            }
            let rec = obj(vm);
            let running = vm.get("status").and_then(Value::as_str) == Some("running");
            match (&self.deps.subscription, running) {
                (Some(s), true) => {
                    let run = async { node.refresh_payload(&rec, true).await };
                    let mut out = s.with_runtime_admission(vm, false, false, || run).await;
                    // `{ id, node_id, ...result }`.
                    if let Some(o) = out.as_object_mut() {
                        o.entry("id").or_insert(id.clone());
                        o.entry("node_id").or_insert(json!(node_id(vm)));
                    }
                    out
                }
                _ => node.refresh_payload(&rec, true).await,
            }
        })
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::stop_host_pid_file;
    use crate::official_cc::build_official_cc_resident_argv;
    use serde_json::{Value, json};
    use std::io::Read as _;
    use std::os::unix::process::ExitStatusExt as _;
    use std::process::{Child, Command, Stdio};

    /// A process blocked on stdin that carries `args` on its command line. Returns once it has
    /// printed, so `/proc` already describes the new program.
    fn process(args: &[String]) -> Child {
        let mut child = Command::new("sh")
            .args(["-c", "echo; read line", "kin-gateway"])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = [0];
        child
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut ready)
            .unwrap();
        child
    }

    #[test]
    fn stale_pid_file_only_stops_the_slot_own_helper() {
        let dir = std::env::temp_dir().join(format!("kin-pidfile-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("official-cc-resident.pid");
        let env = vm2_slot::env::SlotEnv::default();
        let launch = |vm: &Value| build_official_cc_resident_argv(&dir, vm, &env);
        let terminated = |args: &[String], vm: &Value| {
            let mut child = process(args);
            std::fs::write(&file, child.id().to_string()).unwrap();
            stop_host_pid_file(&file, vm);
            assert!(!file.exists());
            // Ours is SIGKILL; a TERM from the call above comes first and is what gets reported.
            child.kill().unwrap();
            child.wait().unwrap().signal() == Some(libc::SIGTERM)
        };

        let one = json!({ "id": "vm-1" });
        let ten = json!({ "id": "vm-10" });
        assert!(!terminated(&["unrelated".to_owned()], &one));
        // Names the container without being the helper: the `docker exec` the helper runs.
        assert!(!terminated(&launch(&one)[1..], &one));
        assert!(!terminated(&launch(&ten), &one));
        assert!(!terminated(&launch(&one), &ten));
        for vm in [
            one,
            ten,
            json!({ "id": "vm-1", "runtime": { "type": "kvm" } }),
            json!({ "id": "vm-1", "runtime": { "container": "custom-slot" } }),
        ] {
            assert!(terminated(&launch(&vm), &vm), "{vm}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod leftover_tests {
    use super::*;

    // Slot containers drop every capability: in-container root can neither read the CLI
    // user's `environ` nor signal it, so the cleanup has to run as that user.
    #[test]
    fn docker_slot_cleanup_runs_as_the_cli_user() {
        let env = vm2_slot::env::SlotEnv::default();
        let spec = official_cc_leftover_spec(&json!({ "id": "vm-07" }), &env);
        assert_eq!(spec.user, "10007:987");
    }

    #[test]
    fn kvm_slot_cleanup_stays_guest_root() {
        let env = vm2_slot::env::SlotEnv::default();
        let vm = json!({ "id": "vm-07", "runtime": { "type": "kvm" } });
        let spec = official_cc_leftover_spec(&vm, &env);
        assert!(
            spec.cmd.windows(2).any(|w| w == ["-u", "0"]),
            "{:?}",
            spec.cmd
        );
    }
}
