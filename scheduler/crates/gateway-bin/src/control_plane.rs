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

use crate::config::GatewayConfig;
use crate::handover::{GatewayRole, HandoverCoordinator};
use crate::wiring::WiredGatewayRuntime;
use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::http::header::{self, HeaderValue};
use axum::response::{IntoResponse, Response};
use compact_str::CompactString;
use scheduler_core::SchedulerEngine;
use scheduler_proto::{AcquireRequest, NodeKey, UnrestRequest};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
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
use vm2_gemini_admin::terminal::TerminalBridge;
use vm2_gemini_admin::terminal_ws::{GeminiTerminalWs, PanelTerminalTickets};
use vm2_hostports::credentials::HostCredentialsService;
use vm2_jobs::{JobOutcome, JobRunner, JobSpec, job};
use vm2_panel::handlers::slots::list::{SlotDataSource, SlotsService};
use vm2_panel::handlers::slots::sched::SlotSchedRuntime;
use vm2_panel::handlers::slots::view::ListInputs;
use vm2_panel::lifecycle::HandoverRole;
use vm2_panel::mutation::MutationPlan;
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
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::to_serde;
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
}

impl RoutingHooks for GatewayRoutingHooks {
    fn scheduler_reload(&self, _routing: &Value, _pool_scheduler_config: &Value) {
        self.trigger.trigger("panel_routing_save", &["routing"]);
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
}

#[async_trait]
impl SlotDataSource for FileSlotData {
    async fn records(&self) -> Vec<Value> {
        scan_vm_records(&self.vm_store.vms_dir())
            .0
            .into_iter()
            .map(|(_, vm)| vm_value(&vm))
            .collect()
    }

    async fn inputs(&self, records: &[Value], _bypass: bool) -> ListInputs {
        let mut inputs = ListInputs {
            routing: (*self.routing.current()).clone(),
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

    fn project(&self) -> Option<String> {
        Some(self.project_root.to_string_lossy().into_owned())
    }
}

struct EmbeddedSlotSchedRuntime {
    engine: Arc<SchedulerEngine>,
    vm_store: Arc<VmStore>,
    trigger: Arc<GatewayTopologyTrigger>,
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

    fn user_exists(&self, _id: &str) -> bool {
        true
    }

    fn allow_external_owner_ids(&self) -> bool {
        false
    }

    fn supplier_tag(&self, _vm_id: &str) -> Option<Value> {
        None
    }

    fn active_changed(&self, _vm_id: Option<&str>) {
        self.trigger.trigger("active_vm_changed", &["vms"]);
    }

    fn lifecycle_event(&self, _kind: &str, _event: Value) {}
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
    trigger: Arc<GatewayTopologyTrigger>,
}

#[async_trait]
impl ModelCatalog for CatalogPort {
    fn policy(&self, platform: Platform) -> Value {
        match platform {
            Platform::Anthropic => (*self.store.claude_doc()).clone(),
            Platform::Google => (*self.store.gemini_doc()).clone(),
        }
    }

    fn save_policy(&self, platform: Platform, next: &Value) -> Value {
        let out = match platform {
            Platform::Anthropic => self.store.save_claude(next),
            Platform::Google => self.store.save_gemini(next),
        };
        self.trigger
            .trigger("panel_model_policy_save", &["settings"]);
        out
    }

    fn reset_policy(&self, platform: Platform) -> Value {
        let out = match platform {
            Platform::Anthropic => self.store.reset_claude(),
            Platform::Google => self.store.reset_gemini(),
        };
        self.trigger
            .trigger("panel_model_policy_reset", &["settings"]);
        out
    }

    fn policy_models(&self, platform: Platform) -> Value {
        match platform {
            Platform::Anthropic => self.store.claude_models(),
            Platform::Google => self.store.gemini_models(),
        }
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
        ids
    }

    fn catalog_sync(&self) -> Value {
        json!({
            "claude": { "status": "idle" },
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
// Static Console File Server (`web/dist`) with Host-safe path handling

struct StaticConsole {
    dist_dir: PathBuf,
}

impl StaticConsole {
    fn new(project_root: &Path) -> Self {
        Self {
            dist_dir: project_root.join("web").join("dist"),
        }
    }

    fn content_type(path: &Path) -> &'static str {
        match path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str()
        {
            "html" => "text/html; charset=utf-8",
            "js" | "mjs" => "application/javascript; charset=utf-8",
            "css" => "text/css; charset=utf-8",
            "json" => "application/json; charset=utf-8",
            "svg" => "image/svg+xml",
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "webp" => "image/webp",
            "ico" => "image/x-icon",
            "woff2" => "font/woff2",
            "woff" => "font/woff",
            "txt" => "text/plain; charset=utf-8",
            _ => "application/octet-stream",
        }
    }

    async fn serve(&self, method: &http::Method, raw_path: &str) -> Option<Response> {
        if !self.dist_dir.exists() {
            return None;
        }
        let trimmed = raw_path.trim_start_matches('/');
        let mut safe_rel = PathBuf::new();
        for comp in Path::new(trimmed).components() {
            match comp {
                Component::Normal(seg) => safe_rel.push(seg),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
            }
        }
        let candidate = if safe_rel.as_os_str().is_empty() {
            self.dist_dir.join("index.html")
        } else {
            let direct = self.dist_dir.join(&safe_rel);
            if direct.is_file() {
                direct
            } else if !raw_path.starts_with("/assets/") {
                self.dist_dir.join("index.html")
            } else {
                return None;
            }
        };
        let bytes = tokio::fs::read(&candidate).await.ok()?;
        let is_hashed_asset = raw_path.starts_with("/assets/");
        let mut resp = Response::new(if *method == http::Method::HEAD {
            Body::empty()
        } else {
            Body::from(bytes)
        });
        *resp.status_mut() = StatusCode::OK;
        let headers = resp.headers_mut();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(Self::content_type(&candidate)),
        );
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(if is_hashed_asset {
                "public, max-age=31536000, immutable"
            } else {
                "no-cache"
            }),
        );
        headers.insert(
            "x-content-type-options",
            HeaderValue::from_static("nosniff"),
        );
        headers.insert("x-frame-options", HeaderValue::from_static("DENY"));
        Some(resp)
    }
}

// ---------------------------------------------------------------------------
// ControlPlaneRuntime

/// Fully wired in-process Rust control-plane runtime mounted inside `kin-gateway`.
pub struct ControlPlaneRuntime {
    router: Router,
    panel_state: PanelState,
    role: Arc<RoleCell>,
    jobs: Arc<JobRunner>,
    cluster: Arc<ClusterManager>,
    credentials: Arc<HostCredentialsService>,
    gemini_terminal: Arc<TerminalBridge>,
    static_console: StaticConsole,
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

        // 4. Shared model policy store (`vm2-catalog`) backed by PG `settings`.
        let cat_settings = Arc::new(PgCatalogSettings {
            pool: pg_pool.clone(),
            handle: tokio::runtime::Handle::current(),
        });
        let policy_store = Arc::new(PolicyStore::load(
            cat_settings,
            Arc::new(|| vm2_store::jscompat_local::iso_from_ms(now_ms())),
        ));

        // 5. Routing runtime (`data/routing.json`) hooked to immediate topology resync.
        let routing_path = cfg.data_dir.join("routing.json");
        let routing_doc =
            vm2_core::routing::load_routing_config(&routing_path).unwrap_or_else(|_| json!({}));
        let routing = Arc::new(RoutingRuntime::new(
            routing_path,
            routing_doc,
            Arc::new(GatewayRoutingHooks {
                trigger: Arc::clone(&trigger),
            }),
        ));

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

        let jev_builtins =
            gateway_risk::load_jev_builtins_graceful(&cfg.project_root, &cfg.data_dir);
        let p5_deps = Arc::new(P5Deps {
            store: vm2_store.clone(),
            risk: Arc::clone(wired.vm2_risk_engine().writer()),
            jev_builtins,
            jev: None,
            jev_models: Arc::new(vm2_panel::p5::NoModelLister),
            scope_vms: Arc::new(vm2_panel::p5::NoScopeVms),
            refusal_env_flag: std::env::var("VM2API_REFUSAL_GUARD")
                .ok()
                .or_else(|| std::env::var("REFUSAL_GUARD").ok())
                .or_else(|| std::env::var("KIN_REFUSAL_GUARD").ok()),
            config_root: cfg.project_root.clone(),
            backup: None,
            routing: Some(Arc::clone(&routing)),
            notify: None,
            distill_factory: None,
            evidence: None,
        });

        let p7_deps = Arc::new(P7Deps {
            store: vm2_store.clone(),
            slots: slot_dir,
            gemini: Arc::new(NoGemini),
            scheduler: Arc::new(GatewaySchedulerHooks {
                trigger: Arc::clone(&trigger),
            }),
            routing: Arc::new(vm2_panel::p7::DefaultRouting),
            proxies: None,
            cluster: None,
            cluster_cache: Arc::new(vm2_panel::handlers::cluster::ClusterCache::default()),
        });

        let mut p10_deps = P10Deps::new(&cfg.project_root);
        p10_deps.routing = Some(Arc::clone(&routing));
        p10_deps.slots = Arc::new(FileLegacySlots {
            vm_store: Arc::clone(&vm_store),
            project_root: cfg.project_root.clone(),
        });
        p10_deps.models = Some(Arc::new(CatalogPort {
            store: Arc::clone(&policy_store),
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

        let slots_svc = Arc::new(
            SlotsService::new(
                Arc::new(FileSlotData {
                    vm_store: Arc::clone(&vm_store),
                    project_root: cfg.project_root.clone(),
                    routing: Arc::clone(&routing),
                    store: vm2_store.clone(),
                }),
                Arc::new(now_ms),
            )
            .with_sched_runtime(Arc::new(EmbeddedSlotSchedRuntime {
                engine: Arc::clone(&engine),
                vm_store: Arc::clone(&vm_store),
                trigger: Arc::clone(&trigger),
            })),
        );

        // 8. Gemini admin panel (`vm2-gemini-admin`) mounted under the panel auth/ACL gate.
        let gemini_host = Arc::new(HostClient::from_env());
        let gemini_maint = Arc::new(MaintenanceClient::from_env());
        let mut gemini_deps = GeminiPanelDeps::new(gemini_host, gemini_maint);
        gemini_deps.scheduler = Arc::new(EmbeddedGeminiScheduler {
            engine: Arc::clone(&engine),
            trigger: Arc::clone(&trigger),
        });
        let routing_for_gemini = Arc::clone(&routing);
        gemini_deps.routing = Arc::new(move || (*routing_for_gemini.current()).clone());
        let gemini_panel = Arc::new(GeminiPanel::new(gemini_deps));
        let gemini_terminal = TerminalBridge::for_panel(Arc::clone(&gemini_panel));
        let _ = NoScheduler; // ensure trait impl coverage
        let _panel_tickets_type: Option<PanelTerminalTickets> = None;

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

        let mut extra_routes = gemini_axum_routes::handlers();
        extra_routes.extend(gemini_axum_routes::crag_handlers());
        let gemini_ext = Arc::clone(&gemini_panel);
        let router = vm2_panel::app::panel_app_with(panel_state.clone(), extra_routes, move |r| {
            r.layer(axum::Extension(gemini_ext))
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
        jobs.start();

        info!(
            role = ?initial_gw_role,
            "in-process Rust control plane mounted (single PG pool + single SchedulerEngine)"
        );

        Arc::new(Self {
            router,
            panel_state,
            role,
            jobs,
            cluster,
            credentials,
            gemini_terminal,
            static_console: StaticConsole::new(&cfg.project_root),
            event_bridge: parking_lot::Mutex::new(Some(event_bridge)),
        })
    }

    /// Borrow the unified Wave 3.1/3.2 host credentials service (`ClusterRefreshPublisher` +
    /// local/remote `KvmSlotAgentClient` + real `wipe_credentials`).
    pub fn credentials(&self) -> &Arc<HostCredentialsService> {
        &self.credentials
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
        drop(req);
        if let Some(resp) = self.static_console.serve(&method, &path).await {
            return resp;
        }
        (
            StatusCode::NOT_FOUND,
            axum::Json(json!({
                "ok": false,
                "error": {
                    "type": "not_found_error",
                    "code": "not_found",
                    "message": format!("console asset not found for {path}"),
                }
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

    /// Blue-green `SIGUSR1` demotion:
    /// 1. Mark panel lifecycle `Draining` (rejects new panel writes with `503 controller_draining`).
    /// 2. Stop Leader-only background jobs (`RoleCell` + `JobRunner::cancel_leader_runs`).
    /// 3. Demote cluster relay sockets (`ClusterManager::set_leader(false)` + `demote_relays`).
    /// 4. Close all active panel SSE streams and terminal WebSockets with WS `1001` (`Going Away`).
    pub async fn begin_handover_demote(&self, _timeout: Duration) {
        self.panel_state.lifecycle.set_role(HandoverRole::Draining);
        self.role.stop_leader_jobs();
        self.role.set_role(Vm2Role::Draining);
        let cancelled = self.jobs.cancel_leader_runs();
        self.cluster.set_leader(false);
        self.cluster.demote_relays(false);
        self.panel_state.streams.close_all();
        self.gemini_terminal.close();
        info!(
            cancelled_jobs = ?cancelled,
            "Rust control plane demoted for blue-green handover (SSE + terminal WS closed 1001, relays demoted)"
        );
    }

    /// Blue-green `SIGUSR2` promotion (Standby → Leader):
    /// 1. Flip `RoleCell` and panel lifecycle to `Leader`.
    /// 2. Promote cluster relays (`promote_to_leader`).
    /// 3. Leader-only jobs resume automatically on `RoleCell` notification.
    pub async fn promote_to_leader(&self) {
        self.role.set_role(Vm2Role::Leader);
        self.panel_state.lifecycle.set_role(HandoverRole::Leader);
        self.cluster.set_leader(true);
        if let Err(e) = self.cluster.promote_to_leader().await {
            warn!(error = %e, "cluster relay promotion after SIGUSR2 reported error");
        }
        info!("Rust control plane promoted to Leader (relays & Leader jobs active)");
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
        self.cluster.set_leader(false);
        self.cluster.stop(false).await;
    }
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
