use crate::cp_wire::gemini::GeminiPlane;
use crate::cp_wire::host::HostPlane;
use crate::cp_wire::inference::KernelSlots;
use crate::cp_wire::monitors::Monitors;
use crate::cp_wire::slots::{
    FlusherLifecycleStore, HostEgress, KernelWatchView, SlotPlane, TrackerSink,
};
use crate::cp_wire::telemetry::{LiveSources, build_pool_health};
use crate::cp_wire::usage::Usage;
use gateway_store::GatewayStore;
use gateway_upstream::pricing::PriceCatalog;
use scheduler_core::SchedulerEngine;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use vm2_core::role::RoleCell;
use vm2_jobs::{JobOutcome, JobRunner, JobSpec, job};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::lifecycle::{BoxFut, SlotCmd, StartBy, StepError};
use vm2_slotjobs::world::{
    BootPort, ContainerPort, ContainerState, EnsureOpts, Ensured, HealthError, Inspected,
    KernelPort, NodeHooks, PatchFn, SchedulerHooks, SlotRecords,
};

pub struct EngineSchedulerHooks(pub Arc<SchedulerEngine>);

pub const DRAIN_POLL_MS: u64 = 250;

impl SchedulerHooks for EngineSchedulerHooks {
    fn inflight(&self, vm_id: &str) -> u32 {
        self.0.node_inflight(&format!("claude_vm:{vm_id}"))
    }

    fn wait_drained<'a>(&'a self, vm_id: &'a str, timeout_ms: u64) -> BoxFut<'a, bool> {
        Box::pin(async move {
            let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
            loop {
                if self.inflight(vm_id) == 0 {
                    return true;
                }
                if tokio::time::Instant::now() >= deadline {
                    return false;
                }
                tokio::time::sleep(Duration::from_millis(DRAIN_POLL_MS)).await;
            }
        })
    }

    fn push_unschedulable(&self, node_key: &str, reason: &str) {
        let update =
            serde_json::from_value::<scheduler_proto::NodeTelemetryUpdate>(serde_json::json!({
                "node_key": node_key,
                "schedulable": false,
                "unschedulable_reason": reason,
            }));
        if let Ok(u) = update {
            let source = scheduler_proto::TelemetrySource::ControlPlane;
            let _ = self.0.update_telemetry_from(
                source,
                scheduler_proto::TelemetryBatchRequest {
                    source,
                    nodes: vec![u],
                },
            );
        }
    }
}

fn process_arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        _ => "x64",
    }
}

pub fn parse_delay(raw: Option<&str>) -> Option<Duration> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    let (num, mult) = if let Some(n) = s.strip_suffix("ms") {
        (n, 0.001)
    } else if let Some(n) = s.strip_suffix('s') {
        (n, 1.0)
    } else if let Some(n) = s.strip_suffix('m') {
        (n, 60.0)
    } else if let Some(n) = s.strip_suffix('h') {
        (n, 3600.0)
    } else {
        (s, 1.0)
    };
    let v: f64 = num.trim().parse().ok()?;
    (v.is_finite() && v >= 0.0).then(|| Duration::from_secs_f64(v * mult))
}

pub struct FileRecords {
    pub plane: Arc<SlotPlane>,
    pub routing: Arc<dyn Fn() -> Arc<JsValue> + Send + Sync>,
}

impl SlotRecords for FileRecords {
    fn list(&self) -> Arc<Vec<Arc<JsObject>>> {
        Arc::new(self.plane.records().into_iter().map(Arc::new).collect())
    }

    fn get(&self, id: &str) -> Option<JsObject> {
        self.plane.vm_store.read(id).ok().flatten()
    }

    fn patch<'a>(&'a self, id: &'a str, f: PatchFn) -> BoxFut<'a, Option<JsObject>> {
        Box::pin(async move {
            let out = self.plane.vm_store.patch(id, f).ok().flatten();
            if let Some(vm) = &out {
                let _ =
                    vm2_slot::lifecycle::VmPgMirror::upsert(self.plane.mirror.as_ref(), vm).await;
            }
            out
        })
    }

    fn run_serial<'a>(&'a self, id: &'a str, job: BoxFut<'static, ()>) -> BoxFut<'a, bool> {
        Box::pin(async move { self.plane.lifecycle.exec.run(id, || job).await.is_ok() })
    }

    fn pending_deletes(&self) -> Vec<String> {
        self.plane.mirror.pending_deletes()
    }

    fn routing(&self) -> Arc<JsValue> {
        (self.routing)()
    }
}

pub struct UdsKernel {
    pub plane: Arc<SlotPlane>,
    pub client: vm2_sched_helpers::dataplane::uds::KernelClient,
    pub env: vm2_slot::env::SlotEnv,
    pub host: Arc<HostPlane>,
}

impl UdsKernel {
    fn socket(&self, vm: &JsObject) -> (std::path::PathBuf, Option<String>) {
        let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
        let p = vm2_slot::naming::slot_paths(
            &self.plane.project_root.to_string_lossy(),
            &id,
            &JsValue::Object(vm.clone()),
            &self.env,
        );
        let token = std::fs::read_to_string(&p.token)
            .ok()
            .map(|t| t.trim().to_owned());
        (
            std::path::PathBuf::from(vm2_slot::naming::slot_kernel_socket(
                &JsValue::Object(vm.clone()),
                &p,
            )),
            token,
        )
    }

    fn slots(&self, vm: &Value, routing: &JsValue, health: &Value) -> Option<KernelSlots> {
        let root = &self.plane.project_root;
        KernelSlots::of(root, &self.env, process_arch(), vm, routing, health)
    }

    async fn relaunch(&self, vm: &Value, timeout_ms: u64) -> Value {
        let routing = vm2_slot::json_bridge::from_serde(&(self.host.routing)());
        if let Some(slots) = self.slots(vm, &routing, &Value::Null) {
            slots.write();
        }
        self.host.supervisor.restart(vm, timeout_ms, false).await
    }
}

impl KernelPort for UdsKernel {
    fn probe<'a>(
        &'a self,
        vm: &'a JsObject,
        timeout_ms: u64,
    ) -> BoxFut<'a, Result<Value, HealthError>> {
        use vm2_sched_helpers::dataplane::uds::TransportKind;

        Box::pin(async move {
            let (sock, token) = self.socket(vm);
            self.client
                .health(&sock, token.as_deref(), Duration::from_millis(timeout_ms))
                .await
                .map_err(|e| match e.kind {
                    TransportKind::FirstByteTimeout | TransportKind::IdleTimeout => {
                        HealthError::Timeout
                    }
                    TransportKind::Connect => HealthError::Connect,
                    TransportKind::Reset => HealthError::Reset,
                    TransportKind::TooLarge => HealthError::TooLarge,
                })
        })
    }

    fn ensure<'a>(
        &'a self,
        vm: &'a JsObject,
        opts: EnsureOpts,
    ) -> BoxFut<'a, Result<Ensured, String>> {
        Box::pin(async move {
            let v = vm2_slot::json_bridge::to_serde(&JsValue::Object(vm.clone()));
            if !opts.force {
                let t = opts.health_timeout_ms.unwrap_or(800);
                let h = self.host.supervisor.health(&v, t).await;
                if vm2_hostports::kernel::runtime_ready(&h, false) {
                    return Ok(Ensured {
                        ok: true,
                        reason: Some("already_up".into()),
                        ..Ensured::default()
                    });
                }
            }
            let timeout = if opts.timeout_ms > 0 {
                opts.timeout_ms
            } else {
                30_000
            };
            let r = self.relaunch(&v, timeout).await;
            let s = |k: &str| r.get(k).and_then(Value::as_str).map(str::to_owned);
            Ok(Ensured {
                ok: r.get("ok") == Some(&Value::Bool(true)),
                reason: s("reason").or_else(|| Some("restarted".into())),
                code: s("code"),
                error: s("error"),
            })
        })
    }

    fn restart<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Value> {
        Box::pin(async move {
            let v = vm2_slot::json_bridge::to_serde(&JsValue::Object(vm.clone()));
            self.relaunch(&v, 30_000).await
        })
    }

    fn slot_mismatch(&self, vm: &JsObject, health: &Value, routing: &JsValue) -> Option<f64> {
        let v = vm2_slot::json_bridge::to_serde(&JsValue::Object(vm.clone()));
        let slots = self.slots(&v, routing, health)?;
        let queued = (self.plane.runtime.idle_reload.get())
            .is_some_and(|idle| idle.is_pending(v["id"].as_str().unwrap_or_default()));
        if queued || slots.uses_cc_node() {
            return None;
        }
        slots.mismatch(health)
    }

    fn configured_slots(&self, vm: &JsObject) -> Option<f64> {
        let v = vm2_slot::json_bridge::to_serde(&JsValue::Object(vm.clone()));
        self.slots(&v, &JsValue::object(), &Value::Null)?
            .configured()
    }

    fn hop_inflight(&self, vm_id: &str) -> u32 {
        let sched = &self.plane.runtime.sched;
        sched.node_inflight(&format!("claude_vm:{vm_id}"))
    }

    fn starting(&self, vm_id: &str) -> bool {
        self.host.supervisor.starting(vm_id)
    }
}

pub struct WatchdogCragGate {
    pub host: Arc<HostPlane>,
}

impl WatchdogCragGate {
    fn crag(&self, vm: &JsObject, routing: &JsValue) -> bool {
        vm2_slot::engine::resolve_kernel_dataplane(&JsValue::Object(vm.clone()), routing)
            == Some("crag")
    }
}

impl vm2_slotjobs::world::CragGate for WatchdogCragGate {
    fn license_ok(&self, vm: &JsObject, routing: &JsValue) -> bool {
        if !self.crag(vm, routing) {
            return true;
        }
        let v = vm2_slot::json_bridge::to_serde(&JsValue::Object(vm.clone()));
        self.host.license.check_license(&v, "crag", true).get("ok") == Some(&Value::Bool(true))
    }

    fn admitted<'a>(
        &'a self,
        vm: &'a JsObject,
        run: BoxFut<'a, ()>,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let routing = vm2_slot::json_bridge::from_serde(&(self.host.routing)());
            let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
            if id.is_empty() || !self.crag(vm, &routing) {
                run.await;
                return Ok(());
            }
            let v = vm2_slot::json_bridge::to_serde(&JsValue::Object(vm.clone()));
            let ran = std::sync::atomic::AtomicBool::new(false);
            let flag = &ran;
            let out = self
                .host
                .subscription
                .with_runtime_admission(&v, false, false, move || async move {
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    run.await;
                    serde_json::json!({ "ok": true })
                })
                .await;
            if ran.load(std::sync::atomic::Ordering::SeqCst) {
                Ok(())
            } else {
                Err(out
                    .get("code")
                    .and_then(Value::as_str)
                    .unwrap_or("crag_runtime_refused")
                    .to_owned())
            }
        })
    }
}

pub struct EngineContainers {
    pub engine: Arc<vm2_slot::docker_engine::Engine<vm2_slot::docker_engine::UnixConnector>>,
    pub cluster: Option<Arc<vm2_cluster::manager::ClusterManager>>,
}

fn slot_container(vm: &JsObject) -> String {
    let configured = vm
        .get("runtime")
        .and_then(|r| r.get("container"))
        .map(JsValue::to_js_string)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    if let Some(c) = configured {
        return c;
    }
    let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
    let id = id.trim();
    if id.is_empty() {
        String::new()
    } else {
        vm2_slot::naming::container_name(id)
    }
}

fn slot_node(vm: &JsObject) -> Option<String> {
    vm.get("node_id")
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

impl EngineContainers {
    async fn inspect_doc(&self, vm: &JsObject) -> Result<Option<JsValue>, String> {
        let name = slot_container(vm);
        if name.is_empty() {
            return Err("slot_container_unknown".into());
        }
        match slot_node(vm) {
            None => self
                .engine
                .inspect_container(&name)
                .await
                .map_err(|e| e.message),
            Some(node) => {
                let Some(cluster) = &self.cluster else {
                    return Err("cluster_unavailable".into());
                };
                let engine = cluster.docker(&node).await.map_err(|e| e.to_string())?;
                engine.inspect_container(&name).await.map_err(|e| e.message)
            }
        }
    }
}

impl ContainerPort for EngineContainers {
    fn observe<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, ContainerState> {
        Box::pin(async move {
            let doc = match tokio::time::timeout(Duration::from_millis(1500), self.inspect_doc(vm))
                .await
            {
                Ok(Ok(d)) => d,
                _ => return ContainerState::Unknown,
            };
            let p = vm2_panel::p8::wiring::observe_state(doc.as_ref());
            match p.state.as_str() {
                "running" => ContainerState::Running,
                "missing" => ContainerState::Missing,
                "stopped" => ContainerState::Stopped {
                    restart_disabled: p.restart_disabled,
                },
                "restarting" => ContainerState::Restarting,
                "paused" => ContainerState::Paused,
                _ => ContainerState::Unknown,
            }
        })
    }

    fn inspect<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Result<Inspected, String>> {
        Box::pin(async move {
            match self.inspect_doc(vm).await {
                Ok(None) => Ok(Inspected {
                    exists: false,
                    running: false,
                    status: None,
                }),
                Ok(Some(v)) => {
                    let st = v.get("State");
                    let running = st
                        .and_then(|s| s.get("Running"))
                        .is_some_and(|r| r.truthy());
                    let status = st.and_then(|s| s.get("Status")).map(JsValue::to_js_string);
                    Ok(Inspected {
                        exists: true,
                        running,
                        status,
                    })
                }
                Err(e) => Err(e),
            }
        })
    }
}

pub struct ExecEgressPort(pub Arc<HostEgress>);

impl ExecEgressPort {
    fn pool_config(&self) -> Option<JsObject> {
        let svc = self.0.proxies.get()?.upgrade()?;
        if let Ok(ctl) = svc.ctl.try_lock() {
            return Some(ctl.pool.config.clone());
        }
        match tokio::runtime::Handle::try_current() {
            Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| {
                    h.block_on(async { Some(svc.ctl.lock().await.pool.config.clone()) })
                })
            }
            _ => None,
        }
    }
}

impl vm2_slotjobs::world::EgressPort for ExecEgressPort {
    fn alive<'a>(&'a self, proxy_id: &'a str) -> BoxFut<'a, bool> {
        Box::pin(async move {
            match self.0.exec.get() {
                Some(exec) => exec.helper_alive(proxy_id).await,
                None => true,
            }
        })
    }

    fn ensure<'a>(&'a self, proxy: &'a JsValue) -> BoxFut<'a, bool> {
        Box::pin(async move {
            let Some(exec) = self.0.exec.get() else {
                return false;
            };
            let svc = self.0.proxies.get().and_then(std::sync::Weak::upgrade);
            let cfg = match svc {
                Some(svc) => Some(svc.ctl.lock().await.pool.config.clone()),
                None => None,
            };
            match exec.ensure_proxy(proxy, cfg.as_ref()).await {
                Ok(v) => v.get("ok") == Some(&Value::Bool(true)),
                Err(e) => {
                    tracing::warn!("[bridge-heal] ensureProxyEgress: {e}");
                    false
                }
            }
        })
    }

    fn reload_shared<'a>(&'a self) -> BoxFut<'a, bool> {
        Box::pin(async move {
            match self.0.exec.get() {
                Some(exec) => exec.shared_routes("") == 0,
                None => false,
            }
        })
    }

    fn ipv6_enabled(&self) -> bool {
        self.pool_config()
            .is_some_and(|c| c.get("ipv6_enabled") == Some(&JsValue::Bool(true)))
    }
}

pub struct LifecycleBoot(pub Arc<vm2_slot::lifecycle::SlotLifecycle>);

impl BootPort for LifecycleBoot {
    fn boot<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, Result<(), StepError>> {
        Box::pin(async move {
            self.0
                .execute(
                    vm_id,
                    SlotCmd::Start {
                        by: StartBy::Auto,
                        bind_subscription: false,
                        actor: "system".into(),
                    },
                )
                .await
                .map(|_| ())
        })
    }

    fn reboot<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, Result<(), StepError>> {
        Box::pin(async move { self.0.execute(vm_id, SlotCmd::Reboot).await.map(|_| ()) })
    }
}

pub struct RefreshHost {
    pub plane: Arc<SlotPlane>,
    pub routing: Arc<dyn Fn() -> Arc<JsValue> + Send + Sync>,
}

#[async_trait::async_trait]
impl vm2_oauth::monitor::MonitorHost for RefreshHost {
    fn list_targets(&self) -> Vec<Value> {
        self.plane
            .records()
            .into_iter()
            .map(|o| vm2_slot::json_bridge::to_serde(&JsValue::Object(o)))
            .collect()
    }

    fn slot_ref(&self, vm: &Value) -> Option<vm2_oauth::refresh::SlotRef> {
        let id = vm.get("id")?.as_str()?;
        Some(crate::cp_wire::refresh_record::refresh_slot_ref(
            &self.plane.project_root,
            id,
            vm,
            || self.ipv6_enabled(),
        ))
    }

    fn ipv6_enabled(&self) -> bool {
        crate::cp_wire::refresh_record::pool_ipv6_enabled(Some(&self.plane.proxies))
    }

    fn dead_slot_reap(&self) -> vm2_oauth::revocation::DeadSlotReapConfig {
        let routing = vm2_slot::json_bridge::to_serde(&(self.routing)());
        crate::cp_wire::refresh_record::dead_slot_reap(&routing)
    }
}

pub struct QueueRecordWriter(pub Arc<SlotPlane>);

#[async_trait::async_trait]
impl vm2_oauth::refresh::SlotRecordWriter for QueueRecordWriter {
    async fn update_vm(&self, vm_id: &str, f: vm2_oauth::refresh::VmUpdate) -> Result<(), String> {
        let plane = self.0.clone();
        let id = vm_id.to_owned();
        self.0
            .lifecycle
            .exec
            .run(vm_id, move || async move {
                let out = plane.vm_store.patch(&id, |vm| {
                    crate::cp_wire::refresh_record::write_whole_record(vm, f)
                });
                if let Ok(Some(vm)) = &out {
                    let _ =
                        vm2_slot::lifecycle::VmPgMirror::upsert(plane.mirror.as_ref(), vm).await;
                }
            })
            .await
            .map_err(|e| e.to_string())
    }
}

pub struct RoleLeadership(pub tokio::sync::watch::Receiver<vm2_core::RoleState>);

impl vm2_oauth::leader::Leadership for RoleLeadership {
    fn is_leader(&self) -> bool {
        let st = *self.0.borrow();
        st.role == vm2_core::Role::Leader && st.leader_jobs
    }
}

pub const ZOMBIE_POST_SCAN_RETRY_MS: u64 = 1500;

pub const BACKUP_CHECK_INTERVAL: Duration = Duration::from_secs(600);
pub const BACKUP_BOOT_DELAY: Duration = Duration::from_secs(5);

pub struct S9bInputs<'a> {
    pub env: &'a vm2_core::EnvMap,
    pub slots: &'a Arc<SlotPlane>,
    pub host: &'a Arc<HostPlane>,
    pub store: vm2_store::Store,
    pub gateway_store: Arc<GatewayStore>,
    pub price_catalog: Arc<PriceCatalog>,
    pub panel_state: &'a vm2_panel::PanelState,
    pub records: Arc<dyn SlotRecords>,
    pub routing: Arc<dyn Fn() -> Arc<JsValue> + Send + Sync>,
    pub kernel: Arc<dyn KernelPort>,
    pub nodes: Arc<dyn NodeHooks>,
    pub sched: Arc<dyn SchedulerHooks>,
    pub faults: Arc<vm2_slotjobs::common::KernelFaults>,
    pub watchdog: std::sync::Weak<vm2_slotjobs::watchdog::KernelWatchdog>,
    pub host_memory: Arc<vm2_slotjobs::host_memory::HostMemoryPressure>,
    pub log: Arc<dyn vm2_slotjobs::common::ActionLog>,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
}

pub struct S9bLoops {
    pub capacity: Arc<vm2_slotjobs::capacity::CapacityReconciler>,
    pub cli_guard: Arc<vm2_slotjobs::guards::CliNodeGuard>,
    pub zombie: Arc<vm2_slotjobs::guards::ZombieGuard>,
    pub reaper: Arc<vm2_slotjobs::reaper::DeadSlotReaper>,
    pub host_memory: Arc<vm2_slotjobs::host_memory::HostMemoryPressure>,
    pub catalog: Arc<dyn vm2_slotjobs::misc::CatalogPort>,
    pub restart_policy: Arc<dyn vm2_slotjobs::misc::RestartPolicyPort>,
    pub kernel_install: Arc<dyn vm2_slotjobs::misc::KernelInstallResumePort>,
}

pub fn s9b_loops(i: S9bInputs<'_>) -> S9bLoops {
    use vm2_jobports::cgroup::{CgroupPortImpl, CragCapabilities, DockerCgroups};
    let slots = i.slots;
    let senv = crate::cp_wire::slots::slot_env(i.env);
    let hosts = i.host.docker.clone();

    let root = slots.project_root.to_string_lossy().into_owned();
    let cenv = senv.clone();
    let caps: CragCapabilities = Arc::new(move |vm: &JsObject| {
        let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
        let home = format!("{root}/vms/{id}/cli-home");
        vm2_slot::kernel_config::active_crag_manifest_for_slot(
            &root,
            &JsValue::Object(vm.clone()),
            &home,
            &cenv,
            process_arch(),
        )
        .and_then(|m| m.get("capabilities").filter(|c| c.truthy()).cloned())
    });
    let cgroups = Arc::new(DockerCgroups {
        hosts: hosts.clone(),
        records: i.records.clone(),
        writer: slots.lifecycle.clone(),
        crag_capabilities: Some(caps),
        local_memory: Arc::new(vm2_jobports::cgroup::read_local_host_memory),
    });
    let capacity =
        vm2_slotjobs::capacity::CapacityReconciler::new(vm2_slotjobs::capacity::CapacityDeps {
            records: i.records.clone(),
            holds: slots.holds.clone(),
            cgroups: Arc::new(CgroupPortImpl(cgroups)),
            nodes: i.nodes.clone(),
            log: i.log.clone(),
            now: i.now.clone(),
            env: senv.clone(),
        });

    let shell_state = i.panel_state.shell.clone();
    let shell = Arc::new(vm2_jobports::shell::HostSlotShell {
        hosts,
        node_platform: vm2_jobports::shell::HostSlotShell::cluster_platform(slots.cluster.clone()),
        env: senv,
        live_tokens: Arc::new(move || shell_state.live_tokens()),
    });
    let cli_guard = vm2_slotjobs::guards::CliNodeGuard::new(
        i.records.clone(),
        shell.clone(),
        i.log.clone(),
        i.now.clone(),
    );
    let notify = i
        .panel_state
        .p5
        .as_ref()
        .and_then(|p| p.notify.clone())
        .map(|svc| -> vm2_jobports::recover::Notify {
            Arc::new(move |title: String, text: String| {
                let svc = svc.clone();
                tokio::spawn(async move {
                    let cfg = svc.config();
                    let msg = vm2_panel::notify::NotifyMessage {
                        kind: "vm_down".into(),
                        title,
                        text,
                    };
                    let r = svc.dispatch(&cfg, &msg).await;
                    if r.get("ok") != Some(&Value::Bool(true)) {
                        tracing::warn!(result = %r, "[crag-zombie-guard] notify not delivered");
                    }
                });
            })
        });
    let mirror = slots.mirror.clone();
    let recover = Arc::new(vm2_jobports::recover::LifecycleGuardRecover {
        lifecycle: slots.lifecycle.clone(),
        routing: i.routing,
        kernel: i.kernel,
        pending_deletes: Arc::new(move || mirror.pending_deletes()),
        notify,
    });
    let zombie = vm2_slotjobs::guards::ZombieGuard::new(
        i.records.clone(),
        shell,
        recover,
        i.sched.clone(),
        i.faults,
        i.log.clone(),
        i.now.clone(),
        ZOMBIE_POST_SCAN_RETRY_MS,
    );

    let reaper = vm2_slotjobs::reaper::DeadSlotReaper::new(vm2_slotjobs::reaper::ReaperDeps {
        records: i.records,
        stop: Arc::new(vm2_jobports::reaper::RuntimeStop(
            slots.lifecycle.deps.runtime.clone(),
        )),
        scheduler: i.sched,
        events: Arc::new(TrackerSink(slots.tracker.clone())),
        watchdog: Arc::new(vm2_jobports::reaper::WatchdogResetPort(i.watchdog)),
        holds: slots.holds.clone(),
        log: i.log,
        now: i.now,
        concurrency: vm2_slotjobs::reaper::CONCURRENCY,
    });

    let apply =
        crate::cp_wire::panelwb::models_dev_apply(i.price_catalog, i.store, i.gateway_store);
    let mut catalog = vm2_jobports::catalog::CatalogSync::new(apply);
    catalog.url = crate::cp_wire::panelwb::models_dev_url(i.env);

    S9bLoops {
        capacity,
        cli_guard,
        zombie,
        reaper,
        host_memory: i.host_memory,
        catalog: Arc::new(catalog),
        restart_policy: Arc::new(vm2_jobports::restart_policy::EngineRestartPolicy {
            docker: slots.engine.clone(),
        }),
        kernel_install: {
            let cluster = slots.cluster.clone();
            Arc::new(vm2_jobports::install::InstallResume {
                lifecycle: slots.lifecycle.clone(),
                install: Arc::new(vm2_jobports::install::KernelopsInstall {
                    installer: i.host.installer.installer.clone(),
                    ops: i.host.installer.exec.install_ops(false),
                }),
                node_ready: Arc::new(move |n: &str| cluster.link_ready(n)),
            })
        },
    }
}

pub fn register_backup_scheduler(
    runner: &Arc<JobRunner>,
    backup: Arc<vm2_panel::backup::BackupService>,
    is_overlap: Arc<dyn Fn() -> bool + Send + Sync>,
) {
    let staged = Arc::new(std::sync::atomic::AtomicBool::new(false));
    runner.register(
        JobSpec::leader("backup-scheduler", BACKUP_CHECK_INTERVAL).initial_delay(BACKUP_BOOT_DELAY),
        job(move |_ctx| {
            let (backup, is_overlap, staged) = (backup.clone(), is_overlap.clone(), staged.clone());
            async move {
                if is_overlap() {
                    return Ok(JobOutcome::Skipped("peer_draining".into()));
                }
                if !staged.swap(true, std::sync::atomic::Ordering::AcqRel) {
                    let _ = backup.clean_staging().await;
                }
                match backup.should_run_scheduled().await {
                    Ok(true) => {}
                    Ok(false) => return Ok(JobOutcome::Skipped("not_due".into())),
                    Err(e) => {
                        tracing::warn!("[backup] scheduled backup failed: {e}");
                        return Ok(JobOutcome::Done);
                    }
                }
                match backup.create_backup("scheduled", None).await {
                    Ok(rec) => {
                        let bytes = rec.get("size_bytes").and_then(Value::as_f64).unwrap_or(0.0);
                        tracing::info!(
                            "[backup] scheduled backup completed ({} MiB)",
                            (bytes / 1_048_576.0).round()
                        );
                    }
                    Err(e) => tracing::warn!("[backup] scheduled backup failed: {e}"),
                }
                Ok(JobOutcome::Done)
            }
        }),
    );
}

pub fn register_usage_probe(
    runner: &Arc<JobRunner>,
    usage: Arc<Usage>,
    live_routing: Arc<dyn Fn() -> Value + Send + Sync>,
) {
    let last = Arc::new(parking_lot::Mutex::new(None::<std::time::Instant>));
    runner.register(
        JobSpec::leader("usage-probe-monitor", Duration::from_secs(5))
            .initial_delay(Duration::from_secs(5)),
        job(move |_ctx| {
            let usage = usage.clone();
            let live_routing = live_routing.clone();
            let last = last.clone();
            async move {
                let routing = (live_routing)();
                let monitor = usage.monitor();
                let cfg = monitor.set_config(routing.get("usage_probe"), false);
                if !cfg.enabled {
                    return Ok(JobOutcome::Done);
                }
                let due = {
                    let mut l = last.lock();
                    let ok = l.is_none_or(|t| {
                        t.elapsed() >= Duration::from_secs(cfg.interval_sec.max(1) as u64)
                    });
                    if ok {
                        *l = Some(std::time::Instant::now());
                    }
                    ok
                };
                if due {
                    let _ = monitor.run_once().await;
                }
                Ok(JobOutcome::Done)
            }
        }),
    );
}

pub fn register_codex_credential_keepalive(
    runner: &Arc<JobRunner>,
    codex_cred: Arc<crate::cp_routes::codex_cred_runtime::GatewaySlotCredRuntime>,
    live_routing: Arc<dyn Fn() -> Value + Send + Sync>,
    role: Arc<RoleCell>,
) {
    let last = Arc::new(parking_lot::Mutex::new(None::<std::time::Instant>));
    runner.register(
        JobSpec::leader("codex-credential-keepalive", Duration::from_secs(5))
            .initial_delay(Duration::from_secs(5))
            .must_finish(),
        job(move |ctx| {
            let codex_cred = Arc::clone(&codex_cred);
            let live_routing = Arc::clone(&live_routing);
            let last = Arc::clone(&last);
            let role = Arc::clone(&role);
            async move {
                // must_finish protects the current exchange; role closure still stops new slots.
                let should_stop = || ctx.should_stop() || !role.state().leader_jobs;
                let cfg = vm2_oauth::monitor::normalize_credential_refresh_config(
                    (live_routing)().get("credential_refresh"),
                );
                if !cfg.enabled || should_stop() {
                    return Ok(JobOutcome::Skipped("disabled_or_stopped".into()));
                }
                let due = {
                    let mut last = last.lock();
                    let due = match *last {
                        Some(at) => at.elapsed() >= Duration::from_secs(cfg.interval_sec),
                        None => cfg.run_on_start,
                    };
                    if last.is_none() || due {
                        *last = Some(std::time::Instant::now());
                    }
                    due
                };
                if !due {
                    return Ok(JobOutcome::Skipped("not_due".into()));
                }
                let (refreshed, failed) = codex_cred
                    .codex_credential_keepalive(
                        vm2_jscompat::time::now_millis() as i64,
                        should_stop,
                    )
                    .await;
                tracing::info!(
                    refreshed,
                    failed,
                    "Codex credential keep-alive pass finished"
                );
                Ok(JobOutcome::Done)
            }
        }),
    );
}

pub fn register_siwc_keepalive(
    runner: &Arc<JobRunner>,
    codex_cred: Arc<crate::cp_routes::codex_cred_runtime::GatewaySlotCredRuntime>,
) {
    runner.register(
        JobSpec::leader("siwc-keepalive", Duration::from_secs(24 * 3600))
            .initial_delay(Duration::from_secs(600))
            .must_finish(),
        job(move |ctx| {
            let codex_cred = Arc::clone(&codex_cred);
            async move {
                let now_ms = vm2_jscompat::time::now_millis() as i64;
                let (refreshed, failed) = codex_cred
                    .siwc_keepalive(now_ms, || ctx.should_stop())
                    .await;
                if refreshed + failed == 0 {
                    return Ok(JobOutcome::Skipped("not_due".into()));
                }
                tracing::info!(refreshed, failed, "SIWC keep-alive pass finished");
                Ok(JobOutcome::Done)
            }
        }),
    );
}

pub struct JobRegisterInputs<'a> {
    pub env: &'a vm2_core::EnvMap,
    pub role: Arc<RoleCell>,
    pub slots: Arc<SlotPlane>,
    pub host: Arc<HostPlane>,
    pub engine: Arc<SchedulerEngine>,
    pub store: vm2_store::Store,
    pub gateway_store: Arc<GatewayStore>,
    pub price_catalog: Arc<PriceCatalog>,
    pub live_sources: Arc<LiveSources>,
    pub host_memory: Arc<vm2_slotjobs::host_memory::HostMemoryPressure>,
    pub live_routing: Arc<dyn Fn() -> Value + Send + Sync>,
    pub panel_state: &'a vm2_panel::PanelState,
    pub usage_deps: Arc<vm2_panel::usage::UsageDeps>,
    pub usage_plane: Arc<Usage>,
    pub codex_cred: Arc<crate::cp_routes::codex_cred_runtime::GatewaySlotCredRuntime>,
    pub backup: Arc<vm2_panel::backup::BackupService>,
    pub shop: Option<Arc<vm2_crag::shop::ShopService>>,
    pub gemini_plane: &'a GeminiPlane,
    pub monitors: Arc<Monitors>,
    pub lifecycle_flusher: vm2_store::flushers::LifecycleFlusher,
    pub quota_flusher: vm2_store::flushers::QuotaFlusher,
    pub crs_mock: bool,
}

/// Registers control-plane jobs; excludes scheduler drain/topology/lease loops owned by `wiring.rs` and `scheduler_runtime.rs`.
pub fn register(
    runner: &Arc<JobRunner>,
    i: JobRegisterInputs<'_>,
) -> Vec<vm2_slotjobs::register::Registered> {
    let routing_for_js = Arc::clone(&i.live_routing);
    let routing_js: Arc<dyn Fn() -> Arc<JsValue> + Send + Sync> =
        Arc::new(move || Arc::new(vm2_slot::json_bridge::from_serde(&(routing_for_js)())));

    let slots = Arc::clone(&i.slots);
    let records: Arc<dyn SlotRecords> = Arc::new(FileRecords {
        plane: Arc::clone(&slots),
        routing: Arc::clone(&routing_js),
    });
    let kernel: Arc<dyn KernelPort> = Arc::new(UdsKernel {
        plane: Arc::clone(&slots),
        client: vm2_sched_helpers::dataplane::uds::KernelClient::default(),
        env: crate::cp_wire::slots::slot_env(i.env),
        host: Arc::clone(&i.host),
    });
    let containers: Arc<dyn ContainerPort> = Arc::new(EngineContainers {
        engine: Arc::clone(&slots.engine),
        cluster: Some(Arc::clone(&slots.cluster)),
    });
    let boot: Arc<dyn BootPort> = Arc::new(LifecycleBoot(Arc::clone(&slots.lifecycle)));
    let now: Arc<dyn Fn() -> i64 + Send + Sync> =
        Arc::new(|| vm2_jscompat::time::now_millis() as i64);
    let log: Arc<dyn vm2_slotjobs::common::ActionLog> = Arc::new(vm2_slotjobs::common::TraceLog);
    let nodes: Arc<dyn NodeHooks> = Arc::new(vm2_jobports::cluster::ClusterNodeHooks(Arc::clone(
        &slots.cluster,
    )));
    let sched_hooks: Arc<dyn SchedulerHooks> =
        Arc::new(EngineSchedulerHooks(Arc::clone(&i.engine)));
    let faults = Arc::clone(&i.live_sources.faults);

    let watchdog =
        vm2_slotjobs::watchdog::KernelWatchdog::new(vm2_slotjobs::watchdog::WatchdogDeps {
            records: Arc::clone(&records),
            kernel: Arc::clone(&kernel),
            containers: Arc::clone(&containers),
            boot: Arc::clone(&boot),
            crag: Arc::new(WatchdogCragGate {
                host: Arc::clone(&i.host),
            }),
            nodes: Arc::clone(&nodes),
            scheduler: Arc::clone(&sched_hooks),
            holds: Arc::clone(&slots.holds),
            faults: Arc::clone(&faults),
            bridges: Some(vm2_slotjobs::bridge::BridgeHealer::new(
                Arc::clone(&records),
                Arc::new(ExecEgressPort(Arc::clone(&slots.egress_runner))),
                Arc::clone(&nodes),
                Arc::clone(&log),
                Arc::clone(&now),
                vm2_slotjobs::bridge::BRIDGE_HEAL_MIN_MS,
            )),
            log: Arc::clone(&log),
            now: Arc::clone(&now),
        });
    let revive = Arc::new(vm2_slotjobs::revive::ReviveDeps {
        records: Arc::clone(&records),
        containers,
        boot,
        nodes: Arc::clone(&nodes),
        holds: Arc::clone(&slots.holds),
        log: Arc::clone(&log),
        env: i.host.env.clone(),
    });
    let idle = vm2_slotjobs::idle_reload::IdleReload::new(
        Arc::clone(&records),
        Arc::clone(&kernel),
        Arc::clone(&log),
        Arc::clone(&now),
    );
    let _ = slots.runtime.idle_reload.set(Arc::clone(&idle));
    let watch_view = KernelWatchView {
        faults: Arc::clone(&faults),
        watchdog: Arc::downgrade(&watchdog),
    };
    let _ = slots.kernel_watch.set(watch_view.clone());
    let _ = slots.watchdog_port.watch.set(watch_view);

    let s9b = s9b_loops(S9bInputs {
        env: i.env,
        slots: &slots,
        host: &i.host,
        store: i.store.clone(),
        gateway_store: Arc::clone(&i.gateway_store),
        price_catalog: Arc::clone(&i.price_catalog),
        panel_state: i.panel_state,
        records: Arc::clone(&records),
        routing: Arc::clone(&routing_js),
        kernel,
        nodes,
        sched: sched_hooks,
        faults,
        watchdog: Arc::downgrade(&watchdog),
        host_memory: Arc::clone(&i.host_memory),
        log,
        now: Arc::clone(&now),
    });

    let refresh_monitor = Arc::new(vm2_oauth::monitor::RefreshMonitor::new(
        vm2_oauth::monitor::normalize_credential_refresh_config(
            (i.live_routing)().get("credential_refresh"),
        ),
        Arc::clone(&slots.refresh),
        Arc::new(RoleLeadership(i.role.subscribe())),
        Arc::new(RefreshHost {
            plane: Arc::clone(&slots),
            routing: Arc::clone(&routing_js),
        }),
        Arc::new(QueueRecordWriter(Arc::clone(&slots))),
        Arc::clone(&slots.tracker) as Arc<dyn vm2_oauth::lifecycle::LifecycleSink>,
    ));

    let pool_health = build_pool_health(
        slots.project_root.clone(),
        &i.live_sources,
        Arc::clone(&i.live_routing),
        Arc::clone(&i.engine),
    );

    let out = vm2_slotjobs::register::register_all(
        runner,
        vm2_slotjobs::register::SlotJobs {
            records: Some(records),
            now: Some(now),
            pool: Some(pool_health),
            watchdog: Some(watchdog),
            capacity: Some(s9b.capacity),
            cli_guard: Some(s9b.cli_guard),
            zombie: Some(s9b.zombie),
            reaper: Some(s9b.reaper),
            revive: Some(revive),
            kernel_install: Some(s9b.kernel_install),
            host_memory: Some(s9b.host_memory),
            warmup: Some(Arc::clone(&i.monitors.warmup) as Arc<dyn vm2_slotjobs::misc::WarmupPort>),
            test_schedule: Some(Arc::new(vm2_monitors::test_schedule::TestSchedulePort {
                runner: Arc::clone(&i.monitors.schedule),
            })
                as Arc<dyn vm2_slotjobs::misc::TestSchedulePort>),
            health_probe: Some(
                Arc::clone(&i.monitors.health) as Arc<dyn vm2_slotjobs::misc::HealthProbePort>
            ),
            catalog: Some(s9b.catalog),
            proxy_probe: slots.probe.get().map(|lp| {
                Arc::new(vm2_proxyprobe::wiring::ProbeJob(Arc::clone(lp)))
                    as Arc<dyn vm2_slotjobs::misc::ProxyProbePort>
            }),
            refresh: Some(refresh_monitor),
            restart_policy: Some(s9b.restart_policy),
            idle_reload: Some(idle),
            crs_mock: i.crs_mock,
            refresh_first_delay: parse_delay(i.env.get("VM2D_REFRESH_FIRST_DELAY")),
        },
    );

    if let Some(shop) = i.shop {
        vm2_crag::shop::jobs::register(runner, shop, i.gemini_plane.shop.clone(), i.crs_mock);
    }
    vm2_crag::shop::jobs::register_subscription_refresh(runner, Arc::clone(&i.host.subscription));
    vm2_crag::shop::jobs::register_seat_settlement(runner, Arc::clone(&i.host.subscription));

    crate::cp_wire::gemini::register_jobs(runner, i.gemini_plane, i.crs_mock);

    register_usage_probe(runner, i.usage_plane, Arc::clone(&i.live_routing));

    register_codex_credential_keepalive(
        runner,
        Arc::clone(&i.codex_cred),
        Arc::clone(&i.live_routing),
        Arc::clone(&i.role),
    );

    register_siwc_keepalive(runner, i.codex_cred);

    vm2_panel::aggregator::register_job(
        runner,
        Arc::clone(&i.usage_deps),
        Arc::clone(&i.usage_deps.agg),
    );

    let role_overlap = Arc::clone(&i.role);
    register_backup_scheduler(
        runner,
        i.backup,
        Arc::new(move || role_overlap.is_overlap()),
    );

    vm2_cluster::jobs::register(runner, Arc::clone(&slots.cluster));

    let tracker = Arc::clone(&slots.tracker);
    let lstore = Arc::new(FlusherLifecycleStore(i.lifecycle_flusher));
    runner.register(
        JobSpec::any_role("credential-lifecycle-flush", Duration::from_millis(2_500))
            .initial_delay(Duration::from_millis(2_500))
            .timeout(Duration::from_secs(10)),
        job(move |_ctx| {
            let (t, s) = (Arc::clone(&tracker), Arc::clone(&lstore));
            async move {
                crate::cp_wire::slots::flush_lifecycles(&t, &s)
                    .await
                    .map(|()| JobOutcome::Done)
            }
        }),
    );

    register_quota_flusher(runner, i.quota_flusher);

    let trash = Arc::clone(&slots.trash);
    let identity = Arc::clone(&slots.identity);
    let vm_store = Arc::clone(&slots.vm_store);
    runner.register(
        JobSpec::leader("slot-trash-maintain", Duration::from_secs(600))
            .initial_delay(Duration::from_secs(600))
            .timeout(Duration::from_secs(300)),
        job(move |_ctx| {
            let t = Arc::clone(&trash);
            let id = Arc::clone(&identity);
            let store = Arc::clone(&vm_store);
            async move {
                let (m, pins) = tokio::task::spawn_blocking(move || {
                    // A previous leader may have exited after the startup scan.
                    if let Err(e) =
                        vm2_panel::handlers::slots::sched::recover_pending_drains(&store)
                    {
                        tracing::warn!(kind = ?e.kind(), "[slots] panel drain recovery failed");
                    }
                    let m = t.maintain();
                    let pins = vm2_slot::identity::custom_spec::sweep_orphan_slot_pins(
                        &id.project_root,
                        &id.env,
                        &t,
                        id.clock.now_ms(),
                    );
                    (m, pins)
                })
                .await
                .map_err(|e| e.to_string())?;
                crate::cp_wire::slots::log_trash_maintenance("periodic", &m);
                match pins {
                    Ok(ids) if !ids.is_empty() => {
                        tracing::info!(slots = ?ids, "[slots] removed orphan computer-spec pins");
                    }
                    Ok(_) => {}
                    Err(e) => tracing::warn!(error = %e, "[slots] computer-spec pin sweep failed"),
                }
                Ok(JobOutcome::Done)
            }
        }),
    );

    let mirror = Arc::clone(&slots.mirror);
    runner.register(
        JobSpec::leader("vm-pg-delete-retry", Duration::from_secs(60))
            .timeout(Duration::from_secs(30)),
        job(move |_ctx| {
            let m = Arc::clone(&mirror);
            async move {
                m.retry_pending().await;
                Ok(JobOutcome::Done)
            }
        }),
    );

    out
}

const QUOTA_FLUSH_INTERVAL: Duration = Duration::from_secs(1);

fn register_quota_flusher(
    runner: &Arc<JobRunner>,
    quota_flusher: vm2_store::flushers::QuotaFlusher,
) {
    runner.register(
        JobSpec::leader("account-quota-flusher", QUOTA_FLUSH_INTERVAL)
            .initial_delay(QUOTA_FLUSH_INTERVAL)
            .timeout(Duration::from_secs(30)),
        job(move |_ctx| {
            let f = quota_flusher.clone();
            async move {
                f.flush()
                    .await
                    .map(|_| JobOutcome::Done)
                    .map_err(|e| e.to_string())
            }
        }),
    );
}

/// Cap the handover flush to one tick so a blocked PG write cannot stall release; shutdown retries it.
pub(crate) async fn flush_quota_on_demote(flusher: &vm2_store::flushers::QuotaFlusher) {
    match tokio::time::timeout(QUOTA_FLUSH_INTERVAL, flusher.flush()).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => tracing::warn!(error = %e, "quota flush failed during demotion"),
        Err(_) => tracing::warn!("quota flush timed out during demotion"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vm2_jobs::TriggerResult;
    use vm2_store::flushers::QuotaFlusher;
    use vm2_store::repos::accounts::{AllocationInput, WindowUpdate};

    async fn with_quota_store(test: impl AsyncFnOnce(vm2_store::Store)) {
        let Some(base) = gateway_store::test_pg_url() else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return;
        };
        let schema = format!("quota_{}", uuid::Uuid::new_v4().simple());
        let sep = if base.contains('?') { '&' } else { '?' };
        let url = format!("{base}{sep}options=-csearch_path%3D{schema}");
        let pool = gateway_store::build_pg_pool(&url, 2).unwrap();
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig::from_env(),
            vm2_store::secure::SecretBox::new(None),
        );
        {
            let c = pool.get().await.unwrap();
            c.batch_execute(&format!("CREATE SCHEMA {schema}"))
                .await
                .unwrap();
            c.batch_execute(vm2_store::migrations::EMBEDDED_MIGRATIONS[0].1)
                .await
                .unwrap();
        }
        test(store).await;
        let c = pool.get().await.unwrap();
        c.batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
            .await
            .unwrap();
    }

    fn snapshot(f: &QuotaFlusher, id: &str, status: &str) {
        f.account(
            serde_json::from_value(serde_json::json!({
                "account_id": id, "unified": {"5h": {"status": status}}
            }))
            .unwrap(),
        );
        f.window(WindowUpdate {
            account_id: id.into(),
            session_window_status: Some(status.into()),
            ..Default::default()
        });
    }

    async fn blocked_writer(c: &deadpool_postgres::Object, table: &str) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let waiting = c
                    .query_opt(
                        "SELECT FROM pg_locks WHERE NOT granted AND relation = $1::text::regclass
                         AND pg_backend_pid() = ANY(pg_blocking_pids(pid))",
                        &[&table],
                    )
                    .await
                    .unwrap();
                if waiting.is_some() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("quota writer did not reach PG")
    }

    async fn abandoned_writers(c: &deadpool_postgres::Object, table: &str) -> i64 {
        let mut waiting = 0;
        for _ in 0..40 {
            waiting = c
                .query_one(
                    "SELECT count(*) FROM pg_locks
                     WHERE NOT granted AND relation = $1::text::regclass",
                    &[&table],
                )
                .await
                .unwrap()
                .get(0);
            if waiting == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        waiting
    }

    async fn cancel_quota_flush(demote: bool) {
        with_quota_store(async |store| {
            let f = QuotaFlusher::new(store.clone());
            snapshot(&f, "a", "active");
            snapshot(&f, "b", "active");
            f.allocation("a", AllocationInput::default());
            let role = RoleCell::new(vm2_core::role::Role::Leader);
            let runner = JobRunner::new(tokio::runtime::Handle::current(), role.subscribe(), Duration::ZERO);
            register_quota_flusher(&runner, f.clone());
            let c = store.db().write().await.unwrap();
            c.batch_execute("BEGIN; LOCK TABLE accounts IN SHARE MODE").await.unwrap();
            let jobs = runner.clone();
            let run = tokio::spawn(async move { jobs.trigger("account-quota-flusher").await });
            blocked_writer(&c, "accounts").await;
            if demote {
                snapshot(&f, "b", "blocked");
                role.stop_leader_jobs();
                assert_eq!(runner.cancel_leader_runs(), ["account-quota-flusher"]);
            } else {
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(31)).await;
                tokio::time::resume();
            }
            let reason = if demote { "cancelled" } else { "timeout" };
            assert_eq!(run.await.unwrap(), TriggerResult::Ran(Err(reason.into())));
            assert_eq!(abandoned_writers(&c, "accounts").await, 0);
            let next = store.db().hot().await.unwrap();
            tokio::time::timeout(Duration::from_secs(1), next.simple_query("SELECT 1"))
                .await.expect("a busy connection went back to the pool").unwrap();
            drop(next);
            let row = c.query_one(
                "SELECT (SELECT count(*) FROM accounts), (SELECT count(*) FROM account_allocations)",
                &[],
            ).await.unwrap();
            assert_eq!((row.get::<_, i64>(0), row.get::<_, i64>(1)), (0, 0));
            assert_eq!(f.pending(), (2, 2, 1));
            if demote {
                tokio::time::timeout(Duration::from_secs(2), flush_quota_on_demote(&f))
                    .await.expect("blocked quota write delayed handover");
                assert_eq!(f.pending(), (2, 2, 1));
            }
            c.batch_execute("ROLLBACK").await.unwrap();
            assert_eq!(f.flush().await.unwrap(), (2, 2, 1));
            assert_eq!(f.pending(), (0, 0, 0));
            let status = if demote { "blocked" } else { "active" };
            for (id, expected) in [("a", "active"), ("b", status)] {
                let row = c.query_one(
                    "SELECT extra::jsonb #>> '{unified,5h,status}', session_window_status
                     FROM accounts WHERE id = $1",
                    &[&id],
                ).await.unwrap();
                assert_eq!(row.get::<_, &str>(0), expected);
                assert_eq!(row.get::<_, &str>(1), expected);
            }
            assert_eq!(store.accounts().allocation_count("a").await.unwrap(), 1);
        }).await;
    }

    #[tokio::test]
    async fn quota_flush_timeout_restores_batch() {
        cancel_quota_flush(false).await;
    }

    #[tokio::test]
    async fn quota_flush_demotion_preserves_newer_snapshot() {
        cancel_quota_flush(true).await;
    }

    #[tokio::test]
    async fn quota_flush_cancelled_after_commit_keeps_distinct_samples_once() {
        with_quota_store(async |store| {
            let f = QuotaFlusher::new(store.clone());
            let sample = AllocationInput {
                at: Some("2026-01-01T00:00:00.000Z".into()),
                ..Default::default()
            };
            f.allocation("a", sample.clone());
            let c = store.db().write().await.unwrap();
            c.batch_execute(
                "CREATE FUNCTION hold_commit() RETURNS trigger LANGUAGE plpgsql AS $$
                    BEGIN LOCK TABLE account_runtime IN ACCESS SHARE MODE; RETURN NEW; END $$;
                CREATE CONSTRAINT TRIGGER hold_commit AFTER INSERT ON account_allocations
                DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION hold_commit()",
            )
            .await
            .unwrap();
            c.batch_execute("BEGIN; LOCK TABLE account_runtime IN ACCESS EXCLUSIVE MODE")
                .await
                .unwrap();
            let mut flush = Box::pin(f.flush());
            tokio::select! {
                result = &mut flush => panic!("expected a blocked commit, got {result:?}"),
                _ = blocked_writer(&c, "account_runtime") => {}
            }
            c.batch_execute("ROLLBACK").await.unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                while !c
                    .query_one("SELECT EXISTS (SELECT FROM account_allocations)", &[])
                    .await
                    .unwrap()
                    .get::<_, bool>(0)
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("commit was not visible");
            drop(flush);
            assert_eq!(f.pending(), (0, 0, 1));
            f.allocation("a", sample);
            f.flush().await.unwrap();
            assert_eq!(store.accounts().allocation_count("a").await.unwrap(), 2);
        })
        .await;
    }

    #[tokio::test]
    async fn cancelled_lifecycle_flush_ends_in_pg_and_is_written_by_the_next_one() {
        with_quota_store(async |store| {
            let c = store.db().write().await.unwrap();
            for (name, sql) in vm2_store::migrations::EMBEDDED_MIGRATIONS {
                if name.contains("credential_lifecycle") {
                    c.batch_execute(sql).await.unwrap();
                }
            }
            let f = vm2_store::flushers::LifecycleFlusher::new(store.clone());
            let event = serde_json::json!({
                "provider": "openai", "slot_id": "slot", "event_type": "imported"
            });
            f.event(event.as_object().unwrap());
            let table = "credential_lifecycle_events";
            c.batch_execute(&format!("BEGIN; LOCK TABLE {table} IN SHARE MODE"))
                .await
                .unwrap();
            let mut flush = Box::pin(f.flush());
            tokio::select! {
                result = &mut flush => panic!("expected a blocked write, got {result:?}"),
                _ = blocked_writer(&c, table) => {}
            }
            drop(flush);
            assert_eq!(abandoned_writers(&c, table).await, 0);
            c.batch_execute("ROLLBACK").await.unwrap();
            assert_eq!(f.flush().await.unwrap(), (0, 0, 1));
        })
        .await;
    }
}
