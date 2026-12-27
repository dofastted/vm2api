//! I1 step 2: the slot control plane.
//!
//! - registry: `vms/<id>.json` through vm2-slot [`VmStore`], the 24-hour recycle bin, and the PG
//!   `vms` mirror — `PgVmMirror::reconcile_startup` runs once on the leader and never rebuilds or
//!   upserts a slot whose row is in the persistent pending-delete queue; every record write reaches
//!   the mirror through the store's write hook (H11, Node `setVmWriteHook`);
//! - the per-slot serial executor (`SlotLifecycle::exec`, Node's `withVmLock`);
//! - the Docker Engine client on the daemon socket (`VM2D_DOCKER_SOCKET`, default
//!   `/var/run/docker.sock`);
//! - the exit controller: one [`ProxyService`] (proxy pool + `ExitController`) shared by the panel
//!   proxy routes and the lifecycle's [`ExitPort`] ([`ProxyExit`]) — one writer, never a silent
//!   rebind (boots keep or refuse, only an exit-less slot gets a first exit);
//! - lifecycle `Deps` with `cluster` = vm2-cluster `ManagerClusterPort`;
//! - vm2-oauth single-writer refresh (`RefreshCoordinator`), the credential lifecycle tracker
//!   flushed into vm2-store.
//!
//! The container execution layer (`startSlotReady` / `reloadSlotReady` / destroy / diagnose) is
//! [`crate::cp_wire::slotexec::EngineSlotRuntime`]; its host half is attached after the
//! lifecycle exists ([`SlotPlane::runtime`], late cells).

use scheduler_core::SchedulerEngine;
use scheduler_proto::{NodeKey, UnrestRequest};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use vm2_core::EnvMap;
use vm2_core::role::RoleCell;
use vm2_panel::handlers::proxies::{
    EgressRunner, NodeList, PgProxyPersistence, ProxyService, SharedSlots,
};
use vm2_slot::docker_engine::{Engine, UnixConnector};
use vm2_slot::exit_control::{BootKind, ControlError, ExitAudit, SlotRecords};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::lifecycle::exit_adapter::FileSlots;
use vm2_slot::lifecycle::{
    CredentialPort, Deps, ExitPort, LifecycleSink, PanelPort, SchedulerPort, SlotLifecycle,
    WatchdogPort,
};
use vm2_slot::pg_mirror::{PgVmMirror, ReconcileReport};
use vm2_slot::proxy_pool::Pool as ProxyPool;
use vm2_slot::trash::SlotTrash;
use vm2_slot::util::{Clock as SlotClock, SystemClock as SlotSystemClock};
use vm2_slot::vm_file::VmStore;
use vm2_slotjobs::common::Holds;
use vm2_store::Store;

/// 503 of every execution step without an attached owner.
pub const SLOT_RUNTIME_UNWIRED: &str = "slot_runtime_unwired";

/// Callback invoked whenever a slot / cluster write requires a topology resync.
pub type ResyncCallback = Arc<dyn Fn(&str) + Send + Sync>;

/// Everything the slot control plane is made of.
pub struct SlotPlane {
    pub project_root: PathBuf,
    pub vm_store: Arc<VmStore>,
    pub trash: Arc<SlotTrash>,
    pub mirror: Arc<PgVmMirror>,
    pub engine: Arc<Engine<UnixConnector>>,
    pub proxies: Arc<ProxyService>,
    pub lifecycle: Arc<SlotLifecycle>,
    pub cluster: Arc<vm2_cluster::manager::ClusterManager>,
    _node_egress: Option<Arc<super::refresh_record::NodeEgress>>,
    /// The one node-image job table (also answers node edit's `build_running`).
    pub images: Arc<vm2_cluster::node_images::SlotImageJobs>,
    /// `manager.localStatus` for the cluster routes.
    pub local_status: Arc<vm2_cluster::local_status::LocalStatus>,
    pub allow_tcg: bool,
    pub holds: Arc<Holds>,
    pub tracker: Arc<vm2_oauth::lifecycle::LifecycleTracker>,
    /// Restarts billing when a slot or Gemini environment goes to another tenant.
    pub owner_changes: Arc<super::owner_change::OwnerChanges>,
    pub refresh: Arc<vm2_oauth::refresh::RefreshCoordinator>,
    /// S2b slot identity (traits reset, create body, package import, start-path preparation).
    pub identity: Arc<vm2_slot::identity::source::SlotIdentity>,
    /// The leader's startup reconcile (`None` on a standby).
    pub reconcile: Option<ReconcileReport>,
    /// The lifecycle's execution layer (host half attached by [`crate::cp_wire::host`]).
    pub runtime: Arc<crate::cp_wire::slotexec::EngineSlotRuntime>,
    /// The lifecycle's panel bookkeeping (supplier tags attached with the host plane).
    pub panel_port: Arc<HostPanelPort>,
    /// The proxy routes' exit runner (executor attached with the host plane).
    pub egress_runner: Arc<HostEgress>,
    /// The panel's proxy network port; the probe loop attaches to it.
    pub probe_net: Arc<vm2_proxyprobe::wiring::LateNet>,
    /// The probe loop (set once built; `fill_timezone` reads exit geo through it).
    pub probe: std::sync::OnceLock<Arc<vm2_proxyprobe::probe::ProbeLoop>>,
    /// MISC2 (A16): the kernel watchdog's fault table and restart budget for slot diagnosis.
    pub kernel_watch: std::sync::OnceLock<KernelWatchView>,
    /// Shared watchdog port (`Holds` + attached `KernelWatchView`) for C2 reconciler parity.
    pub watchdog_port: Arc<HoldsWatchdog>,
    /// `syncNodeLocalEgress` (activation task + `onNodesChanged`).
    pub local_egress: Arc<LocalEgressSync>,
    /// RFPUB: late-attached `HostCredentialsService::refresh_publisher()` (`ClusterRefreshPublisher`,
    /// preserving local UDS, cluster-node SSH 2x retry, and custom-erofs KVM `kin-slot-agent`
    /// projection) bound by `control_plane.rs` Step 6a into [`crate::cp_wire::console::MirroringRefreshPublisher`].
    pub refresh_publisher: Arc<std::sync::OnceLock<Arc<dyn vm2_oauth::worker::RefreshPublisher>>>,
}

/// What `diagnoseSlotServices`' `watchdogCheck` reads (`kernelFaults`, `watchdog.restartsInWindow`).
#[derive(Clone)]
pub struct KernelWatchView {
    pub faults: Arc<vm2_slotjobs::common::KernelFaults>,
    pub watchdog: std::sync::Weak<vm2_slotjobs::watchdog::KernelWatchdog>,
}

impl SlotPlane {
    /// Attach `HostCredentialsService::refresh_publisher()` to the single-writer refresh pipeline.
    pub fn attach_refresh_publisher(
        &self,
        publisher: Arc<dyn vm2_oauth::worker::RefreshPublisher>,
    ) {
        let _ = self.refresh_publisher.set(publisher);
    }

    /// Every slot record in file-name order (`listVms` without the views).
    pub fn records(&self) -> Vec<JsObject> {
        vm2_slot::vm_file::scan_vm_records(&self.vm_store.vms_dir())
            .0
            .into_iter()
            .map(|(_, vm)| vm)
            .collect()
    }
}

// ----------------------------------------------------------------------------- adapters

/// The lifecycle's exit port over the panel's [`ProxyService`] (the one exit controller of the
/// process). Pool changes are persisted like the proxy routes do (`ProxyPersistence::save`).
pub struct ProxyExit {
    pub svc: Arc<ProxyService>,
    pub allow_platform_fallback: bool,
}

impl ProxyExit {
    fn with<R>(
        &self,
        f: impl FnOnce(&mut vm2_slot::exit_control::ExitController<SharedSlots>) -> R,
    ) -> R {
        debug_assert!(
            !vm2_slot::vm_file::record_lock_held(),
            "exit controller taken while holding a vm.json record lock"
        );
        let svc = Arc::clone(&self.svc);
        let run = move || {
            let handle = tokio::runtime::Handle::current();
            handle.block_on(async move {
                let mut ctl = svc.write_pool().await;
                let out = f(&mut ctl);
                if ctl.rows_changed() {
                    if let Err(e) = svc
                        .persistence
                        .save(ctl.pool.rows(), &ctl.pool.config)
                        .await
                    {
                        tracing::warn!(error = %e, "[exit] proxy pool save failed");
                    }
                }
                out
            })
        };
        tokio::task::block_in_place(run)
    }
}

impl ExitPort for ProxyExit {
    fn boot(
        &self,
        vm_id: &str,
        kind: BootKind,
        owner: Option<&str>,
    ) -> Result<Option<ExitAudit>, ControlError> {
        let fb = self.allow_platform_fallback;
        self.with(|c| c.boot(vm_id, kind, owner, fb))
    }
    fn check_boot(&self, vm_id: &str, owner: Option<&str>) -> Result<(), ControlError> {
        let fb = self.allow_platform_fallback;
        self.with(|c| c.check_boot(vm_id, owner, fb))
    }
    fn create_exit(
        &self,
        vm_id: &str,
        owner: Option<&str>,
    ) -> Result<Option<ExitAudit>, ControlError> {
        let fb = self.allow_platform_fallback;
        self.with(|c| c.create_exit(vm_id, owner, fb))
    }
    fn slot_deleted(&self, vm_id: &str) {
        self.with(|c| c.pool.pool.unbind_vm(vm_id));
    }
    fn release_create(&self, vm_id: &str) {
        self.with(|c| c.pool.pool.unbind_vm(vm_id));
    }
    fn create_bind(&self, vm_id: &str, proxy_id: &str) -> Result<Option<ExitAudit>, ControlError> {
        self.with(|c| c.create_bind(vm_id, proxy_id).map(Some))
    }
    fn proxy_row(&self, proxy_id: &str) -> Option<JsObject> {
        self.with(|c| c.pool.pool.row(proxy_id).cloned())
    }
}

/// Lifecycle events into the vm2-oauth tracker (one tracker for refresh and lifecycle).
pub struct TrackerSink(pub Arc<vm2_oauth::lifecycle::LifecycleTracker>);

fn js_str(o: &JsObject, k: &str) -> Option<String> {
    o.get(k).filter(|v| v.truthy()).map(JsValue::to_js_string)
}

fn js_to_serde(v: &JsValue) -> Value {
    serde_json::from_str(&vm2_slot::jscompat_local::json::stringify(v)).unwrap_or(Value::Null)
}

impl LifecycleSink for TrackerSink {
    fn record_event(&self, e: JsObject) {
        use vm2_oauth::lifecycle::{LifecycleEvent, LifecycleSink as _, TrackerCall};
        let opt = |k: &str| e.get(k).map(js_to_serde).filter(|v| !v.is_null());
        self.0.call(TrackerCall::RecordEvent(LifecycleEvent {
            slot_id: js_str(&e, "slotId").unwrap_or_default(),
            provider: js_str(&e, "provider").unwrap_or_else(|| "anthropic".into()),
            slot_code: opt("slotCode"),
            email: opt("email"),
            owner_user_id: opt("ownerUserId"),
            event_type: js_str(&e, "eventType").unwrap_or_default(),
            reason: js_str(&e, "reason"),
            detail: js_str(&e, "detail"),
            actor: js_str(&e, "actor").unwrap_or_else(|| "system".into()),
            meta: e.get("meta").map(js_to_serde).unwrap_or_else(|| json!({})),
            idempotency_key: js_str(&e, "idempotencyKey").unwrap_or_default(),
        }));
    }
    fn credential_state_change(&self, e: JsObject) {
        tracing::debug!(event = %vm2_slot::jscompat_local::json::stringify(&JsValue::Object(e)), "[lifecycle] credential state change");
    }
    fn credential_ended(&self, e: JsObject) {
        use vm2_oauth::lifecycle::{CredentialEnded, LifecycleSink as _, TrackerCall};
        self.0.call(TrackerCall::CredentialEnded(CredentialEnded {
            slot_id: js_str(&e, "slotId").unwrap_or_default(),
            provider: js_str(&e, "provider").unwrap_or_else(|| "anthropic".into()),
            status: js_str(&e, "status").unwrap_or_else(|| "ended".into()),
            reason: js_str(&e, "reason").unwrap_or_default(),
            end_detail: js_str(&e, "endDetail"),
            actor: js_str(&e, "actor").unwrap_or_else(|| "system".into()),
        }));
    }
}

/// vm2-oauth's lifecycle store over the vm2-store credential-lifecycle flusher.
pub struct FlusherLifecycleStore(pub vm2_store::flushers::LifecycleFlusher);

#[async_trait::async_trait]
impl vm2_oauth::lifecycle::LifecycleStore for FlusherLifecycleStore {
    async fn upsert_lifecycles(
        &self,
        rows: Vec<vm2_oauth::lifecycle::LifecycleRow>,
    ) -> Result<(), String> {
        for r in rows {
            if let Ok(Value::Object(m)) = serde_json::to_value(&r) {
                self.0.structural(&m);
            }
        }
        Ok(())
    }
    async fn insert_events(&self, events: Vec<Value>) -> Result<(), String> {
        for e in events {
            if let Value::Object(m) = e {
                self.0.event(&m);
            }
        }
        Ok(())
    }
    async fn active_by_slot(
        &self,
        _slot_id: &str,
    ) -> Result<Option<vm2_oauth::lifecycle::LifecycleRow>, String> {
        Ok(None)
    }
}

/// Hand the tracker's buffer to the flusher and write it to PG in one transaction, so a swapped
/// row, its successor and their events land together.
pub async fn flush_lifecycles(
    tracker: &vm2_oauth::lifecycle::LifecycleTracker,
    store: &FlusherLifecycleStore,
) -> Result<(), String> {
    tracker.flush(store).await?;
    store.0.flush().await.map(drop).map_err(|e| e.to_string())
}

/// The tracker's [`vm2_oauth::lifecycle::ColdLookup`] over PG.
pub fn stored_lifecycle(store: Store) -> vm2_oauth::lifecycle::ColdLookup {
    Arc::new(move |c| {
        let (store, slot) = (store.clone(), c.slot_id.clone());
        let found = crate::cp_wire::hot::block(async move {
            store.credential_lifecycles().take_over_active(&slot).await
        })?;
        let row = found
            .inspect_err(|e| tracing::warn!(error = %e, slot = %c.slot_id, "[lifecycle] stored row unavailable"))
            .ok()??;
        Some(vm2_oauth::lifecycle::LifecycleRow {
            lifecycle_id: row.lifecycle_id,
            credential_key: row.credential_key,
            provider: row.provider,
            auth_method: row.auth_method,
            slot_id: row.slot_id,
            slot_code: row.slot_code,
            external_account_id: row.external_account_id,
            email: row.email,
            owner_user_id: row.owner_user_id,
            load_source: row.load_source,
            end_detail: row.end_detail,
            actor: row.actor,
            status: row.status,
            loaded_at: row.loaded_at,
            ended_at: row.ended_at,
            end_reason: row.end_reason,
            active_since: row.active_since,
            active_ms: row.active_ms,
            last_state: row.last_state.unwrap_or_else(|| "ok".into()),
            refresh_count: row.refresh_count,
            refresh_fail_count: row.refresh_fail_count,
            last_refreshed_at: row.last_refreshed_at,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    })
}

/// The lifecycle's scheduler side effects on the embedded [`SchedulerEngine`].
pub struct EngineSchedulerPort {
    pub engine: Arc<SchedulerEngine>,
    pub on_resync: ResyncCallback,
    pub release_slot: vm2_hostports::create_env::ReleaseSlotFn,
}

impl SchedulerPort for EngineSchedulerPort {
    fn unrest_codex(&self, id: &str, original: &JsObject) -> bool {
        let vm = vm2_slot::json_bridge::to_serde(&JsValue::Object(original.clone()));
        let result = self.engine.unrest_for_grant(
            UnrestRequest {
                node_key: format!("codex_vm:{id}").into(),
                model_scope: None,
                permanent_only: false,
                clear_ban: false,
                credential_replaced: false,
            },
            &vm2_schedcfg::codex::quota_grant(&vm),
        );
        if result.ok {
            (self.on_resync)("slot_lifecycle_unrest");
        }
        result.ok
    }
    fn unrest_node(&self, node_key: &str) {
        let _ = self.engine.unrest(UnrestRequest {
            node_key: NodeKey::from(node_key),
            model_scope: None,
            permanent_only: false,
            clear_ban: false,
            credential_replaced: false,
        });
        (self.on_resync)("slot_lifecycle_unrest");
    }
    fn notify_capacity(&self, _key: &str) {
        (self.on_resync)("notify_capacity");
    }
    fn delete_sticky(&self, _node_type: &str, _node_id: &str) {
        (self.on_resync)("delete_sticky");
    }
    fn mark_slot_inactive(&self, vm_id: &str, provider: &str) {
        (self.release_slot)(vm_id, provider);
        (self.on_resync)("slot_inactive");
    }
    fn reset_session_state(&self, _vm_id: &str, _account_id: Option<&str>, _epoch: Option<f64>) {}
}

/// The lifecycle's watchdog hooks on the S9 [`Holds`] + live [`KernelWatchView`] (faults &
/// watchdog restart/retry/probe state) so C2 scans and clears complete watchdog state (`P1-A`).
pub struct HoldsWatchdog {
    pub holds: Arc<Holds>,
    pub watch: Arc<std::sync::OnceLock<KernelWatchView>>,
}

impl HoldsWatchdog {
    pub fn new(holds: Arc<Holds>) -> Self {
        Self {
            holds,
            watch: Arc::new(std::sync::OnceLock::new()),
        }
    }
}

impl WatchdogPort for HoldsWatchdog {
    fn hold(&self, vm_id: &str, tag: &str) {
        self.holds.hold_now(vm_id, tag);
    }
    fn release(&self, vm_id: &str, tag: &str) {
        self.holds.release(vm_id, tag);
    }
    fn reset(&self, vm_id: &str) -> bool {
        if let Some(w) = self.watch.get() {
            if let Some(wd) = w.watchdog.upgrade() {
                return wd.reset(vm_id);
            }
            return w.faults.delete(vm_id);
        }
        false
    }
    fn release_install_hold(&self, vm_id: &str) {
        self.holds.release(vm_id, "kernel_install");
    }
    fn tracked_ids(&self) -> Vec<String> {
        let mut ids: std::collections::BTreeSet<String> =
            self.holds.tracked_ids().into_iter().collect();
        if let Some(w) = self.watch.get() {
            ids.extend(w.faults.tracked_ids());
            if let Some(wd) = w.watchdog.upgrade() {
                ids.extend(wd.tracked_ids());
            }
        }
        ids.into_iter().collect()
    }
    fn forget(&self, vm_id: &str) -> bool {
        let mut changed = self.holds.forget(vm_id);
        if let Some(w) = self.watch.get() {
            if w.faults.delete(vm_id) {
                changed = true;
            }
            if let Some(wd) = w.watchdog.upgrade()
                && wd.forget(vm_id)
            {
                changed = true;
            }
        }
        changed
    }
}

/// `vmHasSchedulableCredential`: a `credentials.json` under the slot's CLI home.
pub struct FileCredentials {
    pub project_root: PathBuf,
}

impl CredentialPort for FileCredentials {
    fn has_schedulable_credential(&self, vm: &JsObject) -> bool {
        let vm_val = vm2_slot::json_bridge::to_serde(&JsValue::Object(vm.clone()));
        crate::cp_wire::slotexec::has_schedulable_credential(&self.project_root, &vm_val)
    }
    fn invalidate_live_cache(&self) {
        crate::cp_wire::live_cred_cache::global().invalidate_all();
    }
}

/// Panel bookkeeping of a delete: supplier tag removal, test schedule removal, and active slot
/// invalidation callback.
#[derive(Default)]
pub struct HostPanelPort {
    pub tags: std::sync::OnceLock<Arc<vm2_hostports::stores::SupplierTagStore>>,
    /// S9c: the VM test schedule (a deleted slot's plan and renew claim go with it).
    pub schedule:
        parking_lot::RwLock<Option<Arc<vm2_monitors::test_schedule::VmTestScheduleRunner>>>,
    pub on_active_cleared: std::sync::OnceLock<ResyncCallback>,
}

impl PanelPort for HostPanelPort {
    fn supplier_tag_remove(&self, vm_id: &str) {
        if let Some(t) = self.tags.get() {
            t.remove("vm", vm_id);
        }
    }
    fn test_schedule_remove(&self, vm_id: &str) {
        if let Some(s) = self.schedule.read().as_ref() {
            s.remove(vm_id);
        }
    }
    fn test_schedule_vm_ids(&self) -> Vec<String> {
        self.schedule
            .read()
            .as_ref()
            .map(|s| s.saved_vm_ids())
            .unwrap_or_default()
    }
    fn active_cleared(&self) {
        if let Some(cb) = self.on_active_cleared.get() {
            cb("active_vm_cleared");
        }
    }
}

/// Egress host plumbing for the proxy routes (`ensureProxyEgress` / `stopProxyEgress` / the
/// running slot's reload / `slotsStillOnEgress`) over the exit executor (vm2-hostports
/// `egress`, I2b).
#[derive(Default)]
pub struct HostEgress {
    pub exec: std::sync::OnceLock<Arc<dyn vm2_hostports::egress::VmEgress>>,
    pub proxies: std::sync::OnceLock<std::sync::Weak<ProxyService>>,
    pub lifecycle: std::sync::OnceLock<std::sync::Weak<SlotLifecycle>>,
    /// `KIN_CRS_MOCK=1` (Node `process.env.KIN_CRS_MOCK === '1'`): no slot reloads.
    pub mock: bool,
    /// Project root (`vmHasSchedulableCredential` reads the slot's credential file).
    pub project_root: PathBuf,
}

impl HostEgress {
    pub fn attach(
        &self,
        exec: Arc<dyn vm2_hostports::egress::VmEgress>,
        proxies: &Arc<ProxyService>,
        lifecycle: &Arc<SlotLifecycle>,
    ) {
        let _ = self.exec.set(exec);
        let _ = self.proxies.set(Arc::downgrade(proxies));
        let _ = self.lifecycle.set(Arc::downgrade(lifecycle));
    }

    /// The proxy probe's `repairEgress(proxy, shouldStart)` (`ensureProxyEgress`).
    pub async fn repair_probe(
        &self,
        proxy: &JsObject,
        should_start: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<Value, String> {
        let Some(exec) = self.exec.get() else {
            return Err(SLOT_RUNTIME_UNWIRED.into());
        };
        let cfg = match self.proxies.get().and_then(std::sync::Weak::upgrade) {
            Some(svc) => Some(svc.ctl.lock().await.pool.config.clone()),
            None => None,
        };
        exec.repair_proxy(&JsValue::Object(proxy.clone()), should_start, cfg.as_ref())
            .await
    }

    async fn row_and_config(&self, proxy_id: &str) -> (Option<JsObject>, Option<JsObject>) {
        let Some(svc) = self.proxies.get().and_then(std::sync::Weak::upgrade) else {
            return (None, None);
        };
        let ctl = svc.ctl.lock().await;
        (
            ctl.pool.pool.row(proxy_id).cloned(),
            Some(ctl.pool.config.clone()),
        )
    }
}

/// The pool's `proxy_pool_config` (the exit executor reads DNS / subnet / IPv6 / probe settings).
pub fn pool_config_fn(svc: Arc<ProxyService>) -> crate::cp_wire::egress::PoolConfigFn {
    let weak = Arc::downgrade(&svc);
    Arc::new(move || {
        let weak = weak.clone();
        Box::pin(async move {
            let svc = weak.upgrade()?;
            let ctl = svc.ctl.lock().await;
            Some(ctl.pool.config.clone())
        })
    })
}

#[async_trait::async_trait]
impl EgressRunner for HostEgress {
    fn live(&self) -> bool {
        !self.mock
    }
    async fn ensure(&self, proxy_id: &str) -> Result<(), String> {
        let Some(exec) = self.exec.get() else {
            return Err(SLOT_RUNTIME_UNWIRED.into());
        };
        let (row, cfg) = self.row_and_config(proxy_id).await;
        let proxy = match row {
            Some(r) => JsValue::Object(r),
            None if proxy_id == vm2_slot::naming::LOCAL_EGRESS_ID => {
                JsValue::Object(JsObject::new().with("id", proxy_id))
            }
            None => return Err(format!("proxy {proxy_id} not found")),
        };
        exec.ensure_proxy(&proxy, cfg.as_ref()).await.map(|_| ())
    }
    async fn refresh_helpers(&self) -> Value {
        if self.mock {
            return json!({ "ok": true, "items": [] });
        }
        let (Some(exec), Some(svc)) = (
            self.exec.get(),
            self.proxies.get().and_then(std::sync::Weak::upgrade),
        ) else {
            return json!({ "ok": false, "error": SLOT_RUNTIME_UNWIRED, "items": [] });
        };
        let ids: Vec<String> = {
            let ctl = svc.ctl.lock().await;
            ctl.pool
                .rows()
                .iter()
                .filter_map(|r| {
                    let id = r.get("id")?.to_js_string();
                    let row = JsValue::Object(r.clone());
                    (!vm2_slot::naming::is_local_egress_proxy(Some(&row))).then_some(id)
                })
                .collect()
        };
        let helpers = vm2_hostports::egress::replace::ExitHelpers {
            exec: exec.as_ref(),
            current: &|id: String| Box::pin(async move { self.row_and_config(&id).await }),
        };
        vm2_hostports::egress::replace::refresh_helpers(&helpers, &ids).await
    }
    async fn stop(&self, proxy_id: &str) {
        if let Some(exec) = self.exec.get() {
            let (_, cfg) = self.row_and_config(proxy_id).await;
            exec.stop_proxy(proxy_id, cfg.as_ref()).await;
        }
    }
    async fn reload_slot(&self, vm_id: &str, hold_tag: &str) -> Value {
        let Some(lc) = self.lifecycle.get().and_then(std::sync::Weak::upgrade) else {
            return json!({ "ok": false, "error": SLOT_RUNTIME_UNWIRED });
        };
        let tag = hold_tag.to_owned();
        self.write_schedule(vm_id, move |vm, now| {
            vm2_slot::schedule_state::apply_hold(
                vm,
                vm2_slot::schedule_state::HOLD_MAINTENANCE,
                Some(JsValue::Object(JsObject::new().with("tag", tag))),
                now,
            )
            .is_ok()
        })
        .await;
        match lc
            .execute(vm_id, vm2_slot::lifecycle::SlotCmd::Reload)
            .await
        {
            Ok(_) => {
                self.restore_schedulable_if_ready(vm_id, "proxy_rebind")
                    .await;
                json!({ "ok": true, "error": Value::Null })
            }
            Err(e) => json!({ "ok": false, "error": e.message }),
        }
    }
    async fn follows(&self, vm_id: &str, proxy_id: &str) -> Value {
        if self.mock {
            return json!({ "ok": true, "checked": false });
        }
        if let Some(lc) = self.lifecycle.get().and_then(std::sync::Weak::upgrade) {
            if let Ok(Some(vm)) = lc.deps.store.read(vm_id) {
                if vm2_slot::kind::uses_host_codex_runtime(&JsValue::Object(vm), &lc.deps.env) {
                    return json!({ "ok": true, "checked": false });
                }
            }
        }
        let Some(exec) = self.exec.get() else {
            return json!({ "ok": Value::Null, "checked": false, "error": SLOT_RUNTIME_UNWIRED });
        };
        let r = exec.container_follows(vm_id, proxy_id).await;
        if r.get("ok") == Some(&Value::Bool(false)) {
            self.write_schedule(vm_id, |vm, now| {
                let tag = JsObject::new().with("tag", "proxy_rebind_egress_stale");
                vm2_slot::schedule_state::apply_hold(
                    vm,
                    vm2_slot::schedule_state::HOLD_MAINTENANCE,
                    Some(JsValue::Object(tag)),
                    now,
                )
                .is_ok()
            })
            .await;
        }
        r
    }
    async fn slots_still_on(&self, network: &str) -> Vec<String> {
        let Some(exec) = self.exec.get() else {
            return Vec::new();
        };
        match exec.network(network).await {
            Ok(Some(view)) => vm2_hostports::egress::slots_on_network(&view),
            _ => Vec::new(),
        }
    }
    async fn reload_shared(&self, _dns_primary: &Value) -> Option<Value> {
        let exec = self.exec.get()?;
        if exec.shared_routes("") == 0 {
            return None;
        }
        Some(json!({
            "proxy_id": vm2_slot::naming::shared_egress_id(""),
            "ok": false,
            "error": "shared_egress_unsupported",
        }))
    }
    async fn sync_ipv6(&self) -> Vec<Value> {
        let Some(exec) = self.exec.get() else {
            return Vec::new();
        };
        let Some(svc) = self.proxies.get().and_then(std::sync::Weak::upgrade) else {
            return Vec::new();
        };
        let (rows, vms) = {
            let ctl = svc.ctl.lock().await;
            let mut ids = ctl.slots.ids();
            ids.sort();
            let vms: Vec<JsObject> = ids.iter().filter_map(|id| ctl.slots.get(id)).collect();
            (ctl.pool.rows().to_vec(), vms)
        };
        let svc2 = svc.clone();
        let policy = move || -> vm2_hostports::BoxFut<'_, (bool, Option<JsObject>)> {
            let svc = svc2.clone();
            Box::pin(async move {
                let cfg = svc.ctl.lock().await.pool.config.clone();
                (
                    cfg.get("ipv6_enabled") == Some(&JsValue::Bool(true)),
                    Some(cfg),
                )
            })
        };
        vm2_hostports::egress::sync_ipv6_proxy_egress(exec.as_ref(), &rows, &vms, &policy).await
    }
}

impl HostEgress {
    async fn write_schedule(&self, vm_id: &str, mutate: impl FnOnce(&mut JsObject, i64) -> bool) {
        let Some(svc) = self.proxies.get().and_then(std::sync::Weak::upgrade) else {
            return;
        };
        let mut ctl = svc.ctl.lock().await;
        let Some(mut vm) = ctl.slots.get(vm_id) else {
            return;
        };
        vm2_slot::schedule_state::migrate_schedule_record(&mut vm);
        let now = (ctl.now_ms)();
        if !mutate(&mut vm, now) {
            return;
        }
        let _ = ctl.write_vm(vm_id, vm, vm2_slot::exit::ExitChange::Forbidden);
    }

    async fn restore_schedulable_if_ready(&self, vm_id: &str, by: &str) {
        use vm2_slot::schedule_state as ss;
        self.write_schedule(vm_id, |vm, now| {
            let reason = vm
                .get("schedule_hold")
                .and_then(|h| h.get("reason"))
                .and_then(JsValue::as_str);
            if reason != Some(ss::HOLD_MAINTENANCE) {
                return false;
            }
            ss::apply_clear_hold(vm, ss::HOLD_MAINTENANCE, None, now);
            true
        })
        .await;
        let record = match self.proxies.get().and_then(std::sync::Weak::upgrade) {
            Some(svc) => svc.ctl.lock().await.slots.get(vm_id),
            None => None,
        };
        let has_cred = record.as_ref().is_some_and(|r| {
            crate::cp_wire::slotexec::has_schedulable_credential(
                &self.project_root,
                &vm2_slot::json_bridge::to_serde(&JsValue::Object(r.clone())),
            )
        });
        if !has_cred {
            self.write_schedule(vm_id, |vm, now| {
                let same = vm
                    .get("unschedulable")
                    .and_then(|u| u.get("reason"))
                    .and_then(JsValue::as_str)
                    == Some("no_credential");
                !same && ss::apply_unschedulable(vm, "no_credential", None, now).is_ok()
            })
            .await;
            return;
        }
        self.write_schedule(vm_id, |vm, now| {
            vm.get("unschedulable").is_some_and(JsValue::truthy)
                && ss::apply_clear_unschedulable(vm, by, now).is_ok()
        })
        .await;
    }
}

/// Cluster nodes for the proxy views, from the manager's repository snapshot.
pub struct ClusterNodes(pub parking_lot::RwLock<Vec<Value>>);

impl NodeList for ClusterNodes {
    fn nodes(&self) -> Vec<Value> {
        self.0.read().clone()
    }
}

/// The cluster manager's hooks into `kin-gateway`: `vmsOnNode`, `vm_records_on_node`,
/// `assertNodeEditable`, `is_leader`, and `onNodesChanged` → `syncNodeLocalEgress`.
pub struct NodeSlots {
    pub vm_store: Arc<VmStore>,
    pub role: Arc<RoleCell>,
    pub on_resync: ResyncCallback,
    /// Set once the lifecycle exists (the manager is built first).
    pub lifecycle: std::sync::OnceLock<Arc<SlotLifecycle>>,
    /// Set once the image jobs exist.
    pub images: std::sync::OnceLock<Arc<vm2_cluster::node_images::SlotImageJobs>>,
    /// Set once the proxy pool exists: `onNodesChanged` → `syncNodeLocalEgress`.
    pub local_egress: std::sync::OnceLock<Arc<LocalEgressSync>>,
}

/// `syncNodeLocalEgress()` (server.mjs:1870) at activation and on every cluster change
/// (`onNodesChanged`, :1913): the node list is read again from PG and the proxy pool gets one
/// local row per node (`ProxyService::bootstrap`, which also seeds `px-local` on an empty pool and
/// never moves a slot's binding, vm2-panel P7-4).
pub struct LocalEgressSync {
    pub store: vm2_store::Store,
    pub nodes: Arc<ClusterNodes>,
    pub proxies: std::sync::Weak<ProxyService>,
}

impl LocalEgressSync {
    pub async fn run(&self) {
        let rows = match self.store.cluster_nodes().list(false, false).await {
            Ok(rows) => rows.into_iter().map(Value::Object).collect::<Vec<_>>(),
            Err(e) => {
                tracing::warn!(error = %e, "[local-egress] node list failed; sync skipped");
                return;
            }
        };
        *self.nodes.0.write() = rows;
        let Some(proxies) = self.proxies.upgrade() else {
            return;
        };
        match proxies.bootstrap().await {
            Ok(true) => tracing::info!("[bootstrap] seeded local egress px-local"),
            Ok(false) => {}
            Err(e) => tracing::warn!(error = %e, "[local-egress] node sync failed"),
        }
    }
}

impl NodeSlots {
    fn on_node(&self, node_id: &str) -> Vec<(String, JsObject)> {
        vm2_slot::vm_file::scan_vm_records(&self.vm_store.vms_dir())
            .0
            .into_iter()
            .filter(|(_, vm)| js_str(vm, "node_id").as_deref() == Some(node_id))
            .collect()
    }
}

impl vm2_cluster::manager::ManagerHooks for NodeSlots {
    fn vms_on_node(&self, node_id: &str) -> Vec<String> {
        self.on_node(node_id)
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    }

    fn vm_records_on_node(&self, node_id: &str) -> Vec<Value> {
        self.on_node(node_id)
            .into_iter()
            .map(|(_, vm)| js_to_serde(&JsValue::Object(vm)))
            .collect()
    }

    /// `onNodesChanged: () => syncNodeLocalEgress()` (server.mjs:1913), in the background.
    fn nodes_changed(&self) {
        (self.on_resync)("cluster_nodes_changed");
        let Some(sync) = self.local_egress.get().cloned() else {
            return;
        };
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move { sync.run().await });
        }
    }

    fn is_leader(&self) -> bool {
        self.role.is_leader()
    }

    fn handover_overlap(&self) -> bool {
        self.role.is_overlap()
    }

    fn assert_node_editable(&self, node_id: &str) -> vm2_cluster::error::ClusterResult<()> {
        let slot_busy = self
            .lifecycle
            .get()
            .is_some_and(|l| self.on_node(node_id).iter().any(|(id, _)| l.exec.busy(id)));
        let building = self.images.get().is_some_and(|j| j.build_running(node_id));
        vm2_cluster::node_edit::assert_node_editable(slot_busy, building)
    }
}

/// The slot payload a node image is built from (`slotPayload(projectRoot, …)`,
/// cluster/slot-image.mjs:115): vm2-hostports `slot_payload`.
pub fn slot_payload_source(
    env: &EnvMap,
    project_root: &std::path::Path,
) -> Arc<vm2_hostports::slot_payload::SlotPayloadEnv> {
    let get = |k: &str| env.get(k).map(str::trim).unwrap_or("").to_owned();
    let pkg = crate::cp_wire::host::package_env(env, project_root);
    let wrap = vm2_kernelops::wrap::WrapFiles {
        catalog: vm2_crag::kernel_catalog::CatalogEnv {
            package: pkg.clone(),
            wrap_cli_root: get("KIN_WRAP_CLI_ROOT"),
            kernel_bin: get("KIN_KERNEL_BIN"),
        },
        native_cli_capture: false,
        now_ms: || 0,
    };
    let (env2, root2) = (env.clone(), project_root.to_path_buf());
    Arc::new(vm2_hostports::slot_payload::SlotPayloadEnv {
        project_root: project_root.to_path_buf(),
        wrap,
        package: Arc::new(vm2_crag::package::FsPackageTrust::new(pkg)),
        env: env.clone(),
        egress_bin: Arc::new(move || {
            Ok(crate::cp_wire::egress::resolve_egress_bin(
                &env2, &root2, true,
            ))
        }),
        cwd: std::env::current_dir().unwrap_or_else(|_| project_root.to_path_buf()),
    })
}

/// Preflight facts for the cluster routes (`slotImageSpec`, `slotMemory`, `allowTcg`, memory
/// pressure).
pub struct ClusterFacts {
    pub images: Arc<vm2_cluster::node_images::SlotImageJobs>,
    pub allow_tcg: bool,
    pub host_memory: Option<Arc<vm2_slotjobs::host_memory::HostMemoryPressure>>,
}

impl vm2_panel::handlers::cluster_manager::PreflightFacts for ClusterFacts {
    fn image_ref(&self, kernel: &str, runtime: &str) -> Result<String, String> {
        self.images
            .spec(kernel, runtime)
            .map(|s| s.reference)
            .map_err(|e| e.message)
    }
    fn slot_memory(&self) -> String {
        "4g".into()
    }
    fn allow_tcg(&self) -> bool {
        self.allow_tcg
    }
    fn memory_pressure(&self, node_id: &str) -> Value {
        host_memory_pressure_of(self.host_memory.as_deref(), node_id)
    }
}

/// `hostMemoryPressureOf(node.id)`: `{ level, ratio }` once the node was sampled, else null.
fn host_memory_pressure_of(
    hm: Option<&vm2_slotjobs::host_memory::HostMemoryPressure>,
    node_id: &str,
) -> Value {
    hm.and_then(|hm| hm.pressure_of(node_id)).map_or(
        Value::Null,
        |(level, ratio)| serde_json::json!({ "level": level.as_str(), "ratio": ratio }),
    )
}

/// vm2-slot's local KVM probe for the cluster's local status (`probeLocalKvm`, non-nested host
/// path: `/dev/kvm` accessible → `kvm`, else `tcg` when allowed, else unavailable).
pub fn local_kvm_probe(
    allow_tcg: bool,
) -> Arc<dyn Fn() -> vm2_cluster::local_status::BoxFut<'static, Value> + Send + Sync> {
    Arc::new(move || {
        Box::pin(async move {
            let ok = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(concat!("/dev", "/kvm"))
                .is_ok();
            if ok {
                json!({ "ok": true, "accel": "kvm", "error": null })
            } else if allow_tcg {
                json!({ "ok": true, "accel": "tcg", "error": null })
            } else {
                json!({ "ok": false, "accel": null, "error": "本机没有可用的 /dev/kvm" })
            }
        })
    })
}

/// `resolveMachineProfilePepper()`'s settings half: `settings.slot_machine_profile_pepper`
/// (64 hex, created once with `setIfAbsent`), read at boot so machine profiles stay stable across
/// restarts. `KIN_MACHINE_PROFILE_PEPPER` still wins (`EnvPepper`).
pub const MACHINE_PROFILE_PEPPER_SETTINGS_KEY: &str = "slot_machine_profile_pepper";

fn random_hex_64() -> String {
    let mut hasher = Sha256::new();
    for _ in 0..3 {
        hasher.update(uuid::Uuid::new_v4().as_bytes());
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Read or create the installation pepper (Node: `crypto.randomBytes(32).toString('hex')`).
pub async fn settings_pepper(store: &Store) -> Option<String> {
    let settings = store.settings();
    let current = settings
        .get(MACHINE_PROFILE_PEPPER_SETTINGS_KEY)
        .await
        .ok()
        .flatten();
    if let Some(Value::String(s)) = &current {
        if s.len() >= 32 {
            return Some(s.clone());
        }
    }
    let candidate = random_hex_64();
    match settings
        .set_if_absent(
            MACHINE_PROFILE_PEPPER_SETTINGS_KEY,
            &Value::String(candidate.clone()),
        )
        .await
    {
        Ok(Value::String(s)) if s.len() >= 32 => Some(s),
        Ok(_) => settings
            .set(
                MACHINE_PROFILE_PEPPER_SETTINGS_KEY,
                &Value::String(candidate.clone()),
            )
            .await
            .ok()
            .map(|_| candidate),
        Err(e) => {
            tracing::warn!(error = %e, "[slots] machine profile pepper unavailable");
            None
        }
    }
}

// ----------------------------------------------------------------------------- assembly

/// Log one recycle-bin maintenance pass (`SlotTrash::maintain`); quiet when nothing happened.
pub fn log_trash_maintenance(when: &str, m: &vm2_slot::trash::Maintenance) {
    if m.rolled_back.is_empty() && m.migrated.is_empty() && m.purged.is_empty() {
        if !m.failed.is_empty() {
            tracing::warn!(when, failed = ?m.failed, "[slots] recycle bin maintenance");
        }
        return;
    }
    tracing::info!(
        when,
        rolled_back = ?m.rolled_back,
        migrated = ?m.migrated,
        purged = ?m.purged,
        failed = ?m.failed,
        "[slots] recycle bin maintenance"
    );
}

/// SLOTDEL: release exit rows still listing binned slots that have no record left.
pub async fn release_exits_of_binned_slots(trash: &SlotTrash, proxies: &ProxyService) {
    let gone = trash.deleted_ids_without_record();
    if gone.is_empty() {
        return;
    }
    let mut ctl = proxies.write_pool().await;
    for id in &gone {
        ctl.pool.pool.unbind_vm(id);
    }
    if !ctl.rows_changed() {
        return;
    }
    tracing::warn!(ids = ?gone, "[slots] exit rows still listed deleted slots; released");
    if let Err(e) = proxies
        .persistence
        .save(ctl.pool.rows(), &ctl.pool.config)
        .await
    {
        tracing::warn!(error = %e, "[exit] proxy pool save failed");
    }
}

/// Inputs of [`assemble`].
pub struct SlotAssembleInputs<'a> {
    pub env: &'a EnvMap,
    pub project_root: PathBuf,
    pub data_dir: PathBuf,
    pub store: &'a Store,
    pub lifecycle_flusher: vm2_store::flushers::LifecycleFlusher,
    /// The gateway's request costs on their way to the lifecycle rows.
    pub costs: Arc<gateway_store::GatewayObservabilityStore>,
    pub sched: Arc<SchedulerEngine>,
    pub role: Arc<RoleCell>,
    pub on_resync: ResyncCallback,
    pub leader: bool,
}

fn pg_mirror(store: &Store, root: String, clock: Arc<dyn SlotClock>) -> PgVmMirror {
    let pool = store.db().pool(vm2_store::pool::PoolRole::Write).clone();
    let store = store.clone();
    PgVmMirror::new(
        pool,
        root,
        clock,
        None,
        Arc::new(move |id| {
            let store = store.clone();
            Box::pin(async move {
                let change = store.vms().remove(&id).await.map_err(|e| e.to_string())?;
                change.publish(store.cache().as_ref());
                Ok(())
            })
        }),
    )
}

/// Build the slot control plane (see module docs). `leader` runs the startup reconcile.
pub async fn assemble(i: SlotAssembleInputs<'_>) -> Result<SlotPlane, String> {
    let env = i.env;
    let project_root = i.project_root;
    let data_dir = i.data_dir;
    let store = i.store;
    let leader = i.leader;
    let root = project_root.to_string_lossy().into_owned();
    let clock: Arc<dyn SlotClock> = Arc::new(SlotSystemClock);
    // A deleted slot's pinned custom spec / database copy goes into its bin entry (Codex P1-6).
    let trash = Arc::new(
        SlotTrash::new(root.clone(), clock.clone()).with_pinned_specs(
            vm2_slot::identity::custom_spec::computer_specs_root(&root, &slot_env(env)),
        ),
    );
    let mirror = Arc::new(pg_mirror(store, root.clone(), clock.clone()));
    // H11: Node's `initVmDbSync` → `setVmWriteHook` (vm-db-sync.mjs:544-548): every slot-record
    // write is queued for the PG `vms` row, each flush ends with `notifyDbTablesMutated(['vms'])`
    // (the store's cache routing). Installed on the plane's store and as the process hook (stores
    // built ad hoc, the S2b identity writers). The hook only queues; it never touches vm.json.
    let cache = store.cache().clone();
    let write_hook = mirror.start_write_through(Some(Arc::new(move |tables: &[&str]| {
        cache.on_tables_mutated(tables)
    })));
    vm2_slot::vm_file::set_process_write_hook(Some(write_hook.clone()));
    let vm_store = Arc::new(VmStore::new(root.clone(), clock.clone()).with_write_hook(write_hook));
    let reconcile = if leader {
        log_trash_maintenance("startup", &trash.maintain());
        match mirror.reconcile_startup(&vm_store).await {
            Ok(r) => {
                tracing::info!(
                    upserted = r.upserted,
                    rebuilt = r.rebuilt,
                    failures = r.failures,
                    still_pending = r.still_pending.len(),
                    "[slots] startup reconcile (pending deletes skipped)"
                );
                Some(r)
            }
            Err(e) => {
                return Err(format!("kin-gateway: slot startup reconcile failed: {e}"));
            }
        }
    } else {
        None
    };
    let public_ip = vm2_slot::docker_engine::public_ip(env.get("PUBLIC_HOST")).to_owned();
    let socket = env
        .get("VM2D_DOCKER_SOCKET")
        .filter(|v| !v.is_empty())
        .unwrap_or(vm2_slot::docker_engine::DOCKER_SOCKET_PATH)
        .to_owned();
    let engine = Arc::new(Engine::unix(std::path::Path::new(&socket), &public_ip));

    // Cluster manager (S10): links attach at activation (`start` + `restore_slot_relays`).
    let socket_dir = env
        .get("VM2API_CLUSTER_SOCKET_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| data_dir.join("cluster"));
    let node_hooks = Arc::new(NodeSlots {
        vm_store: vm_store.clone(),
        role: i.role,
        on_resync: i.on_resync.clone(),
        lifecycle: std::sync::OnceLock::new(),
        images: std::sync::OnceLock::new(),
        local_egress: std::sync::OnceLock::new(),
    });
    let cluster = vm2_cluster::manager::ClusterManager::new(
        Arc::new(vm2_cluster::store_repo::StoreRepo::new(store.clone())),
        vm2_cluster::manager::ManagerConfig {
            socket_dir,
            public_ip: public_ip.clone(),
        },
        node_hooks.clone(),
    );
    cluster.set_leader(leader);
    let images = vm2_cluster::node_images::SlotImageJobs::new(
        slot_payload_source(env, &project_root),
        Arc::new(vm2_cluster::node_images::ManagerImageHost(cluster.clone())),
        slot_env(env),
    );
    let _ = node_hooks.images.set(images.clone());
    let allow_tcg = env.get("KIN_KVM_ALLOW_TCG") == Some("1");
    let local_status = vm2_cluster::local_status::LocalStatus::new(
        cluster.clone(),
        Arc::new(vm2_cluster::local_status::SystemLocalHost {
            listen_host: Value::from(env.get("HOST").unwrap_or("0.0.0.0")),
            listen_port: env
                .get("PORT")
                .and_then(|p| p.parse::<u64>().ok())
                .map_or(Value::Null, Value::from),
            container_name: env
                .get("VM2API_CONTAINER_NAME")
                .filter(|v| !v.is_empty())
                .map(str::to_owned),
            data_dir: env
                .get("KIN_DATA_DIR")
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| root.clone()),
            kvm: local_kvm_probe(allow_tcg),
        }),
    );
    let node_rows: Vec<Value> = match store.cluster_nodes().list(false, false).await {
        Ok(rows) => rows.into_iter().map(Value::Object).collect(),
        Err(e) => {
            tracing::warn!(error = %e, "[slots] cluster node list failed");
            Vec::new()
        }
    };

    // The one exit controller: proxy rows from PG, slot records from vms/.
    let (rows, cfg) = PgProxyPersistence::load(store)
        .await
        .map_err(|e| format!("kin-gateway: proxy pool load failed: {e}"))?;
    let mut pool = ProxyPool::load(&rows, cfg.as_ref(), clock.now_ms());
    pool.pool.vm_platform_of = slot_platform_of(vm_store.clone());
    let persistence = Arc::new(PgProxyPersistence::new(
        store.clone(),
        pool.rows(),
        &pool.config,
    ));
    let now_clock = clock.clone();
    let shared = SharedSlots::new(
        Box::new(FileSlots {
            store: vm_store.clone(),
        }),
        Arc::new(move || now_clock.now_ms()),
    );
    let egress_runner = Arc::new(HostEgress {
        mock: env.get("KIN_CRS_MOCK") == Some("1"),
        project_root: project_root.clone(),
        ..Default::default()
    });
    let probe_net = Arc::new(vm2_proxyprobe::wiring::LateNet::default());
    let cluster_nodes = Arc::new(ClusterNodes(parking_lot::RwLock::new(node_rows)));
    let proxies = Arc::new(ProxyService::new(
        pool,
        shared,
        persistence,
        egress_runner.clone(),
        probe_net.clone(),
        cluster_nodes.clone(),
    ));
    if leader {
        release_exits_of_binned_slots(&trash, &proxies).await;
    }
    let local_egress = Arc::new(LocalEgressSync {
        store: store.clone(),
        nodes: cluster_nodes,
        proxies: Arc::downgrade(&proxies),
    });
    let _ = node_hooks.local_egress.set(local_egress.clone());

    // S2b slot identity.
    let senv = slot_env(env);
    let pepper = settings_pepper(store).await.unwrap_or_default();
    let identity = Arc::new(vm2_slot::identity::source::SlotIdentity::new(
        root.clone(),
        Arc::new(vm2_slot::identity::computer::KinComputer::from_env(
            &senv, &root,
        )),
        Arc::new(vm2_slot::machine_spec::SystemRandom),
        senv.clone(),
        Arc::new(vm2_slot::identity::source::EnvPepper {
            env: senv.clone(),
            fallback: Arc::new(vm2_slot::identity::source::FixedPepper(pepper)),
        }),
        clock.clone(),
    ));
    let tracker = Arc::new(
        vm2_oauth::lifecycle::LifecycleTracker::new()
            .with_cold_lookup(stored_lifecycle(store.clone())),
    );
    let owner_changes = Arc::new(super::owner_change::OwnerChanges {
        store: store.clone(),
        tracker: tracker.clone(),
        flusher: FlusherLifecycleStore(i.lifecycle_flusher),
        costs: i.costs,
    });
    let on_owner = owner_changes.clone();
    vm_store.on_owner_change(Box::new(move |before, after| {
        on_owner.vm_changed(before, after)
    }));
    let holds = Arc::new(Holds::default());
    let runtime = Arc::new(crate::cp_wire::slotexec::EngineSlotRuntime {
        probe: std::sync::OnceLock::new(),
        engine: engine.clone(),
        identity: identity.clone(),
        project_root: project_root.clone(),
        sched: i.sched.clone(),
        env: slot_env(env),
        host: std::sync::OnceLock::new(),
        local: std::sync::OnceLock::new(),
        node: std::sync::OnceLock::new(),
        refresh: std::sync::OnceLock::new(),
        idle_reload: std::sync::OnceLock::new(),
    });
    let panel_port = Arc::new(HostPanelPort::default());
    let _ = panel_port.on_active_cleared.set(i.on_resync.clone());
    let watchdog_port = Arc::new(HoldsWatchdog::new(holds.clone()));
    let lifecycle = SlotLifecycle::new(Deps {
        project_root: root.clone(),
        store: vm_store.clone(),
        trash: trash.clone(),
        runtime: runtime.clone(),
        exit: Arc::new(ProxyExit {
            svc: proxies.clone(),
            allow_platform_fallback: env.get("KIN_PROXY_PLATFORM_FALLBACK") == Some("1"),
        }),
        mirror: mirror.clone(),
        events: Arc::new(TrackerSink(tracker.clone())),
        scheduler: Arc::new(EngineSchedulerPort {
            engine: i.sched,
            on_resync: i.on_resync.clone(),
            release_slot: super::p6r::registry_release(store.clone()),
        }),
        watchdog: watchdog_port.clone(),
        credentials: Arc::new(FileCredentials {
            project_root: project_root.clone(),
        }),
        panel: panel_port.clone(),
        identity: identity.clone(),
        clock: clock.clone(),
        env: slot_env(env),
        recover_settle_ms: 1_500,
        cluster: Some(Arc::new(vm2_cluster::node_migration::ManagerClusterPort(
            cluster.clone(),
        ))),
    });

    // RFPUB + H11: mirror the refreshed credential metadata to vm.json (triggering PG write-through)
    // and then delegate projection to HostCredentialsService::refresh_publisher() attached in
    // control_plane.rs Step 6a (preserving local UDS, cluster-node SSH 2x retry, and custom-KVM).
    let refresh_publisher: Arc<std::sync::OnceLock<Arc<dyn vm2_oauth::worker::RefreshPublisher>>> =
        Arc::new(std::sync::OnceLock::new());
    let mut executor = vm2_oauth::worker::WorkerExecutor::new(&project_root);
    executor.publisher = Arc::new(crate::cp_wire::console::MirroringRefreshPublisher {
        on_resync: i.on_resync,
        vm_store: vm_store.clone(),
        mirror: crate::cp_wire::console::RefreshMirror {
            lifecycle: tracker.clone(),
            machine_profile: Some(crate::cp_wire::console::machine_profile_hook(
                identity.clone(),
            )),
        },
        delegate: refresh_publisher.clone(),
    });
    let refresh = Arc::new(vm2_oauth::refresh::RefreshCoordinator::new(
        &project_root,
        Arc::new(executor),
    ));
    let _ = runtime.refresh.set(refresh.clone());
    let _ = node_hooks.lifecycle.set(lifecycle.clone());
    let node_egress = match super::refresh_record::NodeEgress::start(
        &cluster,
        env.get("KIN_NODE_EGRESS_SOCKS_MAX_CONNECTIONS"),
    )
    .await
    {
        Ok(egress) => Some(egress),
        Err(e) => {
            tracing::warn!(error = %e, "[slots] node credential SOCKS unavailable");
            None
        }
    };
    Ok(SlotPlane {
        project_root,
        vm_store,
        trash,
        mirror,
        engine,
        proxies,
        lifecycle,
        cluster,
        _node_egress: node_egress,
        images,
        local_status,
        allow_tcg,
        holds,
        tracker,
        owner_changes,
        refresh,
        identity,
        reconcile,
        runtime,
        panel_port,
        egress_runner,
        probe_net,
        probe: std::sync::OnceLock::new(),
        kernel_watch: std::sync::OnceLock::new(),
        watchdog_port,
        local_egress,
        refresh_publisher,
    })
}

/// The slot layer's environment ([`vm2_slot::env::SLOT_ENV_KEYS`]) from the process snapshot.
pub fn slot_env(env: &EnvMap) -> vm2_slot::env::SlotEnv {
    let mut out = vm2_slot::env::SlotEnv::empty();
    for k in [
        "KIN_COMPUTER_BIN",
        "KIN_KERNEL_BIN",
        "KIN_WRAP_CLI_ROOT",
        "PUBLIC_HOST",
        "VM2API_CONTAINER_NAME",
    ] {
        if let Some(v) = env.get(k) {
            out = out.with(k, v);
        }
    }
    for k in vm2_slot::env::SLOT_ENV_KEYS {
        if let Some(v) = env.get(k) {
            out = out.with(k, v);
        }
    }
    out
}

/// The platform of a slot record: every bind path applies the per-proxy limit of that platform.
fn slot_platform_of(vm_store: Arc<VmStore>) -> vm2_slot::exit::VmPlatformOf {
    Box::new(move |id| {
        let vm = vm_store.read(id).ok().flatten()?;
        Some(vm2_slot::exit_control::slot_bind_platform(&vm))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pg_mirror_delete_and_retry_clear_slot_state_before_id_reuse() {
        use vm2_slot::lifecycle::VmPgMirror;
        let Some(url) = gateway_store::test_pg_url() else {
            return;
        };
        let schema = format!("mirror_{}", uuid::Uuid::new_v4().simple());
        let root = std::env::temp_dir().join(&schema);
        let admin = gateway_store::build_pg_pool(&url, 1).unwrap();
        let admin = admin.get().await.unwrap();
        admin
            .batch_execute(&format!("CREATE SCHEMA {schema}"))
            .await
            .unwrap();
        let sep = if url.contains('?') { '&' } else { '?' };
        let url = format!("{url}{sep}options=-csearch_path%3D{schema}");
        vm2_store::migrations::apply_migrations(
            &gateway_store::StoreConfig {
                database_url: Some(url.clone()),
                ..Default::default()
            },
            &vm2_store::migrations::MigrateOptions {
                source: vm2_store::migrations::MigrationSource::Embedded,
                lock_scope: vm2_store::migrations::LockScope::Schema,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let pool = gateway_store::build_pg_pool(&url, 2).unwrap();
        let store = Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        let mirror = pg_mirror(
            &store,
            root.to_string_lossy().into_owned(),
            Arc::new(SlotSystemClock),
        );
        let db = pool.get().await.unwrap();
        db.batch_execute("INSERT INTO vm_pools(id,name,created_at,updated_at) VALUES ('p','p','now','now');
            INSERT INTO scheduler_pools(id,slug,name,config_version,created_at,updated_at) VALUES ('p','p','p',1,'now','now');").await.unwrap();
        for version in 2..=3 {
            db.batch_execute("INSERT INTO vms(id,vm_json) VALUES ('v','{}');
                INSERT INTO vm_pool_members(pool_id,vm_id,created_at) VALUES ('p','v','now');
                INSERT INTO account_runtime(account_id,vm_id,updated_at) VALUES ('a','v','now');
                INSERT INTO sticky_sessions(key,vm_id) VALUES ('k','v');
                INSERT INTO scheduler_pool_members(pool_id,node_type,node_id,created_at,updated_at) VALUES ('p','codex_vm','v','now','now');
                INSERT INTO scheduler_node_penalties(node_type,node_id,reason,cooldown_until_ms,updated_at) VALUES ('codex_vm','v','quota',10,'now');
                INSERT INTO scheduler_sticky_bindings(scope_kind,pool_id,model_family,identity_id,node_type,node_id,bound_at_ms,last_seen_ms,expires_at_ms) VALUES ('machine','p','m','i','codex_vm','v',1,1,10);
                INSERT INTO plugin_slot_states(plugin_id,vm_id,status,consecutive_degraded,restricted,restricted_reason,updated_at) VALUES ('openai-degraded','v','degraded',3,TRUE,'openai_degraded','now');
                INSERT INTO codex_slot_runtime(vm_id,updated_at) VALUES ('v','now');").await.unwrap();
            if version == 2 {
                mirror.delete("v").await.unwrap();
            } else {
                db.batch_execute("ALTER TABLE sticky_sessions RENAME TO unavailable")
                    .await
                    .unwrap();
                assert!(mirror.delete("v").await.is_err());
                assert_eq!(mirror.pending_deletes(), ["v"]);
                assert!(
                    db.query_opt("SELECT 1 FROM codex_slot_runtime WHERE vm_id='v'", &[])
                        .await
                        .unwrap()
                        .is_some()
                );
                assert!(
                    db.query_opt("SELECT 1 FROM plugin_slot_states WHERE vm_id='v'", &[])
                        .await
                        .unwrap()
                        .is_some()
                );
                db.batch_execute("ALTER TABLE unavailable RENAME TO sticky_sessions")
                    .await
                    .unwrap();
                assert!(mirror.retry_pending().await.is_empty());
            }
            assert!(
                store
                    .vms()
                    .list_d1_child_refs()
                    .await
                    .unwrap()
                    .iter()
                    .all(|(_, id, _)| id != "v")
            );
            assert!(
                db.query_opt(
                    "SELECT 1 FROM vms WHERE id='v' \
                     UNION SELECT 1 FROM plugin_slot_states WHERE vm_id='v' \
                     UNION SELECT 1 FROM codex_slot_runtime WHERE vm_id='v'",
                    &[],
                )
                .await
                .unwrap()
                .is_none()
            );
            let row = db
                .query_one(
                    "SELECT config_version::int FROM scheduler_pools WHERE id='p'",
                    &[],
                )
                .await
                .unwrap();
            assert_eq!(row.get::<_, i32>(0), version);
        }
        // Orphan reconciliation (`list_d1_child_refs` + `remove_orphan_child_rows`) also clears
        // leftover `plugin_slot_states` when `vms` has no row for the deleted slot id.
        db.batch_execute(
            "INSERT INTO plugin_slot_states(plugin_id,vm_id,status,consecutive_degraded,restricted,restricted_reason,updated_at) \
             VALUES ('openai-degraded','v-orphan','degraded',3,TRUE,'openai_degraded','now');",
        )
        .await
        .unwrap();
        assert!(
            store
                .vms()
                .list_d1_child_refs()
                .await
                .unwrap()
                .iter()
                .any(|(tbl, id, _)| tbl == "plugin_slot_states" && id == "v-orphan")
        );
        let removed = store
            .vms()
            .remove_orphan_child_rows("v-orphan")
            .await
            .unwrap();
        assert_eq!(*removed.value(), 1);
        assert!(
            db.query_opt(
                "SELECT 1 FROM plugin_slot_states WHERE vm_id='v-orphan'",
                &[],
            )
            .await
            .unwrap()
            .is_none()
        );
        db.batch_execute("DROP TABLE codex_slot_runtime")
            .await
            .unwrap();
        mirror.delete("v").await.unwrap();
        admin
            .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
            .await
            .unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    /// `GET /api/panel/cluster/nodes` field parity: Node's `_view` carries
    /// `memory_pressure: hostMemoryPressureOf(node.id)` = `{ level, ratio }` of a sampled node
    /// (null before the first sample); Rust always answered null.
    #[test]
    fn cluster_node_memory_pressure_reports_the_sampled_level_and_ratio() {
        use vm2_slot::jscompat_local::json::JsValue;
        struct NoNodes;
        impl vm2_slotjobs::world::NodeHooks for NoNodes {}
        let routing: Arc<JsValue> = Arc::new(vm2_slot::json_bridge::from_serde(&json!({
            "host_memory_pressure": { "enabled": true }
        })));
        let hm = vm2_slotjobs::host_memory::HostMemoryPressure::new(
            Arc::new(move || routing.clone()),
            Arc::new(|| None),
            Arc::new(NoNodes),
            Arc::new(|| 1_800_000_000_000),
        );
        let cfg = hm.config();
        hm.sample("node-a", 100.0, 5.0, 1_800_000_000_000, &cfg);
        assert_eq!(
            host_memory_pressure_of(Some(&hm), "node-a"),
            json!({ "level": "critical", "ratio": 0.05 })
        );
        assert_eq!(
            host_memory_pressure_of(Some(&hm), "node-unsampled"),
            Value::Null
        );
        assert_eq!(host_memory_pressure_of(None, "node-a"), Value::Null);
    }

    #[test]
    fn file_credentials_checks_codex_credentials_and_flags() {
        let dir = std::env::temp_dir().join(format!(
            "kin-slots-filecred-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.as_path();
        let fc = FileCredentials {
            project_root: root.to_path_buf(),
        };

        let codex_empty = vm2_slot::json_bridge::from_serde(&json!({
            "id": "vm-cx-boot",
            "codex_kernel": true,
            "claude": { "refresh_error": "credential_required" },
        }));
        let JsValue::Object(codex_empty_obj) = codex_empty else {
            unreachable!();
        };
        assert!(!fc.has_schedulable_credential(&codex_empty_obj));

        // Codex credential in codex-credentials.json -> true (no .claude/credentials.json needed)
        crate::cp_routes::vm_codex::write_codex_accounts(
            root,
            "vm-cx-boot",
            &[json!({ "id": "a1", "access_token": "tok" })],
        )
        .unwrap();
        assert!(fc.has_schedulable_credential(&codex_empty_obj));

        // Codex vm.codex.has_refresh = true -> true even without file
        let codex_flag = vm2_slot::json_bridge::from_serde(&json!({
            "id": "vm-cx-flag",
            "platform": "openai",
            "codex": { "has_refresh": true },
        }));
        let JsValue::Object(codex_flag_obj) = codex_flag else {
            unreachable!();
        };
        assert!(fc.has_schedulable_credential(&codex_flag_obj));

        // Claude slot still checks cli-home/.claude/credentials.json
        let claude = vm2_slot::json_bridge::from_serde(&json!({ "id": "vm-cl-boot" }));
        let JsValue::Object(claude_obj) = claude else {
            unreachable!();
        };
        assert!(!fc.has_schedulable_credential(&claude_obj));
        let claude_dir = root.join("vms/vm-cl-boot/cli-home/.claude");
        std::fs::create_dir_all(&claude_dir).unwrap();
        std::fs::write(
            claude_dir.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"tok"}}"#,
        )
        .unwrap();
        assert!(fc.has_schedulable_credential(&claude_obj));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn node_slots_forwards_role_overlap_and_leader_state() {
        use vm2_cluster::manager::ManagerHooks;
        use vm2_core::role::Role as Vm2Role;

        let dir = std::env::temp_dir().join(format!(
            "kin-slots-overlap-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let role = Arc::new(RoleCell::new(Vm2Role::Standby));
        let hooks = NodeSlots {
            vm_store: Arc::new(VmStore::new(
                dir.to_string_lossy().into_owned(),
                Arc::new(SlotSystemClock),
            )),
            role: Arc::clone(&role),
            on_resync: Arc::new(|_| {}),
            lifecycle: std::sync::OnceLock::new(),
            images: std::sync::OnceLock::new(),
            local_egress: std::sync::OnceLock::new(),
        };

        assert!(!hooks.is_leader());
        assert!(!hooks.handover_overlap());

        // SIGUSR2 enters overlap before promoting to Leader.
        role.set_overlap(true);
        role.set_role(Vm2Role::Leader);
        assert!(hooks.is_leader());
        assert!(hooks.handover_overlap());

        // SIGHUP clears overlap once old peer has exited.
        role.set_overlap(false);
        assert!(hooks.is_leader());
        assert!(!hooks.handover_overlap());

        let _ = std::fs::remove_dir_all(&dir);
    }

    use vm2_hostports::egress::replace::Program;
    use vm2_panel::handlers::proxies::{ProxyNet, ProxyPersistence};

    const GO: &[u8] = b"Go buildinf:";

    /// Exit executor during whose first forwarding check an operator changes the proxy.
    struct EditingExec {
        proxies: Arc<ProxyService>,
        disable: bool,
        /// `ensure_proxy` keeps the container, as when its label already names the new program.
        reused: bool,
        running: parking_lot::Mutex<Program>,
        rebuilt: parking_lot::Mutex<Vec<String>>,
    }

    impl vm2_hostports::egress::VmEgress for EditingExec {
        fn wanted_program(&self) -> Result<Program, String> {
            Ok(Program::of(b"new"))
        }
        fn running_program<'a>(
            &'a self,
            _id: &'a str,
        ) -> vm2_hostports::BoxFut<'a, Result<Option<Program>, String>> {
            let running = self.running.lock().clone();
            Box::pin(async move { Ok(Some(running)) })
        }
        fn restart_helper<'a>(
            &'a self,
            _id: &'a str,
        ) -> vm2_hostports::BoxFut<'a, Result<(), String>> {
            *self.running.lock() = Program::of(b"new");
            Box::pin(async { Ok(()) })
        }
        fn forwards<'a>(&'a self, id: &'a str) -> vm2_hostports::BoxFut<'a, Result<(), String>> {
            Box::pin(async move {
                if self.rebuilt.lock().is_empty() {
                    let mut ctl = self.proxies.ctl.lock().await;
                    if self.disable {
                        ctl.pool.set_enabled(id, false).unwrap();
                    } else {
                        let patch = JsObject::new().with("host", "10.0.0.2");
                        ctl.pool.update(id, &patch).unwrap();
                    }
                }
                Ok(())
            })
        }
        fn ensure_proxy<'a>(
            &'a self,
            proxy: &'a JsValue,
            _cfg: Option<&'a JsObject>,
        ) -> vm2_hostports::BoxFut<'a, Result<Value, String>> {
            let host = proxy.get("host").map(JsValue::to_js_string);
            self.rebuilt.lock().push(host.unwrap_or_default());
            if !self.reused {
                *self.running.lock() = Program::of(b"new");
            }
            Box::pin(async { Ok(json!({ "ok": true })) })
        }
        fn ensure_for_vm<'a>(
            &'a self,
            _vm: &'a Value,
            _cfg: Option<&'a JsObject>,
        ) -> vm2_hostports::BoxFut<'a, Value> {
            unreachable!()
        }
        fn stop_proxy<'a>(
            &'a self,
            _id: &'a str,
            _cfg: Option<&'a JsObject>,
        ) -> vm2_hostports::BoxFut<'a, ()> {
            unreachable!()
        }
        fn network<'a>(
            &'a self,
            _name: &'a str,
        ) -> vm2_hostports::BoxFut<'a, Result<Option<vm2_slot::egress::NetworkView>, String>>
        {
            unreachable!()
        }
        fn container_follows<'a>(
            &'a self,
            _vm: &'a str,
            _proxy: &'a str,
        ) -> vm2_hostports::BoxFut<'a, Value> {
            unreachable!()
        }
        fn set_proxy_egress_enabled<'a>(
            &'a self,
            _proxy: &'a JsValue,
            _on: bool,
            _cfg: Option<&'a JsObject>,
        ) -> vm2_hostports::BoxFut<'a, Value> {
            unreachable!()
        }
        fn shared_routes(&self, _node: &str) -> usize {
            unreachable!()
        }
        fn helper_status<'a>(
            &'a self,
            _id: &'a str,
        ) -> vm2_hostports::BoxFut<'a, vm2_hostports::egress::HelperStatus> {
            unreachable!()
        }
        fn repair_proxy<'a>(
            &'a self,
            _proxy: &'a JsValue,
            _should_start: &'a (dyn Fn() -> bool + Send + Sync),
            _cfg: Option<&'a JsObject>,
        ) -> vm2_hostports::BoxFut<'a, Result<Value, String>> {
            unreachable!()
        }
    }

    struct NoPersistence;
    #[async_trait::async_trait]
    impl ProxyPersistence for NoPersistence {
        async fn save(&self, _rows: &[JsObject], _config: &JsObject) -> Result<(), String> {
            Ok(())
        }
    }

    struct NoNet;
    #[async_trait::async_trait]
    impl ProxyNet for NoNet {
        async fn probe(&self, _svc: &ProxyService, _id: &str) -> Value {
            unreachable!()
        }
        async fn probe_all(&self, _svc: &ProxyService) -> Value {
            unreachable!()
        }
        async fn anthropic(&self, _svc: &ProxyService, _id: &str) -> Value {
            unreachable!()
        }
        async fn geo(&self, _svc: &ProxyService, _id: &str, _force: bool) -> Value {
            unreachable!()
        }
        async fn geo_all(&self, _svc: &ProxyService, _enabled: bool, _force: bool) -> Value {
            unreachable!()
        }
    }

    struct NoClusterNodes;
    impl NodeList for NoClusterNodes {
        fn nodes(&self) -> Vec<Value> {
            Vec::new()
        }
    }

    async fn switch_while_editing(
        disable: bool,
        running: &[u8],
        reused: bool,
    ) -> (Value, Vec<String>) {
        let row = JsObject::new()
            .with("id", "px-1")
            .with("host", "10.0.0.1")
            .with("port", 1080.0)
            .with("enabled", true);
        let runner = Arc::new(HostEgress::default());
        let proxies = Arc::new(ProxyService::new(
            ProxyPool::load(&[row], None, 1_700_000_000_000),
            SharedSlots::new(
                Box::new(vm2_slot::exit_control::MemSlots::default()),
                Arc::new(|| 1_700_000_000_000),
            ),
            Arc::new(NoPersistence),
            runner.clone(),
            Arc::new(NoNet),
            Arc::new(NoClusterNodes),
        ));
        let exec = Arc::new(EditingExec {
            proxies: proxies.clone(),
            disable,
            reused,
            running: parking_lot::Mutex::new(Program::of(running)),
            rebuilt: parking_lot::Mutex::default(),
        });
        let _ = runner.exec.set(exec.clone());
        let _ = runner.proxies.set(Arc::downgrade(&proxies));
        let report = runner.refresh_helpers().await;
        let rebuilt = exec.rebuilt.lock().clone();
        (report, rebuilt)
    }

    #[tokio::test]
    async fn a_proxy_changed_during_the_check_is_rebuilt_from_its_current_row() {
        let (report, rebuilt) = switch_while_editing(false, GO, false).await;
        assert_eq!(rebuilt, ["10.0.0.2"], "{report}");

        let (report, rebuilt) = switch_while_editing(true, GO, false).await;
        assert!(rebuilt.is_empty(), "{report}");
        assert_eq!(report["ok"], true, "{report}");
        assert_eq!(report["items"][0]["result"], "skipped", "{report}");
    }

    #[tokio::test]
    async fn a_container_kept_by_its_label_is_restarted_onto_the_current_program() {
        let (report, _) = switch_while_editing(false, b"old", true).await;
        assert_eq!(report["ok"], true, "{report}");
        assert_eq!(report["items"][0]["result"], "replaced", "{report}");
    }
}
