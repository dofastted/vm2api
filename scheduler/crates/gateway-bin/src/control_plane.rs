//! Native Rust control-plane assembly (`vm2-panel`, `vm2-gemini-admin`, `vm2-catalog`,
//! `vm2-cluster`, `vm2-hostports`, `vm2-kernelops`, `vm2-jobs`, `vm2-slotjobs`, `vm2-jobports`,
//! `vm2-monitors`, `vm2-notify`, `vm2-proxyprobe`, `vm2-oauth`, `vm2-slot`, `vm2-store`) mounted
//! inside `kin-gateway` behind `RouteOwnership` and blue-green `HandoverCoordinator`.
//!
//! Architectural invariants:
//! - Instantiated **only** when `route_ownership.any_control_plane_rust()` is `true` (default
//!   deployments keep 0 control-plane overhead and 100% unchanged behavior).
//! - Shares the **single `Arc<SchedulerEngine>`**, the **single `GatewayStore` PostgreSQL pool**
//!   via `vm2_store::Store::from_gateway(&wired.store)`, and the **single `Vm2RiskEngine`**
//!   (`RiskWriter` + `RiskIndex`).
//! - Strictly Leader-gated via `HandoverCoordinator` + `vm2_core::role::RoleCell`:
//!   - Standby rejects control-plane requests (`503 controller_standby`), runs 0 side-effect jobs,
//!     and binds 0 cluster relay sockets.
//!   - `SIGUSR1` demotion flips panel lifecycle to `Draining`, cancels Leader jobs, demotes
//!     cluster relays, and closes all active panel SSE streams and terminal WebSockets (`1001`).
//!   - `SIGUSR2` promotion promotes `RoleCell`, panel lifecycle, cluster relays (`promote_to_leader`),
//!     and triggers an immediate topology resync.

use crate::codex_cooldown_revalidation::CodexCooldownRevalidator;
use crate::codex_supervisor::{CodexKernelSupervisor, spawn_startup_shared_reconcile};
use crate::config::GatewayConfig;
use crate::cp_routes::CpRoutesState;
use crate::cp_routes::codex_cred_runtime::{
    GatewaySlotCredRuntime, GatewaySlotPatchRuntime, GptPolicyCache,
};
use crate::cp_routes::integration_v1::IntegrationRuntime;
use crate::cp_routes::jev_ops::{GatewayJevModelLister, GatewayJevRuntime};
use crate::cp_routes::other_routes::WebDistServer;
use crate::cp_wire::notify::{ProcessNotify, ProcessPorts};
use crate::handover::{GatewayRole, HandoverCoordinator};
use crate::proxy::GatewayRuntimeMeta;
use crate::wiring::WiredGatewayRuntime;
use async_trait::async_trait;
use axum::Router;
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use compact_str::CompactString;
use reqwest::Client as ReqwestClient;
use scheduler_core::SchedulerEngine;
use scheduler_proto::{AcquireRequest, NodeKey, UnrestRequest};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;
use tower::ServiceExt as _;
use tracing::{info, warn};
use vm2_catalog::{PolicySettings, PolicyStore};
use vm2_cluster::manager::{ClusterManager, ManagerConfig, ManagerHooks};
use vm2_cluster::store_repo::StoreRepo;
use vm2_core::role::{Role as Vm2Role, RoleCell};
use vm2_gemini_admin::axum_routes as gemini_axum_routes;
use vm2_gemini_admin::collab::{NoScheduler, SchedulerView as GeminiSchedulerView};
use vm2_gemini_admin::gemini_host::host::HostClient;
use vm2_gemini_admin::gemini_host::maintenance::MaintenanceClient;
use vm2_gemini_admin::panel::{GeminiPanel, GeminiPanelDeps};
use vm2_gemini_admin::request::PanelRequest;
use vm2_gemini_admin::terminal::TerminalBridge;
use vm2_gemini_admin::terminal_ws::{GeminiTerminalWs, PanelTerminalTickets};
use vm2_hostports::credentials::HostCredentialsService;
use vm2_hostports::p6::P6Host;
use vm2_hostports::settings::{PgSettingsKv, SettingsKv};
use vm2_hostports::stores::{
    AFO_BACKEND_MODE_KEY, AFO_SUPPLIER_TAGS_KEY, AfoBackendModeStore, GeminiSupplierTags,
    SupplierTagStore,
};
use vm2_jobs::{JobOutcome, JobRunner, JobSpec, job};
use vm2_notify::monitor::Monitor as NotifyMonitor;
use vm2_notify::noise::PgAudit;
use vm2_panel::handlers::proxies::{
    EgressRunner, NodeList, PgProxyPersistence, ProxyService, SharedSlots,
};
use vm2_panel::handlers::slots::cache::ListCache;
use vm2_panel::handlers::slots::detail::DetailFacts;
use vm2_panel::handlers::slots::list::{SlotDataSource, SlotsService};
use vm2_panel::handlers::slots::ops::{Answer as OpsAnswer, OpsError, SlotOpsRuntime};
use vm2_panel::handlers::slots::sched::SlotSchedRuntime;
use vm2_panel::handlers::slots::view::ListInputs;
use vm2_panel::lifecycle::HandoverRole;
use vm2_panel::mutation::MutationPlan;
use vm2_panel::notify::NotifyService;
use vm2_panel::p5::P5Deps;
use vm2_panel::p7::{NoGemini, P7Deps, SchedulerHooks, SlotViews};
use vm2_panel::p10::{
    LegacySlots, ModelCatalog, P10Deps, Platform, PoolLive, SchedulerControl, SchedulerFailure,
};
use vm2_panel::routing::{RoutingHooks, RoutingRuntime};
use vm2_panel::services::{MutationObserver, PanelData, SlotDirectory};
use vm2_panel::store::{PgSessions, PgSettings, PgUsers};
use vm2_panel::streams::{SchedulerEvent as PanelSchedulerEvent, SchedulerEventHub};
use vm2_panel::usage::UsageDeps;
use vm2_panel::{Env as PanelEnv, PanelConfig, PanelState, PanelStateBuilder};
use vm2_proxyprobe::anthropic::Target as AnthropicProbeTarget;
use vm2_proxyprobe::geo::{GeoEnv, HttpGeo};
use vm2_proxyprobe::latency::HttpsTtfb;
use vm2_proxyprobe::nodeio::SystemDialer;
use vm2_proxyprobe::probe::{NoEgress, NoNodes, ProbeDeps, ProbeLoop};
use vm2_proxyprobe::tls::Trust as ProbeTrust;
use vm2_proxyprobe::wiring::LateNet;
use vm2_review::jev::health::JudgeHealth;
use vm2_slot::env::SlotEnv;
use vm2_slot::exit_control::{BootKind, ControlError, ExitAudit};
use vm2_slot::identity::computer::KinComputer;
use vm2_slot::identity::source::{EnvPepper, FixedPepper, SlotIdentity};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::to_serde;
use vm2_slot::lifecycle::exit_adapter::FileSlots;
use vm2_slot::lifecycle::{
    Boot, BoxFut, CredentialPort, Deps as LifecycleDeps, Destroy, Diagnosis, ExitPort, Halt,
    LifecycleSink, PanelPort, Reloaded, SchedulerPort, SlotLifecycle, SlotRuntime, StartOpts,
    StepError, WatchdogPort,
};
use vm2_slot::machine_spec::SystemRandom;
use vm2_slot::pg_mirror::PgVmMirror;
use vm2_slot::proxy_pool::Pool as ProxyPool;
use vm2_slot::trash::SlotTrash;
use vm2_slot::util::SystemClock;
use vm2_slot::vm_file::{Patch, VmStore, scan_vm_records};
use vm2_store::Store as Vm2Store;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn vm_value(vm: &JsObject) -> Value {
    to_serde(&JsValue::Object(vm.clone()))
}

fn vm2_role_from_gateway(role: GatewayRole) -> Vm2Role {
    match role {
        GatewayRole::Leader => Vm2Role::Leader,
        GatewayRole::Standby => Vm2Role::Standby,
        GatewayRole::Draining => Vm2Role::Draining,
    }
}

fn panel_role_from_gateway(role: GatewayRole) -> HandoverRole {
    match role {
        GatewayRole::Leader => HandoverRole::Leader,
        GatewayRole::Standby => HandoverRole::Standby,
        GatewayRole::Draining => HandoverRole::Draining,
    }
}

/// Base directory whose `config/` holds `distill-rules.json` / `intercept-rules.json` for the
/// panel (`P5Deps.config_root`, `P10Deps::new`). Node reads them from `<ROOT>/config/` with
/// `ROOT = <project_root>/src` (`src/lib/core/config.mjs`), so a checkout or image with
/// `<project_root>/src/config/` uses `<project_root>/src`; a layout that ships the files in
/// `<project_root>/config/` keeps `<project_root>`. Decided on the directory, not the file, so a
/// first save lands where Node reads.
fn panel_config_root(project_root: &std::path::Path) -> std::path::PathBuf {
    let src = project_root.join("src");
    if src.join("config").is_dir() {
        src
    } else {
        project_root.to_path_buf()
    }
}

// ---------------------------------------------------------------------------
// Shared Store / Topology / Cache / Scheduler bridges

struct GatewayTopologyTrigger {
    gateway_store: Arc<gateway_store::GatewayStore>,
    resync_wake: Option<Arc<Notify>>,
}

impl GatewayTopologyTrigger {
    fn trigger(&self, reason: &str, scopes: &[&str]) {
        if let Some(ref wake) = self.resync_wake {
            wake.notify_one();
        }
        let store = Arc::clone(&self.gateway_store);
        let reason_s = reason.to_owned();
        let prefixes: Vec<String> = if scopes.is_empty() {
            vec![
                "scheduler_pools".to_owned(),
                "routing".to_owned(),
                "vms".to_owned(),
                "proxies".to_owned(),
                "api_keys".to_owned(),
            ]
        } else {
            scopes.iter().map(|s| (*s).to_owned()).collect()
        };
        tokio::spawn(async move {
            let _ = store
                .cache
                .invalidate_prefixes_async(&prefixes, Some(&reason_s))
                .await;
            store
                .cache
                .publish_invalidation(&prefixes, Some(&store.db))
                .await;
        });
    }
}

struct GatewayMutationObserver {
    trigger: Arc<GatewayTopologyTrigger>,
}

impl MutationObserver for GatewayMutationObserver {
    fn on_mutation(
        &self,
        _method: &str,
        path: &str,
        plan: Option<&MutationPlan>,
        sync_scheduler: bool,
    ) {
        let mut scopes: Vec<&str> = Vec::new();
        if let Some(p) = plan {
            scopes.extend(p.tables.iter().copied());
            scopes.extend(p.namespaces.iter().copied());
        }
        if sync_scheduler || !scopes.is_empty() {
            self.trigger.trigger(path, &scopes);
        }
    }
}

struct GatewayRoutingHooks {
    trigger: Arc<GatewayTopologyTrigger>,
    cooldown_revalidator: Arc<CodexCooldownRevalidator>,
}

impl RoutingHooks for GatewayRoutingHooks {
    fn scheduler_reload(&self, _routing: &Value, _pool_scheduler_config: &Value) {
        self.trigger.trigger("panel_routing_save", &["routing"]);
    }

    fn quota_cooldown_revalidation(&self, cfg: &Value) {
        self.cooldown_revalidator.set_config(cfg);
    }
}

struct GatewaySchedulerHooks {
    trigger: Arc<GatewayTopologyTrigger>,
}

impl SchedulerHooks for GatewaySchedulerHooks {
    fn config_changed(&self, reason: &str) {
        self.trigger
            .trigger(reason, &["scheduler_pools", "scheduler_pool_members"]);
    }
}

struct GatewayClusterHooks {
    vm_store: Arc<VmStore>,
    role: Arc<RoleCell>,
    trigger: Arc<GatewayTopologyTrigger>,
}

impl ManagerHooks for GatewayClusterHooks {
    fn vms_on_node(&self, node_id: &str) -> Vec<String> {
        scan_vm_records(&self.vm_store.vms_dir())
            .0
            .into_iter()
            .filter_map(|(id, vm)| {
                let placed = vm
                    .get("runtime")
                    .and_then(|r| r.get("node_id"))
                    .or_else(|| vm.get("node_id"))
                    .map(JsValue::to_js_string)
                    .unwrap_or_default();
                (placed.trim() == node_id).then_some(id)
            })
            .collect()
    }

    fn nodes_changed(&self) {
        self.trigger
            .trigger("cluster_nodes_changed", &["cluster_nodes"]);
    }

    fn is_leader(&self) -> bool {
        self.role.is_leader()
    }
}

struct SlotRecordsDirectory {
    vm_store: Arc<VmStore>,
}

#[async_trait]
impl SlotDirectory for SlotRecordsDirectory {
    async fn list_views(&self) -> Vec<Value> {
        let now = now_ms() as f64;
        scan_vm_records(&self.vm_store.vms_dir())
            .0
            .iter()
            .map(|(_, vm)| vm2_panel::handlers::slots::summary::summarize_vm(&vm_value(vm), now))
            .collect()
    }

    async fn reclaim_assigned(&self, owner_user_id: &str) -> Result<Vec<String>, String> {
        use vm2_panel::handlers::slots::summary::{normalize_owner, vm_origin_of};
        let mut reclaimed = Vec::new();
        let owner = normalize_owner(Some(&Value::from(owner_user_id)));
        if owner.is_none() {
            return Ok(reclaimed);
        }
        for (id, vm) in scan_vm_records(&self.vm_store.vms_dir()).0 {
            let v = vm_value(&vm);
            if normalize_owner(v.get("owner_user_id")) != owner
                || vm_origin_of(&v) != "admin_assigned"
            {
                continue;
            }
            self.vm_store
                .patch(&id, |rec| {
                    rec.set("owner_user_id", JsValue::Null);
                    rec.set("origin", "platform");
                    Patch::Mutated
                })
                .map_err(|e| e.to_string())?;
            reclaimed.push(id);
        }
        Ok(reclaimed)
    }
}

#[async_trait]
impl SlotViews for SlotRecordsDirectory {
    async fn list(&self) -> Vec<Value> {
        self.list_views().await
    }
}

struct FileLegacySlots {
    vm_store: Arc<VmStore>,
    project_root: PathBuf,
}

#[async_trait]
impl LegacySlots for FileLegacySlots {
    async fn list(&self) -> Vec<Value> {
        let now = now_ms() as f64;
        scan_vm_records(&self.vm_store.vms_dir())
            .0
            .iter()
            .map(|(_, vm)| vm2_panel::handlers::slots::summary::summarize_vm(&vm_value(vm), now))
            .collect()
    }

    async fn summary(&self, id: &str) -> Option<Value> {
        let vm = self.vm_store.read(id).ok().flatten()?;
        Some(vm2_panel::handlers::slots::summary::summarize_vm(
            &vm_value(&vm),
            now_ms() as f64,
        ))
    }

    fn active_vm_id(&self) -> Option<String> {
        let p = self.project_root.join("vms").join("active.json");
        let text = std::fs::read_to_string(p).ok()?;
        let v: Value = serde_json::from_str(&text).ok()?;
        v.get("active_vm")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    }

    async fn record(&self, id: &str) -> Option<Value> {
        self.vm_store.read(id).ok().flatten().map(|v| vm_value(&v))
    }
}

struct FileSlotData {
    vm_store: Arc<VmStore>,
    project_root: PathBuf,
    routing: Arc<RoutingRuntime>,
    store: Vm2Store,
    tags: Arc<SupplierTagStore>,
}

#[async_trait]
impl SlotDataSource for FileSlotData {
    async fn records(&self) -> Vec<Value> {
        let now = now_ms() as f64;
        let scanned = scan_vm_records(&self.vm_store.vms_dir()).0;
        let mut out = Vec::with_capacity(scanned.len());
        for (id, vm) in scanned {
            let val = vm_value(&vm);
            if vm2_schedcfg::codex::is_codex_vm(&val) {
                let rt = self
                    .store
                    .codex_slot_runtime()
                    .get(&id)
                    .await
                    .ok()
                    .flatten()
                    .and_then(|rec| serde_json::to_value(rec).ok());
                out.push(vm2_schedcfg::codex::merge_codex_runtime_into_vm(
                    &val,
                    rt.as_ref(),
                    now,
                ));
            } else {
                out.push(val);
            }
        }
        out
    }

    async fn inputs(&self, records: &[Value], _bypass: bool) -> ListInputs {
        let mut inputs = ListInputs {
            routing: (*self.routing.current()).clone(),
            supplier_tags: self.tags.map_for("vm").into_iter().collect(),
            ..ListInputs::default()
        };
        let slot_ids: Vec<String> = records
            .iter()
            .filter_map(|r| r.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect();
        if !slot_ids.is_empty() {
            if let Ok(lifecycles) = self
                .store
                .credential_lifecycles()
                .list_active_by_slots(&slot_ids)
                .await
            {
                let mut map = HashMap::with_capacity(lifecycles.len());
                for (slot_id, rec) in lifecycles {
                    if let Ok(v) = serde_json::to_value(&rec) {
                        map.insert(slot_id, v);
                    }
                }
                inputs.lifecycles = Some(map);
            }
        }
        inputs
    }

    async fn detail_facts(&self, id: &str, _record: &Value, _bypass: bool) -> DetailFacts {
        DetailFacts {
            supplier_tag: self.tags.get("vm", id),
            ..DetailFacts::default()
        }
    }

    async fn supplier_tag(&self, id: &str) -> Option<Value> {
        self.tags.get("vm", id)
    }

    fn has_lifecycle_tracker(&self) -> bool {
        true
    }

    fn project(&self) -> Option<String> {
        Some(self.project_root.to_string_lossy().into_owned())
    }
}

struct EmbeddedSlotSchedRuntime {
    engine: Arc<SchedulerEngine>,
    vm_store: Arc<VmStore>,
    trigger: Arc<GatewayTopologyTrigger>,
    afo: Arc<AfoBackendModeStore>,
    tags: Arc<SupplierTagStore>,
    pg_pool: deadpool_postgres::Pool,
    handle: tokio::runtime::Handle,
}

#[async_trait]
impl SlotSchedRuntime for EmbeddedSlotSchedRuntime {
    async fn unrest_node(&self, vm_id: &str) {
        self.unrest_node_with_options(vm_id, false).await;
    }

    async fn unrest_node_with_options(&self, vm_id: &str, clear_ban: bool) {
        let is_codex = self
            .vm_store
            .read(vm_id)
            .ok()
            .flatten()
            .is_some_and(|vm| vm2_slot::kind::is_codex_vm(&JsValue::Object(vm)));
        let node_key = if is_codex {
            format!("codex_vm:{vm_id}")
        } else {
            format!("claude_vm:{vm_id}")
        };
        let _ = self.engine.unrest(UnrestRequest {
            node_key: NodeKey::from(node_key.as_str()),
            model_scope: None,
            permanent_only: false,
            clear_ban,
            credential_replaced: false,
        });
        self.trigger.trigger("slot_unrest", &["vms"]);
    }

    fn notify_capacity(&self, _key: &str) {
        self.trigger.trigger("slot_capacity_notify", &["vms"]);
    }

    async fn wait_drained(&self, _ids: &[String]) -> (bool, f64) {
        (true, 0.0)
    }

    async fn clear_account_cooldowns(&self, _vm: &Value, _keys: &[String]) -> (u32, u32, u32) {
        (0, 0, 0)
    }

    fn user_exists(&self, id: &str) -> bool {
        pg_panel_user_exists(&self.pg_pool, &self.handle, id)
    }

    fn allow_external_owner_ids(&self) -> bool {
        self.afo.get_config()["allow_external_owner_ids"] == json!(true)
    }

    fn supplier_tag(&self, vm_id: &str) -> Option<Value> {
        self.tags.get("vm", vm_id)
    }

    fn active_changed(&self, _vm_id: Option<&str>) {
        self.trigger.trigger("active_vm_changed", &["vms"]);
    }

    fn lifecycle_event(&self, _kind: &str, _event: Value) {}
}

fn pg_panel_user_exists(
    pool: &deadpool_postgres::Pool,
    handle: &tokio::runtime::Handle,
    id: &str,
) -> bool {
    let pool = pool.clone();
    let uid = id.trim().to_owned();
    if uid.is_empty() {
        return false;
    }
    tokio::task::block_in_place(|| {
        handle.block_on(async move {
            let Ok(c) = pool.get().await else {
                return false;
            };
            c.query_opt("SELECT 1 FROM users WHERE id = $1 LIMIT 1", &[&uid])
                .await
                .ok()
                .flatten()
                .is_some()
        })
    })
}

// ---------------------------------------------------------------------------
// ProxyService, SlotLifecycle, and SlotOpsRuntime bridges

struct GatewayEgressRunner;

#[async_trait]
impl EgressRunner for GatewayEgressRunner {
    fn live(&self) -> bool {
        false
    }
    async fn ensure(&self, _proxy_id: &str) -> Result<(), String> {
        Ok(())
    }
    async fn stop(&self, _proxy_id: &str) {}
    async fn reload_slot(&self, _vm_id: &str, _hold_tag: &str) -> Value {
        json!({ "ok": true })
    }
    async fn follows(&self, _vm_id: &str, _proxy_id: &str) -> Value {
        json!({ "ok": true })
    }
    async fn slots_still_on(&self, _network: &str) -> Vec<String> {
        Vec::new()
    }
    async fn reload_shared(&self, _dns_primary: &Value) -> Option<Value> {
        None
    }
    async fn sync_ipv6(&self) -> Vec<Value> {
        Vec::new()
    }
}

struct GatewayNodeList;

impl NodeList for GatewayNodeList {
    fn nodes(&self) -> Vec<Value> {
        Vec::new()
    }
}

struct GatewaySlotExitPort {
    proxy_service: Arc<ProxyService>,
    afo: Arc<AfoBackendModeStore>,
    handle: tokio::runtime::Handle,
}

impl GatewaySlotExitPort {
    fn allow_fallback(&self) -> bool {
        self.afo.get_config()["allow_platform_proxy_fallback"] == json!(true)
    }
}

impl ExitPort for GatewaySlotExitPort {
    fn boot(
        &self,
        vm_id: &str,
        kind: BootKind,
        owner: Option<&str>,
    ) -> Result<Option<ExitAudit>, ControlError> {
        let fallback = self.allow_fallback();
        let svc = Arc::clone(&self.proxy_service);
        let id = vm_id.to_owned();
        let owner_s = owner.map(str::to_owned);
        tokio::task::block_in_place(|| {
            self.handle.block_on(async move {
                let mut ctl = svc.ctl.lock().await;
                ctl.boot(&id, kind, owner_s.as_deref(), fallback)
            })
        })
    }

    fn create_exit(
        &self,
        vm_id: &str,
        owner: Option<&str>,
    ) -> Result<Option<ExitAudit>, ControlError> {
        let fallback = self.allow_fallback();
        let svc = Arc::clone(&self.proxy_service);
        let id = vm_id.to_owned();
        let owner_s = owner.map(str::to_owned);
        tokio::task::block_in_place(|| {
            self.handle.block_on(async move {
                let mut ctl = svc.ctl.lock().await;
                ctl.create_exit(&id, owner_s.as_deref(), fallback)
            })
        })
    }

    fn slot_deleted(&self, vm_id: &str) {
        let svc = Arc::clone(&self.proxy_service);
        let id = vm_id.to_owned();
        tokio::task::block_in_place(|| {
            self.handle.block_on(async move {
                let mut ctl = svc.ctl.lock().await;
                ctl.pool.pool.unbind_vm(&id);
            })
        });
    }

    fn release_create(&self, vm_id: &str) {
        self.slot_deleted(vm_id);
    }

    fn create_bind(&self, vm_id: &str, proxy_id: &str) -> Result<Option<ExitAudit>, ControlError> {
        let svc = Arc::clone(&self.proxy_service);
        let id = vm_id.to_owned();
        let pid = proxy_id.to_owned();
        tokio::task::block_in_place(|| {
            self.handle.block_on(async move {
                let mut ctl = svc.ctl.lock().await;
                ctl.create_bind(&id, &pid).map(Some)
            })
        })
    }
}

struct GatewayLifecycleSink;

impl LifecycleSink for GatewayLifecycleSink {
    fn record_event(&self, _event: JsObject) {}
    fn credential_state_change(&self, _event: JsObject) {}
    fn credential_ended(&self, _event: JsObject) {}
}

struct GatewaySlotSchedulerPort {
    engine: Arc<SchedulerEngine>,
    trigger: Arc<GatewayTopologyTrigger>,
}

impl SchedulerPort for GatewaySlotSchedulerPort {
    fn unrest_node(&self, node_key: &str) {
        let _ = self.engine.unrest(UnrestRequest {
            node_key: NodeKey::from(node_key),
            model_scope: None,
            permanent_only: false,
            clear_ban: false,
            credential_replaced: false,
        });
        self.trigger.trigger("slot_lifecycle_unrest", &["vms"]);
    }

    fn notify_capacity(&self, _key: &str) {
        self.trigger.trigger("slot_lifecycle_capacity", &["vms"]);
    }

    fn delete_sticky(&self, _node_type: &str, _node_id: &str) {
        self.trigger.trigger("slot_lifecycle_sticky", &["vms"]);
    }

    fn mark_slot_inactive(&self, _vm_id: &str, _provider: &str) {
        self.trigger.trigger("slot_lifecycle_inactive", &["vms"]);
    }

    fn reset_session_state(&self, _vm_id: &str, _account_id: Option<&str>, _epoch: Option<f64>) {}
}

struct GatewayWatchdogPort;

impl WatchdogPort for GatewayWatchdogPort {
    fn hold(&self, _vm_id: &str, _tag: &str) {}
    fn release(&self, _vm_id: &str, _tag: &str) {}
    fn reset(&self, _vm_id: &str) -> bool {
        false
    }
    fn release_install_hold(&self, _vm_id: &str) {}
}

struct GatewayCredentialPort;

impl CredentialPort for GatewayCredentialPort {
    fn has_schedulable_credential(&self, vm: &JsObject) -> bool {
        let v = vm_value(vm);
        let sum = vm2_panel::handlers::slots::summary::summarize_vm(&v, now_ms() as f64);
        sum.get("has_oauth")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || sum
                .get("has_api_key")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            || sum
                .get("has_codex_auth")
                .and_then(Value::as_bool)
                .unwrap_or(false)
    }

    fn invalidate_live_cache(&self) {}
}

struct GatewaySlotPanelPort {
    tags: Arc<SupplierTagStore>,
    trigger: Arc<GatewayTopologyTrigger>,
}

impl PanelPort for GatewaySlotPanelPort {
    fn supplier_tag_remove(&self, vm_id: &str) {
        self.tags.remove("vm", vm_id);
    }

    fn test_schedule_remove(&self, _vm_id: &str) {}

    fn active_cleared(&self) {
        self.trigger.trigger("active_vm_cleared", &["vms"]);
    }
}

struct GatewaySlotRuntime;

impl SlotRuntime for GatewaySlotRuntime {
    fn start_ready<'a>(&'a self, _vm: &'a JsObject, _opts: StartOpts) -> BoxFut<'a, Boot> {
        Box::pin(async {
            Boot {
                ok: false,
                status: Some(503),
                code: Some("slot_runtime_unavailable".to_owned()),
                error: Some("local container runtime unavailable".to_owned()),
                ..Boot::default()
            }
        })
    }

    fn stop<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Halt> {
        Box::pin(async {
            Halt {
                ok: true,
                action: "absent".to_owned(),
                ..Halt::default()
            }
        })
    }

    fn reload<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Reloaded> {
        Box::pin(async {
            Reloaded {
                ok: false,
                code: Some("slot_runtime_unavailable".to_owned()),
                error: Some("local container runtime unavailable".to_owned()),
                action: "unavailable".to_owned(),
                runtime: None,
            }
        })
    }

    fn destroy<'a>(&'a self, _vm: &'a JsObject, _reclaim_seat: bool) -> BoxFut<'a, Destroy> {
        Box::pin(async {
            Destroy {
                ok: true,
                action: "absent".to_owned(),
                ..Destroy::default()
            }
        })
    }

    fn diagnose<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Diagnosis> {
        Box::pin(async {
            Diagnosis {
                ok: false,
                checks: vec![(
                    "container".to_owned(),
                    "fail".to_owned(),
                    Some("slot_runtime_unavailable".to_owned()),
                )],
                raw: vm2_slot::json_bridge::from_serde(&json!({
                    "ok": false,
                    "checks": [{ "id": "container", "status": "fail", "code": "slot_runtime_unavailable" }]
                })),
            }
        })
    }

    fn seed_fresh_home<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), StepError>> {
        Box::pin(async { Ok(()) })
    }

    fn check_crag_license(&self, _vm: &JsObject) -> Result<(), StepError> {
        Ok(())
    }

    fn fill_timezone<'a>(&'a self, _vm_id: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }

    fn wait_drained<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), StepError>> {
        Box::pin(async { Ok(()) })
    }
}

struct GatewaySlotOpsRuntime {
    p6: P6Host,
    project_root: PathBuf,
    routing: Arc<RoutingRuntime>,
    store: Vm2Store,
    pg_pool: deadpool_postgres::Pool,
    handle: tokio::runtime::Handle,
    policy_store: Arc<PolicyStore>,
    gemini_panel: Arc<GeminiPanel>,
    credentials: Arc<HostCredentialsService>,
    trigger: Arc<GatewayTopologyTrigger>,
}

#[async_trait]
impl SlotOpsRuntime for GatewaySlotOpsRuntime {
    fn routing(&self) -> Value {
        (*self.routing.current()).clone()
    }

    fn afo_view(&self) -> Value {
        self.p6.afo_view()
    }

    fn afo_config(&self) -> Value {
        self.p6.afo_config()
    }

    fn afo_update(&self, body: &Value) -> Result<Value, OpsError> {
        let out = self.p6.afo_update(body)?;
        self.trigger.trigger("afo_mode_updated", &["settings"]);
        Ok(out)
    }

    fn supplier_tags(&self, kind: &str) -> Vec<(String, Value)> {
        self.p6.supplier_tags(kind)
    }

    async fn gemini_envs(&self) -> Vec<Value> {
        let req = PanelRequest::new("GET", "/api/panel/gemini");
        match self.gemini_panel.handle(&req).await {
            Some(ans) if ans.status == 200 => ans
                .body
                .as_ref()
                .and_then(|b| {
                    b.get("data")
                        .and_then(|d| d.get("environments"))
                        .or_else(|| b.get("environments"))
                })
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    fn supplier_apply(
        &self,
        vm_id: &str,
        body: &Value,
        fallback_owner: Option<&str>,
        default_source: &str,
    ) -> Result<Option<Value>, OpsError> {
        self.p6
            .supplier_apply(vm_id, body, fallback_owner, default_source)
    }

    fn supplier_tag(&self, vm_id: &str) -> Option<Value> {
        self.p6.supplier_tag(vm_id)
    }

    fn user_exists(&self, id: &str) -> bool {
        pg_panel_user_exists(&self.pg_pool, &self.handle, id)
    }

    fn success_count_since(&self, _vm_id: &str, _since: Option<&str>) -> f64 {
        0.0
    }

    fn set_max_rpm_for_vm(&self, _vm_id: &str, _rpm: f64) {
        self.trigger.trigger("slot_rpm_updated", &["vms"]);
    }

    fn scheduler_config_changed(&self, reason: &str) {
        self.trigger.trigger(
            reason,
            &["scheduler_pools", "scheduler_pool_members", "vms"],
        );
    }

    fn account_limits(&self, _vm: &Value, _concurrency: bool, _rpm: bool) {
        self.trigger.trigger("slot_limits_updated", &["vms"]);
    }

    fn test_schedule_get(&self, vm_id: &str) -> Value {
        json!({ "vm_id": vm_id, "enabled": false, "schedule": null })
    }

    fn test_schedule_save(&self, vm_id: &str, body: &Value) -> Result<Value, OpsError> {
        Ok(json!({ "vm_id": vm_id, "saved": true, "schedule": body }))
    }

    fn test_schedule_remove(&self, _vm_id: &str) {}

    fn test_schedule_default(&self) -> Value {
        json!({ "enabled": false, "schedule": null })
    }

    fn test_schedule_save_default(&self, schedule: &Value) -> Result<Value, OpsError> {
        Ok(json!({ "saved": true, "schedule": schedule }))
    }

    fn test_schedule_clear_default(&self) {}

    fn test_schedule_sync(&self, _body: &Value) -> Result<Value, OpsError> {
        Ok(json!({ "synced": 0 }))
    }

    async fn lifecycles(&self, filters: &Value, with_summary: bool) -> Option<Value> {
        let map = filters.as_object().cloned().unwrap_or_else(Map::new);
        let repo = self.store.credential_lifecycles();
        let (rows, total) = repo.list(&map).await.ok()?;
        let items: Vec<Value> = rows
            .into_iter()
            .filter_map(|r| serde_json::to_value(r).ok())
            .collect();
        if with_summary {
            let summary = repo.summarize(&map).await.unwrap_or_else(|_| json!({}));
            Some(json!({ "items": items, "total": total, "summary": summary }))
        } else {
            Some(json!({ "items": items, "total": total }))
        }
    }

    fn usage_history(&self) -> Option<Value> {
        None
    }

    async fn lifecycle_events(&self, filters: &Value) -> Option<Value> {
        let map = filters.as_object().cloned().unwrap_or_else(Map::new);
        let (rows, total, _) = self
            .store
            .credential_lifecycles()
            .query_events(&map)
            .await
            .ok()?;
        let items: Vec<Value> = rows
            .into_iter()
            .filter_map(|r| serde_json::to_value(r).ok())
            .collect();
        Some(json!({ "items": items, "total": total }))
    }

    fn health(
        &self,
        _vm_id: &str,
        _now: i64,
        _slots: u32,
        _slot_min: u32,
        _since: &str,
    ) -> Option<(Value, Value)> {
        Some((json!([]), json!([])))
    }

    async fn diagnose(&self, _vm: &Value, _internal: bool) -> Value {
        json!({ "ok": true, "checks": [] })
    }

    async fn exit_probe(&self, _vm: &Value) -> Value {
        json!({ "ok": false, "code": "exit_probe_unavailable", "error": "slot exit probe unavailable" })
    }

    async fn credentials_sync(&self, vm: &Value) -> Result<(), OpsAnswer> {
        let id = vm.get("id").and_then(Value::as_str).unwrap_or("");
        if id.is_empty() {
            return Err(OpsAnswer {
                status: 400,
                body: json!({ "ok": false, "error": { "code": "invalid_vm_id", "message": "invalid vm id" } }),
            });
        }
        let slot_dir = self.project_root.join("vms").join(id);
        match self.credentials.sync_slot_credentials(id, &slot_dir).await {
            Ok(()) => Ok(()),
            Err(e) => Err(OpsAnswer {
                status: 502,
                body: json!({
                    "ok": false,
                    "error": {
                        "code": "credentials_sync_failed",
                        "message": e,
                    }
                }),
            }),
        }
    }

    async fn collect_identity(&self, _vm: &Value) -> Value {
        json!({ "ok": false, "code": "identity_unavailable", "error": "slot identity collector unavailable" })
    }

    async fn usage_query(&self, _vm: Option<&Value>, _force_reconcile: bool) -> OpsAnswer {
        OpsAnswer::ok(json!({ "ok": true, "queried": false }))
    }

    async fn probe_one(&self, vm_id: &str) -> OpsAnswer {
        OpsAnswer::ok(json!({ "ok": true, "id": vm_id, "probed": false }))
    }

    async fn probe_all(&self, _hop: &Value, _force: &Value) -> Value {
        json!({ "ok": true, "results": [] })
    }

    async fn claude_reset_query(&self, vm_id: &str) -> OpsAnswer {
        OpsAnswer {
            status: 400,
            body: json!({ "ok": false, "error": { "code": "claude_reset_unavailable", "message": format!("claude reset query unavailable for {vm_id}") } }),
        }
    }

    async fn claude_reset_redeem(
        &self,
        vm_id: &str,
        _idempotency_key: Option<&str>,
        _card: &Value,
    ) -> OpsAnswer {
        OpsAnswer {
            status: 400,
            body: json!({ "ok": false, "error": { "code": "claude_reset_unavailable", "message": format!("claude reset redeem unavailable for {vm_id}") } }),
        }
    }

    async fn test_models(&self, _vm_id: &str, platform: &str, _refresh: bool) -> Value {
        let models = match platform {
            "google" | "gemini" => self.policy_store.gemini_catalog_ids(),
            _ => self.policy_store.claude_catalog_ids(),
        };
        json!({ "models": models, "platform": platform })
    }

    fn health_monitor_config(&self) -> Option<Value> {
        None
    }

    fn health_monitor_snapshot(&self) -> Option<Value> {
        None
    }

    fn health_monitor_snapshots(&self) -> Option<Value> {
        None
    }

    async fn health_monitor_run(&self, platform: &str, _model: Option<&str>) -> Value {
        json!({ "ok": false, "platform": platform, "error": "health_monitor_unavailable" })
    }

    async fn platform_catalog(&self) -> Value {
        json!({
            "anthropic": self.policy_store.claude_catalog_ids(),
            "openai": [],
            "google": self.policy_store.gemini_catalog_ids(),
        })
    }

    fn usage_monitor_config(&self) -> Option<Value> {
        None
    }

    fn usage_monitor_snapshot(&self) -> Option<Value> {
        None
    }

    async fn usage_monitor_run(&self) -> Value {
        json!({ "ok": false, "error": "usage_monitor_unavailable" })
    }

    fn inventory(&self) -> (Option<Value>, bool, Value) {
        (None, false, Value::Null)
    }

    fn inventory_start(&self) {}

    async fn reconcile_fingerprint(&self, _vm_id: &str) -> Value {
        json!({ "wrote": false })
    }

    async fn create_options(&self) -> Value {
        self.p6.create_options().await
    }

    async fn test_chat(&self, vm_id: &str, _args: &Value) -> Value {
        json!({
            "ok": false,
            "vm_id": vm_id,
            "error": { "code": "test_chat_unavailable", "message": "slot test chat unavailable" }
        })
    }

    async fn count_tokens(&self, _vm_id: &str, _body: &Value, _timeout_ms: f64) -> Value {
        json!({
            "ok": false,
            "status": 503,
            "body": { "error": { "code": "count_tokens_unavailable", "message": "count_tokens unavailable" } }
        })
    }

    async fn desktop_status(&self, vm: &Value) -> Result<Value, String> {
        self.p6.desktop_status(vm).await
    }

    async fn desktop_set(&self, vm_id: &str, enabled: bool) -> Value {
        self.p6.desktop_set(vm_id, enabled).await
    }
}

struct EmbeddedPoolLive {
    engine: Arc<SchedulerEngine>,
    store: Vm2Store,
    trigger: Arc<GatewayTopologyTrigger>,
}

#[async_trait]
impl PoolLive for EmbeddedPoolLive {
    fn live_snapshot(&self) -> Option<Value> {
        let snap = self.engine.live_snapshot();
        serde_json::to_value(&snap).ok()
    }

    async fn slot_identities(&self, ids: &[String]) -> Option<HashMap<String, Value>> {
        let rows = self.store.slot_identities().list_by_ids(ids).await.ok()?;
        let mut out = HashMap::with_capacity(rows.len());
        for (k, v) in rows {
            if let Ok(jv) = serde_json::to_value(&v) {
                out.insert(k, jv);
            }
        }
        Some(out)
    }

    async fn sync_config(&self, reason: &str) {
        self.trigger
            .trigger(reason, &["scheduler_pools", "scheduler_pool_members"]);
    }
}

struct EmbeddedSchedulerControl {
    engine: Arc<SchedulerEngine>,
    store: Vm2Store,
}

#[async_trait]
impl SchedulerControl for EmbeddedSchedulerControl {
    async fn api_key_by_id(&self, id: &str) -> Option<Value> {
        let rec = self.store.api_keys().get_by_id(id).await.ok()??;
        serde_json::to_value(&rec).ok()
    }

    async fn authenticate_key(&self, raw: &str) -> Option<Value> {
        let rec = self.store.api_keys().get_by_key(raw).await.ok()??;
        serde_json::to_value(&rec).ok()
    }

    async fn pool_access(
        &self,
        _key: Option<&Value>,
        _api_key_kind: &str,
        requested_pool_id: Option<&str>,
        _model: &str,
        _owner_scope: &Value,
    ) -> Value {
        json!({
            "ok": true,
            "originPool": requested_pool_id.unwrap_or("__virtual_all__"),
        })
    }

    async fn explain_dispatch(&self, req: &Value) -> Result<Value, SchedulerFailure> {
        let parsed: AcquireRequest =
            serde_json::from_value(req.clone()).map_err(|e| SchedulerFailure::Api {
                status: 400,
                code: "invalid_explain_request".to_owned(),
                message: e.to_string(),
                retry_after_sec: None,
                explain: None,
            })?;
        let resp = self
            .engine
            .explain(parsed)
            .await
            .map_err(|e| SchedulerFailure::Api {
                status: 400,
                code: e.code().as_str().to_owned(),
                message: e.to_string(),
                retry_after_sec: None,
                explain: None,
            })?;
        serde_json::to_value(&resp).map_err(|e| SchedulerFailure::Unavailable(e.to_string()))
    }

    fn config_version(&self) -> Value {
        json!(self.engine.config_snapshot().config_version())
    }

    async fn unrest_node(
        &self,
        node_key: &str,
        model_scope: Option<String>,
    ) -> Result<Value, SchedulerFailure> {
        let resp = self.engine.unrest(UnrestRequest {
            node_key: NodeKey::from(node_key),
            model_scope: model_scope.map(CompactString::from),
            permanent_only: false,
            clear_ban: true,
            credential_replaced: false,
        });
        Ok(json!({
            "cleared_cooldowns": resp.cleared_cooldowns,
            "sink_cleared": resp.cleared_cooldowns > 0,
            "db_cleared": false,
        }))
    }
}

struct EmbeddedGeminiScheduler {
    engine: Arc<SchedulerEngine>,
    trigger: Arc<GatewayTopologyTrigger>,
}

#[async_trait]
impl GeminiSchedulerView for EmbeddedGeminiScheduler {
    async fn clear_restriction(&self, env_id: &str) {
        self.unrest_env(env_id, false).await;
    }

    async fn unrest_env(&self, env_id: &str, clear_ban: bool) {
        let node_key = format!("gemini_env:{env_id}");
        let _ = self.engine.unrest(UnrestRequest {
            node_key: NodeKey::from(node_key.as_str()),
            model_scope: None,
            permanent_only: false,
            clear_ban,
            credential_replaced: false,
        });
    }

    async fn sync_config_now(&self, reason: &str) {
        self.trigger.trigger(reason, &["gemini", "scheduler_pools"]);
    }
}

struct PgCatalogSettings {
    pool: deadpool_postgres::Pool,
    handle: tokio::runtime::Handle,
}

impl PolicySettings for PgCatalogSettings {
    fn get(&self, key: &str) -> Option<Value> {
        let pool = self.pool.clone();
        let k = key.to_owned();
        tokio::task::block_in_place(|| {
            self.handle.block_on(async move {
                let c = pool.get().await.ok()?;
                let row = c
                    .query_opt("SELECT value FROM settings WHERE key = $1", &[&k])
                    .await
                    .ok()??;
                let raw: String = row.get(0);
                serde_json::from_str(&raw).ok()
            })
        })
    }

    fn set(&self, key: &str, value: &Value) -> Result<(), String> {
        let pool = self.pool.clone();
        let k = key.to_owned();
        let text = value.to_string();
        let now = vm2_store::jscompat_local::iso_from_ms(now_ms());
        self.handle.spawn(async move {
            if let Ok(c) = pool.get().await {
                let _ = c
                    .execute(
                        "INSERT INTO settings (key, value, updated_at) VALUES ($1, $2, $3) \
                         ON CONFLICT (key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                        &[&k, &text, &now],
                    )
                    .await;
            }
        });
        Ok(())
    }
}

struct CatalogPort {
    store: Arc<PolicyStore>,
    gpt_policy: Arc<GptPolicyCache>,
    trigger: Arc<GatewayTopologyTrigger>,
}

#[async_trait]
impl ModelCatalog for CatalogPort {
    fn policy(&self, platform: Platform) -> Value {
        match platform {
            Platform::Anthropic => (*self.store.claude_doc()).clone(),
            Platform::Google => (*self.store.gemini_doc()).clone(),
            Platform::OpenAi => self.gpt_policy.policy(),
        }
    }

    fn save_policy(&self, platform: Platform, next: &Value) -> Value {
        let out = match platform {
            Platform::Anthropic => self.store.save_claude(next),
            Platform::Google => self.store.save_gemini(next),
            Platform::OpenAi => self.gpt_policy.save_policy(next),
        };
        self.trigger
            .trigger("panel_model_policy_save", &["settings"]);
        out
    }

    fn reset_policy(&self, platform: Platform) -> Value {
        let out = match platform {
            Platform::Anthropic => self.store.reset_claude(),
            Platform::Google => self.store.reset_gemini(),
            Platform::OpenAi => self.gpt_policy.reset_policy(),
        };
        self.trigger
            .trigger("panel_model_policy_reset", &["settings"]);
        out
    }

    fn policy_models(&self, platform: Platform) -> Value {
        match platform {
            Platform::Anthropic => self.store.claude_models(),
            Platform::Google => self.store.gemini_models(),
            Platform::OpenAi => self.gpt_policy.models(),
        }
    }

    fn image_tools(&self) -> Value {
        self.gpt_policy.image_tools()
    }

    fn official_models(&self) -> Value {
        self.store.official_models()
    }

    fn after_claude_policy_change(&self) {
        self.trigger.trigger("claude_policy_changed", &["settings"]);
    }

    fn policy_catalog_ids(&self) -> Vec<String> {
        let mut ids = self.store.claude_catalog_ids();
        for g in self.store.gemini_catalog_ids() {
            if !ids.contains(&g) {
                ids.push(g);
            }
        }
        for c in self.gpt_policy.catalog_ids() {
            if !ids.contains(&c) {
                ids.push(c);
            }
        }
        ids
    }

    fn catalog_sync(&self) -> Value {
        json!({
            "claude": { "status": "idle" },
            "codex": { "status": "idle" },
            "gemini": { "status": "idle" },
        })
    }

    async fn sync_claude(&self) -> Value {
        json!({ "status": "ok", "added": 0 })
    }

    async fn sync_gemini(&self) -> Value {
        json!({ "ok": true, "synced": 0, "added": 0, "sources": [] })
    }

    async fn worker_models(&self) -> Value {
        self.official_models()
    }
}

// ---------------------------------------------------------------------------
// ControlPlaneRuntime

/// Fully wired in-process Rust control-plane runtime mounted inside `kin-gateway`.
pub struct ControlPlaneRuntime {
    router: Router,
    integration: IntegrationRuntime,
    panel_state: PanelState,
    role: Arc<RoleCell>,
    jobs: Arc<JobRunner>,
    cluster: Arc<ClusterManager>,
    credentials: Arc<HostCredentialsService>,
    codex_supervisor: Arc<CodexKernelSupervisor>,
    vm_store: Arc<VmStore>,
    routing: Arc<RoutingRuntime>,
    handover: Arc<HandoverCoordinator>,
    gemini_terminal: Arc<TerminalBridge>,
    settings_kv: Option<Arc<PgSettingsKv>>,
    web_dist: WebDistServer,
    event_bridge: parking_lot::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl ControlPlaneRuntime {
    /// Assemble and start the in-process Rust control plane sharing `wired.store` (single PG
    /// pool), `engine` (single `SchedulerEngine`), and `handover` (single blue-green Leader
    /// coordinator).
    pub async fn start(
        cfg: &GatewayConfig,
        engine: Arc<SchedulerEngine>,
        wired: &WiredGatewayRuntime,
        handover: Arc<HandoverCoordinator>,
    ) -> Arc<Self> {
        let initial_gw_role = handover.role();
        let role = Arc::new(RoleCell::new(vm2_role_from_gateway(initial_gw_role)));
        let is_leader = initial_gw_role == GatewayRole::Leader;

        // 1. Single shared PG pool via `vm2_store::Store::from_gateway(&wired.store)`.
        let vm2_store = Vm2Store::from_gateway(&wired.store);
        let pg_pool = wired.store.db.pool().clone();

        let trigger = Arc::new(GatewayTopologyTrigger {
            gateway_store: Arc::clone(&wired.store),
            resync_wake: wired.topology_resync_wake(),
        });

        let vm_store = Arc::new(VmStore::new(
            cfg.project_root.to_string_lossy().into_owned(),
            Arc::new(SystemClock),
        ));

        // 2. ClusterManager (strict Leader-only relay sockets via `set_leader` + `ManagerHooks`).
        let cluster_repo = Arc::new(StoreRepo::new(vm2_store.clone()));
        let cluster_cfg = ManagerConfig {
            socket_dir: std::env::var("VM2API_CLUSTER_SOCKET_DIR")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| cfg.data_dir.join("cluster")),
            public_ip: std::env::var("PUBLIC_HOST")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "127.0.0.1".to_owned()),
        };
        let cluster_hooks = Arc::new(GatewayClusterHooks {
            vm_store: Arc::clone(&vm_store),
            role: Arc::clone(&role),
            trigger: Arc::clone(&trigger),
        });
        let cluster = ClusterManager::new(cluster_repo, cluster_cfg, cluster_hooks);
        cluster.set_leader(is_leader);
        if is_leader {
            if let Err(e) = cluster.start().await {
                warn!(error = %e, "cluster manager initial start degraded");
            }
        }

        // 3. Host credentials service (Wave 3.1 RFPUB ClusterRefreshPublisher + local/remote
        //    KvmSlotAgentClient + real wipe_credentials).
        let credentials = Arc::new(HostCredentialsService::new(
            cfg.project_root.clone(),
            Arc::clone(&vm_store),
            None,
        ));

        // 4. Shared model policy store (`vm2-catalog`) + persistent GPT policy cache.
        let cat_settings = Arc::new(PgCatalogSettings {
            pool: pg_pool.clone(),
            handle: tokio::runtime::Handle::current(),
        });
        let policy_store = Arc::new(PolicyStore::load(
            cat_settings,
            Arc::new(|| vm2_store::jscompat_local::iso_from_ms(now_ms())),
        ));
        let gpt_policy =
            GptPolicyCache::load(vm2_store.clone(), tokio::runtime::Handle::current()).await;
        let codex_supervisor = Arc::new(CodexKernelSupervisor::new(cfg.project_root.clone()));

        // 5. Routing runtime (`cfg.routing_file`, `KIN_ROUTING_FILE` or `src/config/routing.json`) hooked to immediate topology resync.
        let routing_path = cfg.routing_file.clone();
        let routing_doc =
            vm2_core::routing::load_routing_config(&routing_path).unwrap_or_else(|_| json!({}));
        let cooldown_revalidator = Arc::new(CodexCooldownRevalidator::new(Some(&routing_doc)));
        // 5a. Notify service over the five channel senders (`cp_wire::notify`); routing saves
        //     reach it (`setConfig`) through `RoutingRuntime::notify`.
        let notify_backend = ProcessNotify::new(&vm2_core::EnvMap::from_process());
        let notify_svc = Arc::new(
            NotifyService::new(vm2_store.clone(), routing_doc.get("notify")).with_backend(
                Arc::clone(&notify_backend) as Arc<dyn vm2_panel::notify::NotifyBackend>,
            ),
        );
        let mut routing_rt = RoutingRuntime::new(
            routing_path,
            routing_doc,
            Arc::new(GatewayRoutingHooks {
                trigger: Arc::clone(&trigger),
                cooldown_revalidator: Arc::clone(&cooldown_revalidator),
            }),
        );
        routing_rt.notify = Some(Arc::clone(&notify_svc));
        let routing = Arc::new(routing_rt);

        // 6. Scheduler event hub bridged directly from the embedded `SchedulerEngine`.
        let sched_hub = Arc::new(SchedulerEventHub::new(engine.health().epoch.to_string()));
        let event_bridge =
            spawn_scheduler_event_bridge(Arc::clone(&engine), Arc::clone(&sched_hub));

        // 7. Panel subsystems (`PanelData`, `UsageDeps`, `P5Deps`, `P7Deps`, `P10Deps`, `SlotsService`).
        let slot_dir = Arc::new(SlotRecordsDirectory {
            vm_store: Arc::clone(&vm_store),
        });
        let panel_data = PanelData::new(vm2_store.clone(), slot_dir.clone());
        let usage_deps = Arc::new(UsageDeps::new(vm2_store.clone()));
        {
            let sup_for_metrics = Arc::clone(&codex_supervisor);
            *usage_deps.codex_metrics.write() =
                Some(Arc::new(move || sup_for_metrics.dbmetrics_bundle()));
        }

        let jev_builtins =
            gateway_risk::load_jev_builtins_graceful(&cfg.project_root, &cfg.data_dir);
        let jev_health = Arc::new(JudgeHealth::new());
        let http_direct = ReqwestClient::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| ReqwestClient::new());
        let p5_deps = Arc::new(P5Deps {
            store: vm2_store.clone(),
            risk: Arc::clone(wired.vm2_risk_engine().writer()),
            jev_builtins: Arc::clone(&jev_builtins),
            jev: Some(Arc::new(GatewayJevRuntime::new(Arc::clone(&jev_health)))),
            jev_models: Arc::new(GatewayJevModelLister::new(http_direct.clone())),
            scope_vms: Arc::new(vm2_panel::p5::NoScopeVms),
            refusal_env_flag: std::env::var("VM2API_REFUSAL_GUARD")
                .ok()
                .or_else(|| std::env::var("REFUSAL_GUARD").ok())
                .or_else(|| std::env::var("KIN_REFUSAL_GUARD").ok()),
            config_root: panel_config_root(&cfg.project_root),
            backup: None,
            routing: Some(Arc::clone(&routing)),
            notify: Some(Arc::clone(&notify_svc)),
            distill_factory: None,
            evidence: None,
        });

        // 7a. Shared AFO backend mode & supplier-tag stores over PostgreSQL `settings` (`PgSettingsKv`).
        let settings_kv = match PgSettingsKv::load(
            vm2_store.clone(),
            &[AFO_BACKEND_MODE_KEY, AFO_SUPPLIER_TAGS_KEY],
        )
        .await
        {
            Ok(kv) => Some(kv),
            Err(e) => {
                warn!(
                    error = %e,
                    "failed to load PgSettingsKv for AFO/supplier tags; continuing in-memory"
                );
                None
            }
        };
        let settings_kv_dyn: Option<Arc<dyn SettingsKv>> = settings_kv
            .as_ref()
            .map(|kv| Arc::clone(kv) as Arc<dyn SettingsKv>);
        let clock_fn: Arc<dyn Fn() -> i64 + Send + Sync> = Arc::new(now_ms);
        let afo_store = Arc::new(AfoBackendModeStore::from_process_env(
            settings_kv_dyn.clone(),
            Arc::clone(&clock_fn),
        ));
        let slots_cache_slot: Arc<OnceLock<Arc<ListCache>>> = Arc::new(OnceLock::new());
        let slots_cache_for_tags = Arc::clone(&slots_cache_slot);
        let trigger_for_tags = Arc::clone(&trigger);
        let supplier_tags = Arc::new(SupplierTagStore::new(
            settings_kv_dyn,
            Some(Arc::new(move || {
                if let Some(cache) = slots_cache_for_tags.get() {
                    cache.invalidate();
                }
                trigger_for_tags.trigger("supplier_tags_changed", &["vms", "gemini"]);
            })),
            Arc::clone(&clock_fn),
        ));

        // 7b. ProxyService (`PgProxyPersistence` + `ExitController` + `ProbeLoop` / `LateNet`).
        let (proxy_rows, proxy_cfg) = match PgProxyPersistence::load(&vm2_store).await {
            Ok(loaded) => loaded,
            Err(e) => {
                warn!(error = %e, "failed to load proxy pool from PG; starting empty");
                (Vec::new(), None)
            }
        };
        let proxy_pool = ProxyPool::load(&proxy_rows, proxy_cfg.as_ref(), now_ms());
        let proxy_persistence = Arc::new(PgProxyPersistence::new(
            vm2_store.clone(),
            proxy_pool.rows(),
            &proxy_pool.config,
        ));
        let proxy_shared_slots = SharedSlots::new(
            Box::new(FileSlots {
                store: Arc::clone(&vm_store),
            }),
            Arc::clone(&clock_fn),
        );
        let proxy_late_net = Arc::new(LateNet::default());
        let proxy_service = Arc::new(ProxyService::new(
            proxy_pool,
            proxy_shared_slots,
            proxy_persistence,
            Arc::new(GatewayEgressRunner),
            Arc::clone(&proxy_late_net) as Arc<dyn vm2_panel::handlers::proxies::ProxyNet>,
            Arc::new(GatewayNodeList),
        ));
        let dialer: Arc<dyn vm2_proxyprobe::nodeio::Dialer> = Arc::new(SystemDialer);
        let probe_trust = ProbeTrust::system();
        let vm_store_for_probe = Arc::clone(&vm_store);
        let trigger_for_probe = Arc::clone(&trigger);
        let probe_loop = ProbeLoop::new(
            Arc::clone(&proxy_service),
            ProbeDeps {
                dialer: Arc::clone(&dialer),
                trust: probe_trust.clone(),
                latency: Arc::new(HttpsTtfb {
                    dialer: Arc::clone(&dialer),
                    trust: probe_trust.clone(),
                    now: Arc::clone(&clock_fn),
                }),
                geo: Arc::new(HttpGeo {
                    dialer: Arc::clone(&dialer),
                    trust: probe_trust,
                    env: GeoEnv::from_env(|k| std::env::var(k).ok()),
                }),
                egress: Arc::new(NoEgress),
                nodes: Arc::new(NoNodes),
                vm_site: Arc::new(move |vm_id: &str| {
                    let vm = vm_store_for_probe.read(vm_id).ok().flatten()?;
                    let node_id = vm
                        .get("runtime")
                        .and_then(|r| r.get("node_id"))
                        .or_else(|| vm.get("node_id"))
                        .map(JsValue::to_js_string)
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty());
                    Some(node_id)
                }),
                uses_host_egress: Arc::new(|_, _| false),
                anthropic_target: AnthropicProbeTarget::default(),
                dns_id: Arc::new(|| (now_ms() & 0xffff) as u16),
                now: Arc::clone(&clock_fn),
                stagger: Duration::from_millis(0),
                on_change: Arc::new(move || {
                    trigger_for_probe.trigger("proxy_probe_changed", &["proxies"]);
                }),
                warn: Arc::new(|m| warn!(message = %m, "proxy probe warning")),
                on_cascade: Arc::new(|_| {}),
            },
        );
        let _ = proxy_late_net.inner.set(probe_loop);

        // 7c. Gemini admin panel (`vm2-gemini-admin`) mounted under the panel auth/ACL gate.
        let gemini_host = Arc::new(HostClient::from_env());
        let gemini_maint = Arc::new(MaintenanceClient::from_env());
        let mut gemini_deps = GeminiPanelDeps::new(gemini_host, gemini_maint);
        gemini_deps.scheduler = Arc::new(EmbeddedGeminiScheduler {
            engine: Arc::clone(&engine),
            trigger: Arc::clone(&trigger),
        });
        gemini_deps.supplier_tags = Some(Arc::new(GeminiSupplierTags(Arc::clone(&supplier_tags))));
        let routing_for_gemini = Arc::clone(&routing);
        gemini_deps.routing = Arc::new(move || (*routing_for_gemini.current()).clone());
        let gemini_panel = Arc::new(GeminiPanel::new(gemini_deps));
        let gemini_terminal = TerminalBridge::for_panel(Arc::clone(&gemini_panel));
        let _ = NoScheduler; // ensure trait impl coverage
        let _panel_tickets_type: Option<PanelTerminalTickets> = None;

        // 7d. Panel subsystems (`PanelData`, `UsageDeps`, `P5Deps`, `P7Deps`, `P10Deps`, `SlotsService`).
        let p7_deps = Arc::new(P7Deps {
            store: vm2_store.clone(),
            slots: slot_dir,
            gemini: Arc::new(NoGemini),
            scheduler: Arc::new(GatewaySchedulerHooks {
                trigger: Arc::clone(&trigger),
            }),
            routing: Arc::new(vm2_panel::p7::DefaultRouting),
            proxies: Some(Arc::clone(&proxy_service)),
            cluster: None,
            cluster_cache: Arc::new(vm2_panel::handlers::cluster::ClusterCache::default()),
        });

        let mut p10_deps = P10Deps::new(&panel_config_root(&cfg.project_root));
        p10_deps.routing = Some(Arc::clone(&routing));
        p10_deps.slots = Arc::new(FileLegacySlots {
            vm_store: Arc::clone(&vm_store),
            project_root: cfg.project_root.clone(),
        });
        p10_deps.models = Some(Arc::new(CatalogPort {
            store: Arc::clone(&policy_store),
            gpt_policy: Arc::clone(&gpt_policy),
            trigger: Arc::clone(&trigger),
        }));
        p10_deps.pool_live = Arc::new(EmbeddedPoolLive {
            engine: Arc::clone(&engine),
            store: vm2_store.clone(),
            trigger: Arc::clone(&trigger),
        });
        p10_deps.pool_cache = Arc::clone(&usage_deps.cache);
        p10_deps.scheduler_control = Some(Arc::new(EmbeddedSchedulerControl {
            engine: Arc::clone(&engine),
            store: vm2_store.clone(),
        }));

        let tokio_handle = tokio::runtime::Handle::current();
        let project_root_str = cfg.project_root.to_string_lossy().into_owned();
        let kin_computer_bin = std::env::var("KIN_COMPUTER_BIN")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                cfg.project_root
                    .join("bin")
                    .join("kin-computer")
                    .to_string_lossy()
                    .into_owned()
            });
        let slot_identity = Arc::new(SlotIdentity::new(
            project_root_str.clone(),
            Arc::new(KinComputer::new(kin_computer_bin)),
            Arc::new(SystemRandom),
            SlotEnv::from_process(),
            Arc::new(EnvPepper {
                env: SlotEnv::from_process(),
                fallback: Arc::new(FixedPepper(String::new())),
            }),
            Arc::new(SystemClock),
        ));
        let slot_lifecycle = SlotLifecycle::new(LifecycleDeps {
            project_root: project_root_str.clone(),
            store: Arc::clone(&vm_store),
            trash: Arc::new(SlotTrash::new(
                project_root_str.clone(),
                Arc::new(SystemClock),
            )),
            runtime: Arc::new(GatewaySlotRuntime),
            exit: Arc::new(GatewaySlotExitPort {
                proxy_service: Arc::clone(&proxy_service),
                afo: Arc::clone(&afo_store),
                handle: tokio_handle.clone(),
            }),
            mirror: Arc::new(PgVmMirror::new(
                pg_pool.clone(),
                project_root_str,
                Arc::new(SystemClock),
                None,
            )),
            events: Arc::new(GatewayLifecycleSink),
            scheduler: Arc::new(GatewaySlotSchedulerPort {
                engine: Arc::clone(&engine),
                trigger: Arc::clone(&trigger),
            }),
            watchdog: Arc::new(GatewayWatchdogPort),
            credentials: Arc::new(GatewayCredentialPort),
            panel: Arc::new(GatewaySlotPanelPort {
                tags: Arc::clone(&supplier_tags),
                trigger: Arc::clone(&trigger),
            }),
            identity: slot_identity,
            clock: Arc::new(SystemClock),
            env: SlotEnv::from_process(),
            recover_settle_ms: 0,
            cluster: None,
        });

        let project_root_for_crag = cfg.project_root.clone();
        let routing_for_p6 = Arc::clone(&routing);
        let p6_host = P6Host {
            afo: Arc::clone(&afo_store),
            tags: Arc::clone(&supplier_tags),
            desktop: None,
            kvm: None,
            crag_supported: cfg!(all(target_os = "linux", target_arch = "x86_64")),
            crag_debian13_assets: Arc::new(move || {
                let d = project_root_for_crag.join("share/os/crag-debian13");
                d.join("rootfs.erofs").exists() && d.join("vmlinuz").exists()
            }),
            routing: Arc::new(move || (*routing_for_p6.current()).clone()),
        };
        let slot_ops_runtime = Arc::new(GatewaySlotOpsRuntime {
            p6: p6_host,
            project_root: cfg.project_root.clone(),
            routing: Arc::clone(&routing),
            store: vm2_store.clone(),
            pg_pool: pg_pool.clone(),
            handle: tokio_handle.clone(),
            policy_store: Arc::clone(&policy_store),
            gemini_panel: Arc::clone(&gemini_panel),
            credentials: Arc::clone(&credentials),
            trigger: Arc::clone(&trigger),
        });

        let oauth_refresh_coord = Arc::new(vm2_oauth::refresh::RefreshCoordinator::new(
            &cfg.project_root,
            Arc::new(vm2_oauth::worker::WorkerExecutor::new(&cfg.project_root)),
        ));
        let slot_cred_runtime = Arc::new(GatewaySlotCredRuntime::new(
            cfg.project_root.clone(),
            Arc::clone(&vm_store),
            Arc::clone(&routing),
            Arc::clone(&engine),
            Arc::clone(&codex_supervisor),
            Arc::clone(&wired.store),
            wired.topology_resync_wake(),
            Arc::clone(&supplier_tags),
        ));
        let slot_patch_runtime = Arc::new(GatewaySlotPatchRuntime {
            routing: Arc::clone(&routing),
            policy_store: Arc::clone(&policy_store),
            gpt_policy: Arc::clone(&gpt_policy),
            afo: Arc::clone(&afo_store),
            supplier_tags: Arc::clone(&supplier_tags),
            gateway_store: Arc::clone(&wired.store),
            resync_wake: wired.topology_resync_wake(),
        });

        let slots_svc = Arc::new(
            SlotsService::new(
                Arc::new(FileSlotData {
                    vm_store: Arc::clone(&vm_store),
                    project_root: cfg.project_root.clone(),
                    routing: Arc::clone(&routing),
                    store: vm2_store.clone(),
                    tags: Arc::clone(&supplier_tags),
                }),
                Arc::clone(&clock_fn),
            )
            .with_lifecycle(slot_lifecycle)
            .with_ops_runtime(slot_ops_runtime)
            .with_patch_runtime(slot_patch_runtime)
            .with_cred_runtime(slot_cred_runtime, oauth_refresh_coord)
            .with_sched_runtime(Arc::new(EmbeddedSlotSchedRuntime {
                engine: Arc::clone(&engine),
                vm_store: Arc::clone(&vm_store),
                trigger: Arc::clone(&trigger),
                afo: Arc::clone(&afo_store),
                tags: Arc::clone(&supplier_tags),
                pg_pool: pg_pool.clone(),
                handle: tokio_handle,
            })),
        );
        let _ = slots_cache_slot.set(Arc::clone(&slots_svc.list_cache));

        // 9. Assemble `PanelState` & Axum router.
        let panel_cfg = PanelConfig::from_env(PanelEnv::from_process());
        let panel_state = PanelStateBuilder::new(
            panel_cfg,
            Arc::new(PgSettings::new(pg_pool.clone())),
            Arc::new(PgUsers::new(pg_pool.clone())),
            Arc::new(PgSessions::new(pg_pool)),
        )
        .data(panel_data)
        .usage(usage_deps)
        .p5(p5_deps)
        .p7(p7_deps)
        .p10(Arc::new(p10_deps))
        .slots(slots_svc)
        .scheduler_events(sched_hub)
        .mutations(Arc::new(GatewayMutationObserver {
            trigger: Arc::clone(&trigger),
        }))
        .ws_attach(Arc::new(GeminiTerminalWs {
            bridge: Arc::clone(&gemini_terminal),
        }))
        .build();
        panel_state
            .lifecycle
            .set_role(panel_role_from_gateway(initial_gw_role));

        let runtime_meta = GatewayRuntimeMeta::from_config(cfg);
        let public_base_url = runtime_meta.base_url.clone();
        let cp_routes_state = Arc::new(CpRoutesState {
            project_root: cfg.project_root.clone(),
            data_dir: cfg.data_dir.clone(),
            public_base_url: public_base_url.clone(),
            vm2_store: vm2_store.clone(),
            gateway_store: Arc::clone(&wired.store),
            vm_store: Arc::clone(&vm_store),
            routing: Arc::clone(&routing),
            policy_store: Arc::clone(&policy_store),
            credentials: Arc::clone(&credentials),
            cluster: Arc::clone(&cluster),
            engine: Arc::clone(&engine),
            jev_builtins,
            jev_health,
            resync_wake: wired.topology_resync_wake(),
            http_direct,
            codex_supervisor: Arc::clone(&codex_supervisor),
            handover: Arc::clone(&handover),
            cooldown_revalidator: Arc::clone(&cooldown_revalidator),
        });

        let mut extra_routes = gemini_axum_routes::handlers();
        extra_routes.extend(gemini_axum_routes::crag_handlers());
        extra_routes.extend(crate::cp_routes::all_extra_routes());
        let gemini_ext = Arc::clone(&gemini_panel);
        let cp_ext = Arc::clone(&cp_routes_state);
        let router = vm2_panel::app::panel_app_with(panel_state.clone(), extra_routes, move |r| {
            r.layer(axum::Extension(gemini_ext))
                .layer(axum::Extension(cp_ext))
        });

        // 10. Leader-gated background job runner (`vm2-jobs`).
        let jobs = JobRunner::new(
            tokio::runtime::Handle::current(),
            role.subscribe(),
            Duration::from_secs(2),
        );
        let role_for_job = Arc::clone(&role);
        let trigger_for_job = Arc::clone(&trigger);
        jobs.register(
            JobSpec::leader("control-plane-heartbeat", Duration::from_secs(60))
                .initial_delay(Duration::from_secs(15))
                .timeout(Duration::from_secs(15)),
            job(move |_ctx| {
                let role_ref = Arc::clone(&role_for_job);
                let trig = Arc::clone(&trigger_for_job);
                async move {
                    if role_ref.is_leader() {
                        trig.trigger("control_plane_periodic_sync", &["scheduler_pools"]);
                    }
                    Ok(JobOutcome::Done)
                }
            }),
        );
        // 10a. Pool notify monitor (leader job `notify-monitor`; panel preview / test / report go
        //      through the backend).
        let notify_monitor = Arc::new(NotifyMonitor::new(
            &notify_svc.config(),
            Arc::new(ProcessPorts {
                store: vm2_store.clone(),
                p10: panel_state.p10.clone(),
                p8: panel_state.p8.clone(),
                crag_cache: parking_lot::Mutex::new(None),
                notify: Arc::clone(&notify_backend),
                started: std::time::Instant::now(),
            }),
            Some(Arc::new(PgAudit {
                repo: vm2_store.notify_audit(),
            })),
            public_base_url.as_deref().unwrap_or(""),
        ));
        notify_backend.attach(notify_monitor);
        crate::cp_wire::notify::register(&jobs, Arc::clone(&notify_backend));
        // 10b. `#4190` Codex quota cooldown out-of-band revalidation (Leader-only, dynamically
        //      obeys `routing.quota_cooldown_revalidation.interval_secs`).
        let cp_for_reval = Arc::clone(&cp_routes_state);
        jobs.register(
            JobSpec::leader("codex-cooldown-revalidation", Duration::from_secs(30))
                .initial_delay(Duration::from_secs(15))
                .timeout(Duration::from_secs(240)),
            job(move |_ctx| {
                let cp_ref = Arc::clone(&cp_for_reval);
                async move {
                    let _ = cp_ref
                        .cooldown_revalidator
                        .maybe_run_scheduled(&cp_ref)
                        .await;
                    Ok(JobOutcome::Done)
                }
            }),
        );
        jobs.start();

        if is_leader {
            let local_codex_vms = collect_local_codex_vms(&vm_store);
            spawn_startup_shared_reconcile(
                Arc::clone(&codex_supervisor),
                local_codex_vms,
                (*routing.current()).clone(),
            );
        }

        let integration = IntegrationRuntime::new(
            vm2_store.clone(),
            Arc::clone(&afo_store),
            router.clone(),
            public_base_url.clone(),
        );

        info!(
            role = ?initial_gw_role,
            "in-process Rust control plane mounted (single PG pool + single SchedulerEngine)"
        );

        Arc::new(Self {
            router,
            integration,
            panel_state,
            role,
            jobs,
            cluster,
            credentials,
            codex_supervisor,
            vm_store,
            routing,
            handover,
            gemini_terminal,
            settings_kv,
            web_dist: WebDistServer::new(&cfg.project_root, public_base_url),
            event_bridge: parking_lot::Mutex::new(Some(event_bridge)),
        })
    }

    /// Dispatch a `/api/integration/*` request strictly in-process against the native Rust
    /// Integration v1 runtime (zero Node fallback).
    pub async fn dispatch_integration(&self, req: Request) -> Response {
        self.integration.dispatch(req).await
    }

    /// Borrow the unified Wave 3.1/3.2 host credentials service (`ClusterRefreshPublisher` +
    /// local/remote `KvmSlotAgentClient` + real `wipe_credentials`).
    pub fn credentials(&self) -> &Arc<HostCredentialsService> {
        &self.credentials
    }

    /// Try serving a static `web/dist` asset or console entry (`/cc`, `/console`).
    /// Returns `None` when skipped or no asset exists on disk so inference routes (`GET /models`)
    /// are never preempted.
    pub async fn try_serve_web_dist(
        &self,
        method: &http::Method,
        path: &str,
        headers: &HeaderMap,
    ) -> Option<Response> {
        self.web_dist.try_serve(method, path, headers).await
    }

    /// Dispatch a control-plane HTTP request (`/api/panel/*`, `/admin/*`, or static `web/dist`
    /// console asset) directly to the mounted Rust control plane.
    pub async fn dispatch_http(&self, req: Request) -> Response {
        let path = req.uri().path().to_owned();
        if vm2_panel::is_panel_path(&path) {
            return match self.router.clone().oneshot(req).await {
                Ok(resp) => resp,
                Err(infallible) => match infallible {},
            };
        }
        let method = req.method().clone();
        let headers = req.headers().clone();
        drop(req);
        if let Some(resp) = self.web_dist.try_serve(&method, &path, &headers).await {
            return resp;
        }
        (
            StatusCode::NOT_FOUND,
            axum::Json(json!({
                "error": { "message": format!("not found: {path}") }
            })),
        )
            .into_response()
    }

    /// Dispatch a control-plane WebSocket upgrade (`/api/panel/vms/:id/shell`,
    /// `/api/panel/vms/:id/desktop/ws`, `/api/panel/gemini/environments/:id/terminal/ws`,
    /// `/api/panel/cluster/nodes/:id/shell`) directly to the mounted Rust control plane.
    pub async fn dispatch_ws(&self, req: Request) -> Response {
        match self.router.clone().oneshot(req).await {
            Ok(resp) => resp,
            Err(infallible) => match infallible {},
        }
    }

    /// Blue-green `SIGUSR1` step 1: close the panel write gate & leader jobs gate and cancel
    /// in-flight leader runs except must-finish runs.
    pub fn stop_leader_jobs_for_handover(&self) -> Vec<&'static str> {
        self.panel_state.lifecycle.set_role(HandoverRole::Draining);
        self.role.stop_leader_jobs();
        let cancelled = self.jobs.cancel_leader_runs();
        if !cancelled.is_empty() {
            info!(jobs = ?cancelled, "[handover] cancelled in-flight leader jobs");
        }
        cancelled
    }

    /// Blue-green `SIGUSR1` step 2: bounded wait (`MUST_FINISH_WAIT = 15s`) for in-flight
    /// must-finish leader runs to finish cleanly before releasing the lock.
    pub async fn wait_must_finish_jobs(&self, timeout: Duration) -> (bool, Vec<&'static str>) {
        let finished = self.jobs.wait_must_finish(timeout).await;
        let running = if finished {
            Vec::new()
        } else {
            self.jobs.must_finish_running()
        };
        (finished, running)
    }

    /// Blue-green `SIGUSR1` step 3: transition role to `Draining`, demote cluster relays, and
    /// close all active panel SSE streams and terminal WebSockets (`1001`).
    pub fn finish_handover_demote(&self) {
        self.role.set_role(Vm2Role::Draining);
        self.cluster.set_leader(false);
        self.cluster.demote_relays(false);
        self.panel_state.streams.close_all();
        self.gemini_terminal.close();
        info!(
            "Rust control plane demoted for blue-green handover (SSE + terminal WS closed 1001, relays demoted)"
        );
    }

    /// Blue-green `SIGUSR1` demotion (compat wrapper chaining stop -> wait -> finish).
    pub async fn begin_handover_demote(&self, timeout: Duration) {
        let _ = self.stop_leader_jobs_for_handover();
        let _ = self.wait_must_finish_jobs(timeout).await;
        self.finish_handover_demote();
    }

    /// Blue-green `SIGUSR2` promotion (Standby → Leader):
    /// 1. Enter overlap mode, flip `RoleCell` and panel lifecycle to `Leader`.
    /// 2. Promote cluster relays (`promote_to_leader`).
    /// 3. Reload settings_kv and let Leader-only jobs resume automatically on `RoleCell` notification.
    pub async fn promote_to_leader(&self) {
        self.role.set_overlap(true);
        self.role.set_role(Vm2Role::Leader);
        self.panel_state.lifecycle.set_role(HandoverRole::Leader);
        self.cluster.set_leader(true);
        if let Err(e) = self.cluster.promote_to_leader().await {
            warn!(error = %e, "cluster relay promotion after SIGUSR2 reported error");
        }
        if let Some(ref kv) = self.settings_kv {
            if let Err(e) = kv.reload().await {
                warn!(error = %e, "settings_kv reload after SIGUSR2 reported error");
            }
        }
        let local_codex_vms = collect_local_codex_vms(&self.vm_store);
        spawn_startup_shared_reconcile(
            Arc::clone(&self.codex_supervisor),
            local_codex_vms,
            (*self.routing.current()).clone(),
        );
        info!("Rust control plane promoted to Leader (relays & Leader jobs active)");
    }

    /// Keys queued during blue/green overlap (`RoleCell::deferred_keys` + cluster deferred gates).
    pub fn deferred_keys(&self) -> Vec<String> {
        let mut keys = self.role.deferred_keys();
        for id in self.cluster.deferred_gate_ids() {
            let k = format!("gate:{id}");
            if !keys.contains(&k) {
                keys.push(k);
            }
        }
        keys
    }

    /// Leave blue/green overlap and run all deferred tasks & deferred cluster gates.
    pub async fn mark_exclusive_pass(&self) -> Vec<String> {
        let done = self.role.mark_exclusive().await;
        self.cluster.run_deferred_gates().await;
        done
    }

    /// Prewarm cluster SSH links with a bounded wait (used by both standby warm-up and
    /// `KIN_CLUSTER_READY_WAIT_MS` leader boot readiness).
    pub async fn wait_cluster_ready(&self, wait: Duration) -> Value {
        if let Err(e) = self.cluster.prewarm_links().await {
            warn!(error = %e, "cluster prewarm_links reported error");
        }
        let poll = Duration::from_millis(crate::cluster_ready::POLL_MS);
        let (ready, total) = self.cluster.prewarm_ready(wait, poll).await;
        json!({ "ready": ready, "total": total })
    }

    /// Blue-green `SIGHUP` / `handover-peer-gone` exclusive handover hook: recycle any stale idle
    /// `kin-codex-kernel` processes whose binary digest no longer matches the active selection,
    /// returning the `codexRecycled` JSON object emitted inside `handover-exclusive`.
    pub async fn recycle_stale_codex_kernels(&self) -> Value {
        let exclusive =
            self.handover.role() == GatewayRole::Leader && !self.handover.is_shutting_down();
        let inflight = self.handover.in_flight_count() as u64;
        let local_codex_vms = collect_local_codex_vms(&self.vm_store);
        let routing_cur = (*self.routing.current()).clone();
        let outcome = self
            .codex_supervisor
            .recycle_stale_codex_kernels(exclusive, inflight, &local_codex_vms, &routing_cur)
            .await;
        if outcome.recycled_shared || !outcome.recycled_per_slot.is_empty() {
            info!(
                recycled_shared = outcome.recycled_shared,
                recycled_per_slot = ?outcome.recycled_per_slot,
                "recycled stale codex kernel processes after handover exclusive pass"
            );
        }
        outcome.to_handover_value()
    }

    /// Graceful `SIGTERM` / `SIGINT` shutdown.
    pub async fn shutdown(&self) {
        self.panel_state.lifecycle.begin_shutdown();
        self.role.set_shutting_down();
        self.panel_state.streams.close_all();
        self.gemini_terminal.close();
        if let Some(handle) = self.event_bridge.lock().take() {
            handle.abort();
        }
        let _ = self.jobs.shutdown(Duration::from_secs(3)).await;
        self.codex_supervisor.stop_all_codex_kernels().await;
        if let Some(ref kv) = self.settings_kv {
            kv.flush().await;
        }
        self.cluster.set_leader(false);
        self.cluster.stop(false).await;
    }
}

fn collect_local_codex_vms(vm_store: &VmStore) -> Vec<Value> {
    scan_vm_records(&vm_store.vms_dir())
        .0
        .into_iter()
        .filter_map(|(_, vm)| {
            let val = vm_value(&vm);
            let is_remote = val
                .get("node_id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            (vm2_schedcfg::codex::is_codex_vm(&val) && !is_remote).then_some(val)
        })
        .collect()
}

fn spawn_scheduler_event_bridge(
    engine: Arc<SchedulerEngine>,
    hub: Arc<SchedulerEventHub>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut rx = match engine.subscribe_events(None) {
            Ok((backlog, rx)) => {
                for ev in backlog {
                    publish_engine_event(&hub, &ev);
                }
                rx
            }
            Err(_) => return,
        };
        loop {
            match rx.recv().await {
                Ok(ev) => publish_engine_event(&hub, &ev),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    })
}

fn publish_engine_event(hub: &SchedulerEventHub, ev: &scheduler_proto::SchedulerEvent) {
    let raw = serde_json::to_value(ev).unwrap_or(Value::Null);
    let kind = raw
        .get("kind")
        .or_else(|| raw.get("event_type"))
        .and_then(Value::as_str)
        .unwrap_or("scheduler_event")
        .to_owned();
    let ts_ms = raw.get("ts_ms").and_then(Value::as_i64);
    let pool_id = raw
        .get("pool_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let node_key = raw
        .get("node_key")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let request_id = raw
        .get("request_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let detail = raw
        .get("detail")
        .or_else(|| raw.get("reason"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let code = raw.get("code").and_then(Value::as_str).map(str::to_owned);
    let message = raw
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_owned);
    hub.hub.publish(PanelSchedulerEvent {
        kind,
        ts_ms,
        pool_id,
        node_key,
        request_id,
        detail,
        code,
        message,
    });
}
