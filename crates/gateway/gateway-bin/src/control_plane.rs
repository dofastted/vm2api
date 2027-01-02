//! Native Rust control-plane assembly (`vm2-panel`, `vm2-gemini-admin`, `vm2-catalog`,
//! `vm2-cluster`, `vm2-hostports`, `vm2-kernelops`, `vm2-jobs`, `vm2-slotjobs`, `vm2-jobports`,
//! `vm2-monitors`, `vm2-notify`, `vm2-proxyprobe`, `vm2-oauth`, `vm2-slot`, `vm2-store`) mounted
//! inside `kin-gateway` behind `RouteOwnership` and blue-green `HandoverCoordinator`.
//!
//! Architectural invariants:
//! - Instantiated whenever `gateway-store` is available.
//! - Shares the **single `Arc<SchedulerEngine>`**, the **single `GatewayStore` PostgreSQL pool**
//!   via `vm2_store::Store::from_gateway(&wired.store)`, the **single `PriceCatalog`**, the
//!   **single `SpecRegistry`**, and the **single `Vm2RiskEngine`** (`RiskWriter` + `RiskIndex`).
//! - Strictly Leader-gated via `HandoverCoordinator` + `vm2_core::role::RoleCell`:
//!   - Standby rejects control-plane requests (`503 controller_standby`), runs 0 side-effect jobs,
//!     and binds 0 cluster relay sockets.
//!   - `SIGUSR1` demotion flips panel lifecycle to `Draining`, cancels cancellable Leader jobs,
//!     waits for `must_finish` jobs (`wait_must_finish`), flushes stores/flushers, demotes cluster
//!     relays, and closes all active panel SSE streams and terminal WebSockets (`1001`).
//!   - `SIGUSR2` promotion promotes `RoleCell`, panel lifecycle, cluster relays (`promote_to_leader`),
//!     reloads PG-backed host/Gemini stores and test schedules, reconciles Codex slots, runs
//!     `panelwb::boot`, and triggers an immediate topology resync.

use crate::codex_cooldown_revalidation::CodexCooldownRevalidator;
use crate::codex_supervisor::{
    CodexKernelSupervisor, recycle_and_recover_codex_kernels, spawn_startup_shared_reconcile,
    startup_per_slot_recovery,
};
use crate::config::GatewayConfig;
use crate::cp_routes::CpRoutesState;
use crate::cp_routes::codex_cred_runtime::{GatewaySlotCredRuntime, GptPolicyCache};
use crate::cp_routes::integration_v1::IntegrationRuntime;
use crate::cp_routes::jev_ops::GatewayJevModelLister;
use crate::cp_routes::other_routes::WebDistServer;
use crate::cp_wire::catalog::PgPolicySettings;
use crate::cp_wire::gemini::{GeminiInputs, GeminiPlane};
use crate::cp_wire::host::{HostInputs, HostPlane};
use crate::cp_wire::hot::{GateRebuild, HotDeps, ProcessRoutingHooks, RestoreHot};
use crate::cp_wire::jobs::JobRegisterInputs;
use crate::cp_wire::monitors::{LateMonitors, MonitorInputs, Monitors, PanelMonitors};
use crate::cp_wire::notify::{ProcessNotify, ProcessPorts};
use crate::cp_wire::p6::FullReload;
use crate::cp_wire::p6r::{AccountQuotaBook, P6Inputs, P6Runtime};
use crate::cp_wire::p10live::apply_boot_routing_defaults;
use crate::cp_wire::panel::{
    PanelInputs, build_shop_auth, resolve_panel_max_body_bytes, slot_account_id,
};
use crate::cp_wire::panel_facts::spawn_event_forwarder;
use crate::cp_wire::panelwb::GatewayPriceEngine;
use crate::cp_wire::plugins::{GatewayOpenAiDegradedWorld, GatewayPlugins, LatePlugins};
use crate::cp_wire::retention::{Retention, RetentionConfig};
use crate::cp_wire::slots::{ResyncCallback, SlotAssembleInputs, SlotPlane, slot_env};
use crate::cp_wire::telemetry::{LiveSources, WorkerHealthCache};
use crate::foreign_load::ReaderTimings;
use crate::handover::{GatewayRole, HandoverCoordinator};
use crate::proxy::{GatewayHttpState, GatewayRuntimeMeta, build_gateway_router};
use crate::route_manifest::RouteOwnership;
use crate::wiring::WiredGatewayRuntime;
use axum::Router;
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use gateway_store::FleetSnapshotStore;
use reqwest::Client as ReqwestClient;
use scheduler_core::SchedulerEngine;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;
use tower::ServiceExt as _;
use tracing::{info, warn};
use vm2_catalog::PolicyStore;
use vm2_cluster::manager::ClusterManager;
use vm2_core::role::{Role as Vm2Role, RoleCell};
use vm2_gemini_admin::terminal::TerminalBridge;
use vm2_hostports::credentials::HostCredentialsService;
use vm2_jobs::{JobOutcome, JobRunner, JobSpec, job};
use vm2_notify::monitor::Monitor as NotifyMonitor;
use vm2_notify::noise::PgAudit;
use vm2_panel::PanelState;
use vm2_panel::handlers::proxies::EgressRunner as _;
use vm2_panel::handlers::slots::cache::ListCache;
use vm2_panel::handlers::slots::list::prewarm_admin_list;
use vm2_panel::lifecycle::HandoverRole;
use vm2_panel::mutation::MutationPlan;
use vm2_panel::notify::NotifyService;
use vm2_panel::routing::RoutingRuntime;
use vm2_panel::services::MutationObserver;
use vm2_panel::streams::SchedulerEventHub;
use vm2_panel::usage::UsageDeps;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::to_serde;
use vm2_slot::vm_file::{VmStore, scan_vm_records};
use vm2_slotjobs::common::KernelFaults;
use vm2_slotjobs::host_memory::{HostMemoryPressure, read_local_meminfo};
use vm2_store::Store as Vm2Store;
use vm2_store::flushers::{LifecycleFlusher, QuotaFlusher};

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

/// Base directory whose `config/` holds `distill-rules.json` / `intercept-rules.json`.
/// Prefers `<project_root>/config/` and falls back to legacy `<project_root>/src/config/`.
fn panel_config_root(project_root: &Path) -> std::path::PathBuf {
    if project_root.join("config").is_dir() {
        project_root.to_path_buf()
    } else if project_root.join("src").join("config").is_dir() {
        project_root.join("src")
    } else {
        project_root.to_path_buf()
    }
}

// ---------------------------------------------------------------------------
// Shared Store / Topology / Cache bridges

/// Wakes the embedded topology resync and invalidates through the store's cache hub, which is
/// bridged to `GatewayStore.cache` (`Vm2Store::from_gateway`): hub L1, data-plane L1 / auth
/// snapshots / metadata wake synchronously, Redis and peers asynchronously.
struct GatewayTopologyTrigger {
    cache: Arc<vm2_store::cache::CacheHub>,
    resync_wake: Option<Arc<Notify>>,
    slots_list_cache: Arc<OnceLock<Arc<ListCache>>>,
}

impl GatewayTopologyTrigger {
    /// Topology resync after writes to `tables` (`vm2_store::cache::topology_prefixes`).
    fn trigger(&self, tables: &[&str]) {
        if tables
            .iter()
            .any(|t| *t == "codex_slot_runtime" || *t == "vms")
        {
            if let Some(cache) = self.slots_list_cache.get() {
                cache.invalidate();
            }
        }
        self.invalidate(vm2_store::cache::Invalidation::prefixes(
            vm2_store::cache::topology_prefixes(tables),
        ));
    }

    fn invalidate(&self, inv: vm2_store::cache::Invalidation) {
        if let Some(ref wake) = self.resync_wake {
            wake.notify_one();
        }
        self.cache.invalidate(inv);
    }
}

/// Executes [`MutationPlan`]s: the plan's real cache prefixes, plus the scheduler revision when
/// the route syncs the scheduler, plus billing slot-binding invalidation on VM/account writes.
struct GatewayMutationObserver {
    trigger: Arc<GatewayTopologyTrigger>,
    invalidate_integration_cache: Arc<OnceLock<Arc<dyn Fn() + Send + Sync>>>,
    billing: Option<Arc<vm2_panel::billing_stats::BillingStats>>,
}

impl GatewayMutationObserver {
    fn invalidation(
        plan: Option<&MutationPlan>,
        sync_scheduler: bool,
    ) -> vm2_store::cache::Invalidation {
        let mut inv = plan.map(MutationPlan::invalidation).unwrap_or_default();
        if sync_scheduler {
            inv.prefixes = vm2_store::cache::topology_prefixes(&[])
                .into_iter()
                .chain(inv.prefixes)
                .collect();
            inv.prefixes.sort();
            inv.prefixes.dedup();
        }
        inv
    }
}

impl MutationObserver for GatewayMutationObserver {
    fn on_mutation(
        &self,
        _method: &str,
        _path: &str,
        plan: Option<&MutationPlan>,
        sync_scheduler: bool,
    ) {
        if let (Some(b), Some(p)) = (&self.billing, plan) {
            if p.clear_billing {
                b.invalidate();
            } else if p.tables.contains(&"vms") || p.tables.contains(&"accounts") {
                b.invalidate_slot_bindings();
            }
        }
        let inv = Self::invalidation(plan, sync_scheduler);
        if !inv.is_empty() {
            self.trigger.invalidate(inv);
        }
        if let Some(f) = self.invalidate_integration_cache.get() {
            f();
        }
    }
}

/// Load every PG `accounts` row into the hot account book. Rows the book observed more recently
/// keep their newer windows (`AccountQuotaBook::load`).
async fn hydrate_account_book(store: &Vm2Store, book: &AccountQuotaBook) {
    match store.accounts().list().await {
        Ok(rows) => {
            for row in rows {
                if let Ok(Value::Object(m)) = serde_json::to_value(&row) {
                    book.load(m);
                }
            }
        }
        Err(e) => warn!(error = %e, "[quota] account book hydrate from PG failed"),
    }
}

/// While the Rust dataplane owns Anthropic the control plane omits dynamic quota telemetry:
/// re-enter the persisted windows into the scheduler gate (#4016).
fn seed_scheduler_quota(engine: &SchedulerEngine, book: &AccountQuotaBook) {
    let seeded = crate::cp_wire::quota_feed::seed_scheduler_from_accounts(
        engine,
        book.accounts(),
        now_ms() as f64,
    );
    info!(
        seeded,
        "[quota] persisted Claude windows seeded into the scheduler"
    );
}

/// While the Rust dataplane owns Codex the control plane omits dynamic Codex quota telemetry:
/// re-enter each slot's persisted GPT quota reading (vm.json merged with `codex_slot_runtime`).
async fn seed_scheduler_codex_quota(
    engine: &SchedulerEngine,
    store: &gateway_store::SchedulerPersistenceStore,
    vms_dir: &str,
) -> usize {
    // A failed read is not "no rows": vm.json then only fills gaps or replaces strictly older
    // values on the node (#4680 review P1-3).
    let (mut runtime, rows) = match store.load_topology_codex_runtime().await {
        Ok(rows) => (
            Some(rows),
            crate::codex_cooldown_revalidation::RuntimeRows::Loaded,
        ),
        Err(e) => {
            warn!(error = %e, "[quota] codex_slot_runtime read failed; seeding from vm.json");
            (
                None,
                crate::codex_cooldown_revalidation::RuntimeRows::Failed,
            )
        }
    };
    let slots = scan_vm_records(vms_dir)
        .0
        .into_iter()
        .map(|(file_id, rec)| {
            let vm = vm_value(&rec);
            let id = vm
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(file_id.as_str());
            let rt = runtime.as_mut().and_then(|rows| rows.remove(id));
            (vm, rt)
        });
    let seeded = crate::codex_cooldown_revalidation::seed_scheduler_from_codex_slots_read(
        engine,
        slots,
        now_ms(),
        rows,
    );
    info!(
        seeded,
        "[quota] persisted Codex readings seeded into the scheduler"
    );
    seeded
}

/// Whether the scheduler has applied a topology yet (bootstrap or config sync).
fn scheduler_topology_applied(engine: &SchedulerEngine) -> bool {
    engine.config_snapshot().config_version() > 0
}

/// Startup seed of the persisted Codex readings. It only reaches nodes the scheduler already
/// has, so when the initial topology sync failed (PG down at boot) it waits for the first
/// topology the retry applies instead of seeding nothing.
pub(crate) async fn seed_scheduler_codex_quota_when_topology_ready(
    engine: Arc<SchedulerEngine>,
    store: Arc<gateway_store::SchedulerPersistenceStore>,
    vms_dir: String,
) -> usize {
    // Subscribe before checking so a topology applied in between is not missed.
    let Ok((_, mut events)) = engine.subscribe_events(None) else {
        return 0;
    };
    while !scheduler_topology_applied(&engine) {
        if let Err(tokio::sync::broadcast::error::RecvError::Closed) = events.recv().await {
            return 0;
        }
    }
    drop(events);
    seed_scheduler_codex_quota(&engine, &store, &vms_dir).await
}

/// Blue-green promotion: re-enter the persisted quota readings the old leader left behind into
/// this node's scheduler gate (#4016) for Claude and Codex. `book` must
/// already be re-hydrated from PG. Readings this node sampled later itself are kept (the
/// scheduler drops an official reading older than its passive sample).
pub(crate) async fn reseed_scheduler_quota_on_promotion(
    engine: &SchedulerEngine,
    book: &AccountQuotaBook,
    store: &gateway_store::SchedulerPersistenceStore,
    vms_dir: &str,
) {
    seed_scheduler_quota(engine, book);
    let _ = seed_scheduler_codex_quota(engine, store, vms_dir).await;
}

// ---------------------------------------------------------------------------
// ControlPlaneRuntime

/// Fully wired in-process Rust control-plane runtime mounted inside `kin-gateway`.
pub struct ControlPlaneRuntime {
    router: Router,
    integration: IntegrationRuntime,
    panel_state: PanelState,
    vm2_store: Vm2Store,
    role: Arc<RoleCell>,
    jobs: Arc<JobRunner>,
    slots: Arc<SlotPlane>,
    host: Arc<HostPlane>,
    gemini_plane: Arc<GeminiPlane>,
    monitors: Arc<Monitors>,
    retention: Arc<Retention>,
    quota_flusher: QuotaFlusher,
    /// #4016: re-hydrated from PG at promotion (a standby's rows date from its own boot).
    account_quota_book: Arc<AccountQuotaBook>,
    scheduler_store: Arc<gateway_store::SchedulerPersistenceStore>,
    engine: Arc<SchedulerEngine>,
    lifecycle_flusher: LifecycleFlusher,
    cluster: Arc<ClusterManager>,
    credentials: Arc<HostCredentialsService>,
    codex_supervisor: Arc<CodexKernelSupervisor>,
    vm_store: Arc<VmStore>,
    routing: Arc<RoutingRuntime>,
    handover: Arc<HandoverCoordinator>,
    live_sources: Arc<LiveSources>,
    host_memory: Arc<HostMemoryPressure>,
    crs_mock: bool,
    gemini_terminal: Arc<TerminalBridge>,
    web_dist: WebDistServer,
    event_bridge: parking_lot::Mutex<Option<tokio::task::JoinHandle<()>>>,
    _usage_log_bridge: crate::cp_wire::usage_log_bridge::UsageLogBridgeHandle,
    activation_tasks: parking_lot::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Panel plugins (built-in). The settings of `claude-translation` are re-read from the
    /// store on `promote_to_leader`: a standby must not keep serving the settings it had at
    /// its own boot after a blue-green handover.
    plugins: Arc<GatewayPlugins>,
}

impl ControlPlaneRuntime {
    /// Assemble and start the in-process Rust control plane sharing `wired.store` (single PG
    /// pool), `engine` (single `SchedulerEngine`), `wired.price_catalog`, `wired.spec_registry`,
    /// `wired.vm2_risk_engine()`, and `handover` (single blue-green Leader coordinator).
    pub async fn start(
        cfg: &GatewayConfig,
        engine: Arc<SchedulerEngine>,
        wired: &WiredGatewayRuntime,
        handover: Arc<HandoverCoordinator>,
        route_ownership: Arc<RouteOwnership>,
        restoring: Arc<AtomicBool>,
    ) -> Arc<Self> {
        let initial_gw_role = handover.role();
        let role = Arc::new(RoleCell::new(vm2_role_from_gateway(initial_gw_role)));
        let is_leader = initial_gw_role == GatewayRole::Leader;
        let env_map = vm2_core::EnvMap::from_process();
        let crs_mock = env_map.get("KIN_CRS_MOCK") == Some("1");
        let tokio_handle = tokio::runtime::Handle::current();
        let clock_fn: Arc<dyn Fn() -> i64 + Send + Sync> = Arc::new(now_ms);
        let config_root = panel_config_root(&cfg.project_root);
        let runtime_meta = GatewayRuntimeMeta::from_config(cfg);
        let public_base_url = runtime_meta.base_url.clone();
        let master_api_key = gateway_store::auth::resolve_master_api_key(None);

        // Internal dataplane-only Axum router for in-process loopback (Claude test-chat,
        // count-tokens, health-probe, and Gemini test-chat). Keeps `control_plane: None` to
        // eliminate any circular `Arc` reference while executing the full Rust dataplane stack.
        let loopback_state =
            GatewayHttpState::new(Arc::clone(&handover), Some(wired.dataplane.clone()))
                .with_max_body_bytes(cfg.max_body_bytes)
                .with_restoring(Arc::clone(&restoring))
                .with_runtime_meta(runtime_meta)
                .with_route_ownership(Arc::clone(&route_ownership));
        let loopback_router = build_gateway_router(loopback_state);

        // 1. Single shared PG pool via `vm2_store::Store::from_gateway(&wired.store)`.
        let vm2_store = Vm2Store::from_gateway(&wired.store);
        let lifecycle_flusher = LifecycleFlusher::new(vm2_store.clone());

        let slots_cache_slot: Arc<OnceLock<Arc<ListCache>>> = Arc::new(OnceLock::new());
        let trigger = Arc::new(GatewayTopologyTrigger {
            cache: Arc::clone(vm2_store.cache()),
            resync_wake: wired.topology_resync_wake(),
            slots_list_cache: Arc::clone(&slots_cache_slot),
        });
        {
            let trigger_for_codex_runtime = Arc::clone(&trigger);
            wired.attach_codex_runtime_topology_trigger(Arc::new(move |tables: &[&str]| {
                trigger_for_codex_runtime.trigger(tables);
            }));
            let slots_cache_for_codex_runtime = Arc::clone(&slots_cache_slot);
            wired.attach_codex_runtime_list_cache_invalidator(Arc::new(move || {
                if let Some(cache) = slots_cache_for_codex_runtime.get() {
                    cache.invalidate();
                }
            }));
        }
        let trigger_for_slots = Arc::clone(&trigger);
        // Slot / routing / tier events: only the scheduler revision moves (slot-record writes
        // already route `vms` through the PG mirror's write hook).
        let on_resync: ResyncCallback = Arc::new(move |_reason: &str| {
            trigger_for_slots.trigger(&[]);
        });

        // 2. Shared model policy store (`PgPolicySettings`) + persistent GPT policy cache (PR #4294).
        let cat_settings = PgPolicySettings::load(&vm2_store, Arc::clone(&wired.store)).await;
        let policy_store = Arc::new(PolicyStore::load(
            cat_settings,
            Arc::new(|| vm2_store::jscompat_local::iso_from_ms(now_ms())),
        ));
        let gemini_policy = Arc::clone(&policy_store.gemini);
        let _ = wired
            .dataplane
            .failover
            .gemini_model_disabled
            .set(Arc::new(move |model| {
                vm2_catalog::gemini_policy::catalog::gemini_model_switch(
                    &gemini_policy.load(),
                    model,
                    None,
                ) == Some(false)
            }));
        let gpt_policy =
            GptPolicyCache::load(vm2_store.clone(), tokio::runtime::Handle::current()).await;
        {
            let ps_for_ctx = Arc::clone(&policy_store);
            let gpt_for_ctx = Arc::clone(&gpt_policy);
            let _ = wired.dataplane.failover.model_context_window.set(Arc::new(
                move |family, raw_model, wants_1m| match family {
                    scheduler_proto::ModelFamily::Claude => {
                        gateway_upstream::context_limit::resolve_claude_context_window_from_doc(
                            &ps_for_ctx.claude_doc(),
                            raw_model,
                            wants_1m,
                        )
                    }
                    scheduler_proto::ModelFamily::Gemini => {
                        gateway_upstream::context_limit::resolve_gemini_context_window_from_doc(
                            &ps_for_ctx.gemini_doc(),
                            raw_model,
                        )
                    }
                    scheduler_proto::ModelFamily::Openai => {
                        gateway_upstream::context_limit::resolve_openai_context_window_from_doc(
                            &gpt_for_ctx.policy(),
                            raw_model,
                        )
                    }
                    scheduler_proto::ModelFamily::Other => None,
                },
            ));
            let gpt_for_tier = Arc::clone(&gpt_policy);
            let _ = wired
                .dataplane
                .failover
                .gpt_priority_supported
                .set(Arc::new(move |raw_model| {
                    gpt_for_tier.with_policy(|doc| {
                        gateway_upstream::model_supports_priority_in_gpt_policy(doc, raw_model)
                    })
                }));
        }
        let codex_supervisor = Arc::new(CodexKernelSupervisor::for_gateway(cfg));

        // 3. Shared `UsageDeps` with `GatewayPriceEngine`, PR #4294 `codex_metrics`, and live
        //    `mode_sink` syncing `GatewayStore::runtime_view`.
        let usage_deps = Arc::new(
            UsageDeps::new(vm2_store.clone()).with_price_engine(Arc::new(GatewayPriceEngine(
                Arc::clone(&wired.price_catalog),
            ))),
        );
        // The embedded panel reads this process's live requests even without Redis.
        let logs = Arc::clone(&wired.store.logs);
        usage_deps
            .live
            .gateway_inflight
            .get_or_init(|| Box::new(move || logs.panel_inflight()));
        let live = Arc::downgrade(&usage_deps.live);
        wired.store.logs.panel_recent.get_or_init(|| {
            Box::new(move |id, summary, at| {
                if let Some(live) = live.upgrade() {
                    live.finish(id, Some(summary), at as i64);
                }
            })
        });
        {
            let sup_for_metrics = Arc::clone(&codex_supervisor);
            *usage_deps.codex_metrics.write() =
                Some(Arc::new(move || sup_for_metrics.dbmetrics_bundle()));
        }
        {
            let rv = Arc::clone(&wired.store.runtime_view);
            let _ = usage_deps.mode_sink.set(Arc::new(move |_mode: &str| {
                rv.refresh_files_now();
            }));
        }
        let usage_log_bridge = crate::cp_wire::usage_log_bridge::attach_usage_log_bridge(
            &wired.store.logs,
            Arc::clone(&wired.store.cache),
            cfg.redis_url.clone(),
            Arc::clone(&usage_deps),
        );
        {
            let logs_for_stats = Arc::clone(&wired.store.logs);
            *usage_deps.pg_log_writer_stats.write() = Some(Arc::new(move || {
                let s = logs_for_stats.stats();
                json!({
                    "pending_usage": s.pending_usage,
                    "pending_attempts": s.pending_attempts,
                    "pending_debug": s.pending_debug,
                    "flushed_usage": s.flushed_usage,
                    "flushed_attempts": s.flushed_attempts,
                    "flushed_debug": s.flushed_debug,
                    "dropped_usage": s.dropped_usage,
                    "dropped_attempts": s.dropped_attempts,
                    "dropped_debug": s.dropped_debug,
                    "errors": s.errors,
                    "inflight": s.inflight,
                })
            }));
        }

        // 4. Routing runtime (`cfg.routing_file`) backed by real `ProcessRoutingHooks` (hot
        //    kernel persona/idle reload, tier concurrency/RPM/session-slots, monitors, usage
        //    probe, Codex cooldown revalidation, retention, and Gemini apply-policy).
        let routing_path = cfg.routing_file.clone();
        let mut routing_doc = vm2_panel::routing::config::load_vendor_routing(&routing_path)
            .unwrap_or_else(|err| {
                tracing::error!(error=%err,"failed to load vendor routing");
                wired.store.runtime_view.routing().raw.clone()
            });
        wired.store.runtime_view.refresh_files_now();
        if is_leader
            && let Err(err) = vm2_store
                .scheduler_pools()
                .freeze_mixed_defaults(&routing_doc["mixed_pool_defaults"])
                .await
        {
            tracing::warn!(error=%err,"mixed pools still use the recorded migration defaults");
        }
        apply_boot_routing_defaults(&mut routing_doc);
        wired
            .dataplane
            .failover
            .configure_tool_history(&routing_doc);
        let cooldown_revalidator = Arc::new(CodexCooldownRevalidator::new(Some(&routing_doc)));
        let notify_backend = ProcessNotify::new(&env_map);
        let notify_svc = Arc::new(
            NotifyService::new(vm2_store.clone(), routing_doc.get("notify")).with_backend(
                Arc::clone(&notify_backend) as Arc<dyn vm2_panel::notify::NotifyBackend>,
            ),
        );
        #[cfg(unix)]
        if let Ok(limit) = crate::fd_limit::raise_nofile_limit() {
            let svc = Arc::clone(&notify_svc);
            crate::fd_limit::spawn_fd_monitor(limit, move |open, limit| {
                let svc = Arc::clone(&svc);
                tokio::spawn(async move {
                    let cfg = svc.config();
                    if cfg.get("enabled") != Some(&Value::Bool(true)) {
                        return;
                    }
                    let message = vm2_panel::notify::NotifyMessage {
                        kind: "fd_limit".into(),
                        title: "网关打开文件数接近上限".into(),
                        text: format!("当前 {open}，上限 {limit}。耗尽后会出现大面积失败。"),
                    };
                    let result = svc.dispatch(&cfg, &message).await;
                    if result.get("ok") != Some(&Value::Bool(true)) {
                        warn!(result = %result, "fd limit alert not delivered");
                    }
                });
            });
        }
        let routing_hooks = Arc::new(ProcessRoutingHooks::new(
            Arc::clone(&engine),
            Arc::clone(&wired.store),
            Arc::clone(&on_resync),
            Arc::clone(&cooldown_revalidator),
            routing_path.clone(),
        ));
        let mut routing_rt = RoutingRuntime::new(
            routing_path,
            routing_doc.clone(),
            Arc::clone(&routing_hooks) as Arc<dyn vm2_panel::routing::RoutingHooks>,
        );
        routing_rt.max_body_bytes = resolve_panel_max_body_bytes(&env_map, cfg.max_body_bytes);
        routing_rt.stream_idle_fallback_ms = vm2_core::config::env_stream_idle_fallback(&env_map);
        routing_rt.slot_capacity_default_enabled =
            vm2_slot::capacity::capacity_default_enabled(&slot_env(&env_map));
        routing_rt.usage = Some(Arc::clone(&usage_deps));
        routing_rt.notify = Some(Arc::clone(&notify_svc));
        let routing = Arc::new(routing_rt);
        let routing_for_live = Arc::clone(&routing);
        let live_routing: Arc<dyn Fn() -> Value + Send + Sync> =
            Arc::new(move || (*routing_for_live.current()).clone());

        // 4b. Request-log retention & lifetime account usage archive (`cp_wire::retention`).
        let retention = Arc::new(Retention::new(
            &env_map,
            vm2_store.clone(),
            &cfg.data_dir,
            cfg.routing_file.clone(),
        ));
        retention.set_config(&RetentionConfig::logging_patch(routing_doc.get("logging")));
        {
            let runtime = Arc::clone(&wired.store.runtime_view);
            let active = Arc::clone(&retention);
            usage_deps.log_limits.get_or_init(|| {
                Box::new(move || {
                    let cfg = active.config();
                    vm2_panel::usage::LogLimits {
                        retain_days: cfg.retain_days,
                        debug_retain_days: cfg.debug_retain_days,
                        max_mb: cfg.max_mb,
                        debug_body_chars: gateway_store::resolve_debug_body_chars(
                            runtime.routing().raw.get("logging"),
                        ),
                    }
                })
            });
        }

        // 5. Real `SlotPlane` (VmStore, SlotTrash, PgVmMirror, Docker Engine, ProxyService +
        //    ProxyExit + HostEgress, ClusterManager + LocalEgressSync, SlotIdentity, TrackerSink,
        //    HoldsWatchdog, EngineSlotRuntime, SlotLifecycle).
        let worker_health = Arc::new(WorkerHealthCache::default());
        let kernel_faults = Arc::new(KernelFaults::default());
        let slot_plane = Arc::new(
            crate::cp_wire::slots::assemble(SlotAssembleInputs {
                env: &env_map,
                project_root: cfg.project_root.clone(),
                data_dir: cfg.data_dir.clone(),
                store: &vm2_store,
                lifecycle_flusher: lifecycle_flusher.clone(),
                costs: Arc::clone(&wired.store.observability),
                sched: Arc::clone(&engine),
                role: Arc::clone(&role),
                on_resync: Arc::clone(&on_resync),
                leader: is_leader,
            })
            .await
            .unwrap_or_else(|e| panic!("failed to assemble Rust slot control plane: {e}")),
        );
        let vm_store = Arc::clone(&slot_plane.vm_store);
        let cluster = Arc::clone(&slot_plane.cluster);

        // 6. Real `HostPlane` attached to `SlotPlane` + model policy attachment.
        let slots_cache_for_tags = Arc::clone(&slots_cache_slot);
        let trigger_for_tags = Arc::clone(&trigger);
        let routing_for_persist = Arc::clone(&routing);
        let handle_for_persist = tokio_handle.clone();
        let policy_for_host = Arc::clone(&policy_store);
        let host_plane = Arc::new(
            crate::cp_wire::host::assemble(HostInputs {
                env: &env_map,
                project_root: cfg.project_root.clone(),
                store: &vm2_store,
                plane: &slot_plane,
                routing: Arc::clone(&live_routing),
                routing_file: cfg.routing_file.clone(),
                sched: Arc::clone(&engine),
                health: Arc::clone(&worker_health),
                codex_supervisor: Arc::clone(&codex_supervisor),
                model_policy_models: vm2_hostports::execution::ModelPolicyModels(Some(Arc::new(
                    move || Some(policy_for_host.claude_models()),
                ))),
                persist_patch: Some(Arc::new(move |patch: &Value| {
                    let rt = Arc::clone(&routing_for_persist);
                    let body = patch.clone();
                    let handle = handle_for_persist.clone();
                    tokio::task::block_in_place(move || {
                        handle.block_on(async move { rt.persist_patch(&body).await })
                    })
                })),
                tags_on_change: Some(Arc::new(move || {
                    if let Some(cache) = slots_cache_for_tags.get() {
                        cache.invalidate();
                    }
                    trigger_for_tags.trigger(&[]);
                })),
            })
            .await,
        );
        crate::cp_wire::catalog::attach(&policy_store, &host_plane);
        crate::cp_wire::host::attach(&slot_plane, &host_plane);

        let afo_store = Arc::clone(&host_plane.afo);
        let supplier_tags = Arc::clone(&host_plane.tags);

        // 6a. Unified host credentials service (cluster RFPUB + custom-erofs KVM + real wipe).
        let credentials = Arc::new(HostCredentialsService::new(
            cfg.project_root.clone(),
            Arc::clone(&vm_store),
            host_plane.node_runtime(),
        ));
        slot_plane.attach_refresh_publisher(credentials.refresh_publisher());

        // 6b. LiveSources (`WorkerHealthCache`, `KernelFaults`, `HostMemoryPressure`,
        //     `ClusterManager`) attached to `wiring.rs` 238 node-gate telemetry.
        let routing_for_mem = Arc::clone(&routing);
        let host_memory = HostMemoryPressure::new(
            Arc::new(move || {
                Arc::new(vm2_slot::json_bridge::from_serde(
                    &routing_for_mem.current(),
                ))
            }),
            Arc::new(read_local_meminfo),
            Arc::new(vm2_jobports::cluster::ClusterNodeHooks(Arc::clone(
                &cluster,
            ))),
            Arc::clone(&clock_fn),
        );
        if is_leader {
            host_memory.refresh();
        }
        let run_root = slot_plane.runtime.env.trimmed("KIN_SLOT_RUN_ROOT");
        let handover_for_foreign = Arc::clone(&handover);
        let live_sources = Arc::new(LiveSources {
            store: vm2_store.clone(),
            vm_store: Arc::clone(&vm_store),
            health: Arc::clone(&worker_health),
            faults: Arc::clone(&kernel_faults),
            host_memory: OnceLock::new(),
            cluster: Arc::clone(&cluster),
            foreign: Arc::new(move || handover_for_foreign.foreign_load()),
            run_root,
        });
        let _ = live_sources.host_memory.set(Arc::clone(&host_memory));
        wired.attach_live_sources(Arc::clone(&live_sources));
        wired.notify_topology_resync();

        // 6c. Real proxy probe loop (`cp_wire::probe::build`: HelperCheck + ClusterProbeNodes +
        //     uses_host_egress + on_cascade) attached to `SlotPlane` & `EngineSlotRuntime`.
        let panel_state_slot: Arc<OnceLock<PanelState>> = Arc::new(OnceLock::new());
        let trigger_for_probe = Arc::clone(&trigger);
        let panel_state_for_probe = Arc::clone(&panel_state_slot);
        let probe_on_change: ResyncCallback = Arc::new(move |_reason: &str| {
            trigger_for_probe.trigger(&["proxies"]);
            if let Some(ps) = panel_state_for_probe.get() {
                ps.pool_stream.notify_proxy_change();
            }
        });
        let _probe_loop = crate::cp_wire::probe::build(&slot_plane, &env_map, probe_on_change);

        // 7. P6Runtime + AccountQuotaBook (hydrated from PG) + Usage plane + PR #4294 Codex.
        let quota_flusher = QuotaFlusher::new(vm2_store.clone());
        let account_quota_book =
            AccountQuotaBook::with_store(Some(quota_flusher.clone()), vm2_store.clone());
        hydrate_account_book(&vm2_store, &account_quota_book).await;
        let codex_cred = Arc::new(
            GatewaySlotCredRuntime::new(
                cfg.project_root.clone(),
                Arc::clone(&vm_store),
                Arc::clone(&routing),
                Arc::clone(&engine),
                Arc::clone(&codex_supervisor),
                Arc::clone(&wired.store),
                wired.topology_resync_wake(),
                Arc::clone(&supplier_tags),
            )
            .with_codex_per_slot_refresher(Arc::clone(&wired.codex_per_slot_refresher)),
        );
        wired
            .dataplane
            .failover
            .set_siwc_provider(Arc::new(codex_cred.siwc()));
        wired
            .dataplane
            .failover
            .codex_client()
            .set_identity_sync(codex_cred.clone());
        let update_degraded = wired.degraded_update_callback();
        let p6_runtime = P6Runtime::new(P6Inputs {
            update_degraded: Arc::clone(&update_degraded),
            slots: Arc::clone(&slot_plane),
            host: Arc::clone(&host_plane),
            engine: Arc::clone(&engine),
            on_resync: Arc::clone(&on_resync),
            store: vm2_store.clone(),
            quota: Arc::clone(&account_quota_book),
            quota_flusher: quota_flusher.clone(),
            credentials: Arc::clone(&credentials),
            codex_cred: Arc::clone(&codex_cred),
            gpt_policy: Arc::clone(&gpt_policy),
            crs_mock,
        });
        let mut extensions = crate::extensions::ExtBuilder::default();
        let ports = Arc::new(crate::extensions::HostPorts {
            slots: slot_plane.clone(),
            host: host_plane.clone(),
            runtime: p6_runtime.clone(),
            store: vm2_store.clone(),
            engine: engine.clone(),
            role: role.clone(),
            data_dir: cfg.data_dir.clone(),
            gemini: Default::default(),
        });
        crate::extensions::install(&mut extensions, ports.clone());
        if let Some(scope) = extensions.scope.take() {
            wired.store.runtime_view.overlay.get_or_init(|| scope);
        }
        if let Some(policy) = extensions.lifecycle.take() {
            slot_plane.lifecycle.policy.get_or_init(|| policy);
        }
        if let Some(policy) = extensions.eligibility.take() {
            slot_plane.proxies.ctl.lock().await.pool.pool.eligibility = Some(policy);
        }
        let usage_plane = p6_runtime.usage_plane();
        p6_runtime.attach_official_cc_hooks();

        // 7b. #4016: passive Anthropic quota windows from the Rust dataplane → account book
        //     (+ `QuotaFlusher` → PG) → panel `event: quota` feed (attached once the panel
        //     exists). After a restart the persisted windows re-enter the scheduler gate.
        let quota_feed = crate::cp_wire::quota_feed::QuotaFeed::new(Arc::new(
            crate::cp_wire::quota_feed::RuntimeQuotaSource {
                rt: Arc::clone(&p6_runtime),
            },
        ));
        let _ = p6_runtime.quota_feed.set(Arc::clone(&quota_feed));
        {
            let rt = Arc::clone(&p6_runtime);
            wired.attach_anthropic_quota_sink(Arc::new(move |ev| {
                crate::cp_wire::quota_feed::ingest_passive(&rt, &ev);
            }));
        }
        seed_scheduler_quota(&engine, &account_quota_book);
        // The Rust topology owner seeds Codex nodes as they become configured (including
        // retries, late imports, and account switches). Keep the deferred startup seed when
        // running without the in-process Rust topology controller.
        if wired.topology_resync_wake().is_none() {
            let seed = seed_scheduler_codex_quota_when_topology_ready(
                Arc::clone(&engine),
                Arc::clone(&wired.store.scheduler_store),
                vm_store.vms_dir(),
            );
            if scheduler_topology_applied(&engine) {
                seed.await;
            } else {
                info!("[quota] no scheduler topology yet; Codex seed deferred to the first sync");
                tokio::spawn(seed);
            }
        }
        let _ = routing_hooks.usage_plane.set(Arc::clone(&usage_plane));
        {
            let uc = Arc::clone(&usage_plane.cache);
            *usage_deps.usage_cache_stats.write() = Some(Arc::new(move || uc.stats()));
        }

        // 8. Shared `BillingStats` + `PanelShopAuth` + full `GeminiPlane` (`cp_wire::gemini`).
        let billing = vm2_panel::billing_stats::BillingStats::new(Arc::clone(&usage_deps));
        let _ = p6_runtime.billing.set(Arc::clone(&billing));
        {
            let usage = Arc::downgrade(&usage_deps);
            let bill = Arc::downgrade(&billing);
            *retention.on_cleaned.write() = Some(Arc::new(move |res: &Value| {
                let Some(u) = usage.upgrade() else {
                    return;
                };
                if res.get("usage_logs").and_then(Value::as_i64).unwrap_or(0) > 0 {
                    for ns in vm2_panel::aggregator::INVALIDATE_NAMESPACES {
                        u.cache.invalidate_namespace(ns);
                    }
                    if let Some(b) = bill.upgrade() {
                        b.invalidate();
                    }
                    u.agg.mark_dirty();
                }
            }));
        }
        {
            let vm_store_b = Arc::clone(&vm_store);
            let root_b = cfg.project_root.clone();
            billing.set_slot_accounts(Arc::new(move || {
                scan_vm_records(&vm_store_b.vms_dir())
                    .0
                    .into_iter()
                    .map(|(id, vm)| {
                        let v = vm_value(&vm);
                        let acc = slot_account_id(&v, &root_b, &id);
                        (id, acc)
                    })
                    .collect()
            }));
        }
        let shop_auth = build_shop_auth(&env_map, &vm2_store);
        let gemini_plane = Arc::new(
            crate::cp_wire::gemini::build(GeminiInputs {
                supplier_tags: extensions.gemini_tags.take(),
                env: &env_map,
                project_root: cfg.project_root.clone(),
                data_dir: cfg.data_dir.clone(),
                listen_host: cfg.listen_host.clone(),
                listen_port: cfg.listen_port,
                public_base_url: public_base_url.clone(),
                api_key: master_api_key.clone(),
                store: vm2_store.clone(),
                gateway_store: Arc::clone(&wired.store),
                slots: Arc::clone(&slot_plane),
                host: Arc::clone(&host_plane),
                engine: Arc::clone(&engine),
                on_resync: wired.gemini_resync_callback(Arc::clone(&on_resync)),
                routing: Arc::clone(&live_routing),
                policy_store: Arc::clone(&policy_store),
                loopback_router: loopback_router.clone(),
                panel_state: Arc::clone(&panel_state_slot),
                billing: Arc::clone(&billing),
                shop_auth: Some(Arc::clone(&shop_auth)),
            })
            .await,
        );
        gemini_plane.panel.set_model_test_leader(is_leader);
        #[cfg(unix)]
        wired.attach_gemini_panel(&gemini_plane);
        ports
            .gemini
            .get_or_init(|| Arc::downgrade(&gemini_plane.host));
        let gemini_terminal = Arc::clone(&gemini_plane.terminal);

        let jev_builtins =
            gateway_risk::load_jev_builtins_graceful(&cfg.project_root, &cfg.data_dir);
        let jev_client = Arc::clone(wired.vm2_risk_engine().jev_client());
        let http_direct = ReqwestClient::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| ReqwestClient::new());

        let cp_routes_state = Arc::new(CpRoutesState {
            project_root: cfg.project_root.clone(),
            data_dir: cfg.data_dir.clone(),
            public_base_url: public_base_url.clone(),
            vm2_store: vm2_store.clone(),
            gateway_store: Arc::clone(&wired.store),
            vm_store: Arc::clone(&vm_store),
            routing: Arc::clone(&routing),
            policy_store: Arc::clone(&policy_store),
            gpt_policy: Arc::clone(&gpt_policy),
            credentials: Arc::clone(&credentials),
            cluster: Arc::clone(&cluster),
            engine: Arc::clone(&engine),
            jev_builtins: Arc::clone(&jev_builtins),
            jev_client: Arc::clone(&jev_client),
            resync_wake: wired.topology_resync_wake(),
            http_direct: http_direct.clone(),
            codex_supervisor: Arc::clone(&codex_supervisor),
            codex_per_slot_refresher: Arc::clone(&wired.codex_per_slot_refresher),
            desktop: Some(Arc::clone(&host_plane.desktop)),
            handover: Arc::clone(&handover),
            cooldown_revalidator: Arc::clone(&cooldown_revalidator),
            supplier_tags: Arc::clone(&host_plane.tags),
            slots_list_cache: Some(Arc::clone(&slots_cache_slot)),
        });
        CodexCooldownRevalidator::attach(&cp_routes_state);
        // `buildProbeOne`'s GPT branch (panel probe, probe-all, usage-probe monitor) runs the
        // same `queryOpenaiQuota(rotate)` hop as `openai-quota/refresh`.
        {
            let cp = Arc::clone(&cp_routes_state);
            let _ = usage_plane
                .host
                .codex_quota
                .set(Arc::new(move |vm_id: String| {
                    let cp = Arc::clone(&cp);
                    Box::pin(async move {
                        crate::cp_routes::vm_codex::query_openai_quota_for_slot(&cp, &vm_id).await
                    })
                }));
        }

        // 9. Scheduler event hub, `GateRebuild` mutation observer, `LateMonitors`, and full
        //    `cp_wire::panel::build` assembly.
        let sched_hub = Arc::new(SchedulerEventHub::new(engine.health().epoch.to_string()));
        let event_bridge = spawn_event_forwarder(
            &tokio_handle,
            Arc::clone(&engine),
            Arc::clone(&sched_hub),
            Some(Arc::clone(&panel_state_slot)),
        );
        let late_monitors = Arc::new(LateMonitors::default());
        let integration_cache_invalidator: Arc<OnceLock<Arc<dyn Fn() + Send + Sync>>> =
            Arc::new(OnceLock::new());
        let late_plugins = Arc::new(LatePlugins::default());
        let gate_rebuild = Arc::new(
            GateRebuild::new(
                Arc::new(GatewayMutationObserver {
                    trigger: Arc::clone(&trigger),
                    invalidate_integration_cache: Arc::clone(&integration_cache_invalidator),
                    billing: Some(Arc::clone(&billing)),
                }),
                Arc::clone(&wired.store),
                wired.vm2_risk_engine(),
            )
            .with_store(vm2_store.clone()),
        );
        let database_url = cfg
            .database_url
            .clone()
            .or_else(|| env_map.get("VM2API_DATABASE_URL").map(str::to_owned))
            .unwrap_or_default();
        let pg_notify_active = !database_url.is_empty();

        let remediation_rt = crate::cp_wire::remediation::RemediationRuntime::new(
            vm2_store.clone(),
            Arc::clone(&engine),
            Arc::clone(&gemini_plane),
            Arc::clone(&notify_svc),
            Arc::clone(&notify_backend),
            Arc::clone(&on_resync),
            public_base_url.clone(),
            {
                let runtime = Arc::clone(&wired.store.runtime_view);
                Arc::new(move || runtime.routing().raw.clone())
            },
        );

        let client_release_tracker =
            Arc::new(crate::cp_wire::client_releases::ClientReleaseTracker::new(
                wired.vm2_risk_engine().client_releases(),
            ));
        let _ = routing_hooks
            .client_releases
            .set(Arc::clone(&client_release_tracker));

        let panel_parts = crate::cp_wire::panel::build(PanelInputs {
            extension: extensions.panel.take(),
            // A process can verify local route ownership, but only the operator can
            // attest that legacy ingress has been drained across the entire fleet.
            image_keys: (env_map.get("KIN_IMAGE_KEY_FLEET_VERSION") == Some("1")
                && !cfg.external_topology)
                .then(|| wired.dataplane.clone()),
            env: &env_map,
            project_root: cfg.project_root.clone(),
            data_dir: cfg.data_dir.clone(),
            config_root,
            public_base_url: public_base_url.clone(),
            database_url,
            max_body_bytes: cfg.max_body_bytes,
            store: vm2_store.clone(),
            gateway_store: Arc::clone(&wired.store),
            slots: Arc::clone(&slot_plane),
            host: Arc::clone(&host_plane),
            engine: Arc::clone(&engine),
            role: Arc::clone(&role),
            on_resync: Arc::clone(&on_resync),
            restoring,
            routing: Arc::clone(&routing),
            routing_doc,
            live_routing: Arc::clone(&live_routing),
            notify: Arc::clone(&notify_svc),
            usage: Arc::clone(&usage_deps),
            p6r: Arc::clone(&p6_runtime),
            policy_store: Arc::clone(&policy_store),
            gpt_policy: Arc::clone(&gpt_policy),
            credentials: Arc::clone(&credentials),
            price_catalog: Arc::clone(&wired.price_catalog),
            spec_registry: Arc::clone(&wired.spec_registry),
            client_releases: Some(Arc::clone(&client_release_tracker)),
            host_memory: Arc::clone(&host_memory),
            risk: Arc::clone(wired.vm2_risk_engine().writer()),
            distill_factory: Some(wired.vm2_risk_engine().distill_factory().clone()),
            jev_builtins,
            jev_runtime: jev_client,
            jev_models: Arc::new(GatewayJevModelLister::new(http_direct.clone())),
            mutations: gate_rebuild,
            gemini_panel: Arc::clone(&gemini_plane.panel),
            gemini_host: Arc::clone(&gemini_plane.host),
            gemini_terminal: Arc::clone(&gemini_terminal),
            gemini_prefs: Some(Arc::clone(&gemini_plane.prefs)),
            gemini_shop: gemini_plane.shop.clone(),
            billing,
            shop_auth,
            monitors: Arc::clone(&late_monitors),
            plugins: Arc::clone(&late_plugins),
            panel_state_slot,
            cp_routes_state: Arc::clone(&cp_routes_state),
            sched_events: Arc::clone(&sched_hub),
            pg_notify_active,
            remediation_recovery: Some(Arc::clone(&remediation_rt)
                as Arc<dyn vm2_panel::handlers::remediation::RemediationRecoveryHook>),
        });

        // 9b. Build monitors (`WarmupMonitor`, `VmTestScheduleRunner`, `HealthProbeMonitor`,
        //     `InProcessChat` loopback) and wire late-bound hooks into panel, P6Runtime,
        //     ProcessRoutingHooks, SlotPlane, and FullReload.
        let monitors = Arc::new(
            crate::cp_wire::monitors::build(MonitorInputs {
                plane: Arc::clone(&slot_plane),
                routing: Arc::clone(&live_routing),
                loopback_router,
                api_key: master_api_key.unwrap_or_default(),
                quota: Arc::clone(&account_quota_book),
                engine: Arc::clone(&engine),
                on_resync: Arc::clone(&on_resync),
                store: vm2_store.clone(),
                policy: Arc::clone(&policy_store),
                gpt_policy: Arc::clone(&gpt_policy),
                data_dir: cfg.data_dir.clone(),
                http_client: http_direct,
            })
            .await,
        );
        let _ = p6_runtime.test_chat.set(monitors.shared.clone());
        let health = Arc::downgrade(&monitors.health);
        let _ = wired.dataplane.failover.live_probe.set(Arc::new(
            move |headers, body, protocol, official, model| {
                let Some(monitor) = health.upgrade() else {
                    return Ok(None);
                };
                let decision = monitor.decide_protocol(headers, body, official, protocol, model);
                if decision.action == "fail" {
                    return Err(());
                }
                if decision.source != Some("snapshot") {
                    return Ok(None);
                }
                let Some(snapshot) = decision.snapshot else {
                    return Ok(None);
                };
                let Some(text) = snapshot["text"].as_str().filter(|s| !s.is_empty()) else {
                    return Ok(None);
                };
                Ok(Some(gateway_proto::health_probe::HealthProbeDecision {
                    platform: vm2_monitors::health_probe::health_platform(model),
                    model: model.to_owned(),
                    reply_text: text.to_owned(),
                    input_tokens: snapshot["usage"]["input_tokens"]
                        .as_u64()
                        .unwrap_or_default(),
                    output_tokens: snapshot["usage"]["output_tokens"]
                        .as_u64()
                        .unwrap_or_default(),
                }))
            },
        ));
        let _ = p6_runtime.monitors.set(Arc::clone(&late_monitors));
        // Wire Claude auth_dead / ban observations into same-/24 subnet cascade alerting & pausing.
        {
            let proxies_weak = Arc::downgrade(&slot_plane.proxies);
            let engine_weak = Arc::downgrade(&engine);
            let cascade_cfg = scheduler_core::SubnetCascadeConfig::from_env();
            let _ = wired.dataplane.failover.claude_auth_dead_hook.set(Arc::new(
                move |node_key, reason| {
                    let Some(dead_vm_id) = node_key.as_str().strip_prefix("claude_vm:") else {
                        return;
                    };
                    let (Some(proxies), Some(eng)) =
                        (proxies_weak.upgrade(), engine_weak.upgrade())
                    else {
                        return;
                    };
                    let copy = proxies.cached_copy();
                    let snap = eng.config_snapshot();
                    let mut dead_proxy_id: Option<String> = None;
                    let mut dead_subnet: Option<String> = None;
                    let mut live_peers: Vec<(String, String)> = Vec::new();
                    for row in &copy.rows {
                        let pid = row
                            .get("id")
                            .map(vm2_slot::jscompat_local::json::JsValue::to_js_string);
                        let rv =
                            serde_json::Value::Object(vm2_slot::json_bridge::obj_to_serde(row));
                        let Some(subnet) = vm2_slot::proxy_risk::proxy_slash24(&rv) else {
                            continue;
                        };
                        for vm_id in vm2_slot::exit::bound_vm_ids_of(row) {
                            if vm_id == dead_vm_id {
                                dead_proxy_id = pid.clone();
                                dead_subnet = Some(subnet.clone());
                            } else if snap.get_node(&format!("claude_vm:{vm_id}")).is_some() {
                                // Only track Claude slots as cascade peers; never pollute with Codex/Gemini slots.
                                live_peers.push((vm_id, subnet.clone()));
                            }
                        }
                    }
                    let Some(subnet) = dead_subnet else {
                        return;
                    };
                    let now_ms = eng.now_ms();
                    let breaker_tripped = eng.is_claude_fleet_breaker_tripped();
                    let alert = vm2_slot::proxy_risk::build_subnet_cascade_alert(
                        dead_vm_id,
                        dead_proxy_id.as_deref(),
                        &subnet,
                        &live_peers,
                        !cascade_cfg.dry_run && !breaker_tripped,
                    );
                    let peer_node_keys: Vec<String> = alert
                        .as_ref()
                        .map(|a| {
                            a.affected_vm_ids
                                .iter()
                                .map(|id| format!("claude_vm:{id}"))
                                .collect()
                        })
                        .unwrap_or_default();
                    // Always record the ban first even when there are currently 0 live peers so
                    // 24h subnet ban counts are never lost.
                    let outcome = eng.handle_claude_subnet_cascade(
                        node_key.as_str(),
                        &subnet,
                        &peer_node_keys,
                        now_ms,
                        &cascade_cfg,
                    );
                    if let Some(alert) = alert {
                        tracing::warn!(
                            target: "subnet_cascade",
                            event_type = alert.event_type,
                            severity = alert.severity,
                            reason,
                            dead_vm_id = %alert.dead_vm_id,
                            dead_proxy_id = ?alert.dead_proxy_id,
                            subnet = %alert.subnet,
                            affected_vm_ids = ?alert.affected_vm_ids,
                            ban_count_24h = outcome.ban_count_24h,
                            fleet_breaker_tripped = outcome.fleet_breaker_tripped,
                            dry_run = outcome.dry_run,
                            paused_node_keys = ?outcome.paused_node_keys,
                            "evaluated Claude same-/24 subnet cascade"
                        );
                    } else {
                        tracing::info!(
                            target: "subnet_cascade",
                            reason,
                            dead_vm_id,
                            dead_proxy_id = ?dead_proxy_id,
                            subnet = %subnet,
                            ban_count_24h = outcome.ban_count_24h,
                            fleet_breaker_tripped = outcome.fleet_breaker_tripped,
                            "recorded Claude /24 ban with no surviving Claude peers"
                        );
                    }
                },
            ));
        }
        late_monitors.attach(Arc::new(PanelMonitors {
            monitors: Arc::clone(&monitors),
            routing: Arc::clone(&live_routing),
            policy: Arc::clone(&policy_store),
            gpt_policy: Arc::clone(&gpt_policy),
        }));
        let _ = routing_hooks.monitors.set(Arc::clone(&late_monitors));
        let _ = routing_hooks.deps.set(HotDeps {
            failover: Arc::downgrade(&wired.dataplane.failover),
            slots: Arc::clone(&slot_plane),
            host: Arc::clone(&host_plane),
            p6r: Arc::clone(&p6_runtime),
            retention: Arc::clone(&retention),
            gemini_host: Arc::clone(&gemini_plane.host),
            routing: Arc::clone(&routing),
        });
        *slot_plane.panel_port.schedule.write() = Some(Arc::clone(&monitors.schedule));

        // Attach backup restore full-reload + RestoreHot hook.
        *panel_parts.backup.on_restored.write() = Some(Arc::new(FullReload {
            store: vm2_store.clone(),
            gateway_store: Arc::clone(&wired.store),
            plane: Arc::clone(&slot_plane),
            host: Arc::clone(&host_plane),
            routing: Arc::clone(&routing),
            on_resync: Arc::clone(&on_resync),
            reloads: Arc::new(AtomicU64::new(0)),
            hot: Some(Arc::new(RestoreHot {
                routing: Arc::clone(&routing),
                hooks: Arc::clone(&routing_hooks),
                retention: Arc::clone(&retention),
                gateway_store: Arc::clone(&wired.store),
                risk_engine: wired.vm2_risk_engine(),
            })),
            plugins: Arc::clone(&late_plugins),
        }));

        if let Some(ref svc) = panel_parts.state.slots {
            let _ = slots_cache_slot.set(Arc::clone(&svc.list_cache));
        }

        let plugin_world = Arc::new(GatewayOpenAiDegradedWorld {
            slots: Arc::clone(&slot_plane),
            update_degraded,
            update_image_policy: wired.degraded_image_policy_callback(),
            monitors_shared: monitors.shared.clone(),
            patch_runtime: panel_parts
                .state
                .slots
                .as_ref()
                .and_then(|s| s.patch_runtime.clone()),
            cp_routes: Arc::clone(&cp_routes_state),
            store: vm2_store.clone(),
            on_resync: Arc::clone(&on_resync),
            list_cache: panel_parts
                .state
                .slots
                .as_ref()
                .map(|s| Arc::clone(&s.list_cache)),
        });
        let gateway_plugins = Arc::new(GatewayPlugins::new(
            plugin_world,
            Arc::new(crate::cp_wire::plugins::GatewayTranslationWorld {
                store: vm2_store.clone(),
            }),
            Arc::clone(&wired.translation),
            Arc::clone(&wired.thinking_sig_cipher),
            cfg.data_dir.clone(),
            Arc::clone(&live_routing),
        ));
        gateway_plugins.load_translation(false).await;
        gateway_plugins.load_thinking_signature(false).await;
        late_plugins.attach(Arc::clone(&gateway_plugins));
        wired.attach_codex_degraded_monitor(Arc::clone(&gateway_plugins.openai_degraded));

        let panel_state = panel_parts.state;
        quota_feed.attach(Arc::new(crate::cp_wire::quota_feed::PanelQuotaSink {
            panel: panel_state.clone(),
        }));
        panel_state
            .lifecycle
            .set_role(panel_role_from_gateway(initial_gw_role));
        let router = panel_parts.router;

        // 10. Complete Leader-gated background job runner (`vm2-jobs`):
        //     S9/S9b/S9c/PROBE slot loops + CRAG shop + 4 Gemini loops + usage-probe-monitor +
        //     dashboard aggregator + backup scheduler + cluster jobs + lifecycle flush + slot
        //     trash + PG delete retry + request-log-retention + notify-monitor (PR #4288) +
        //     codex-cooldown-revalidation (PR #4294). Scheduler drain/topology/upkeep remain
        //     exclusively owned by `wiring.rs` & `scheduler-daemon`.
        let jobs = JobRunner::new(tokio_handle, role.subscribe(), Duration::from_secs(2));
        crate::extensions::ExtBuilder::register_jobs(panel_state.extension.as_deref(), &jobs);
        let s9_registered = crate::cp_wire::jobs::register(
            &jobs,
            JobRegisterInputs {
                env: &env_map,
                role: Arc::clone(&role),
                slots: Arc::clone(&slot_plane),
                host: Arc::clone(&host_plane),
                engine: Arc::clone(&engine),
                store: vm2_store.clone(),
                gateway_store: Arc::clone(&wired.store),
                price_catalog: Arc::clone(&wired.price_catalog),
                live_sources: Arc::clone(&live_sources),
                host_memory: Arc::clone(&host_memory),
                live_routing,
                panel_state: &panel_state,
                usage_deps: Arc::clone(&usage_deps),
                usage_plane,
                codex_cred,
                backup: Arc::clone(&panel_parts.backup),
                shop: panel_parts.shop.clone(),
                gemini_plane: &gemini_plane,
                monitors: Arc::clone(&monitors),
                lifecycle_flusher: lifecycle_flusher.clone(),
                quota_flusher: quota_flusher.clone(),
                crs_mock,
            },
        );

        // Request-log retention & lifetime account usage archive (Leader-only).
        crate::cp_wire::retention::register(&jobs, Arc::clone(&retention));

        // Pool notify monitor (`notify-monitor`, PR #4288).
        let notify_monitor = Arc::new(NotifyMonitor::new(
            &notify_svc.config(),
            Arc::new(ProcessPorts {
                store: vm2_store.clone(),
                p10: panel_state.p10.clone(),
                p8: panel_state.p8.clone(),
                crag_cache: parking_lot::Mutex::new(None),
                notify: Arc::clone(&notify_backend),
                started: std::time::Instant::now(),
                data_dir: cfg.data_dir.to_string_lossy().into_owned(),
                cpu: parking_lot::Mutex::new(None),
            }),
            Some(Arc::new(PgAudit {
                repo: vm2_store.notify_audit(),
            })),
            public_base_url.as_deref().unwrap_or(""),
        ));
        notify_backend.attach(notify_monitor);
        crate::cp_wire::notify::register(&jobs, Arc::clone(&notify_backend));

        // `#4190` Codex quota cooldown out-of-band revalidation (PR #4294).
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

        // Built-in panel plugins (`plugin-openai-degraded`).
        crate::cp_wire::plugins::register_jobs(&jobs, Arc::clone(&gateway_plugins));

        // Client release tracker (`routing.compatibility.client_version_gate`):
        // polls official Claude CLI & Desktop latest releases off the request hot path.
        let cr_tracker = Arc::clone(&client_release_tracker);
        let cr_routing = Arc::clone(&routing);
        jobs.register(
            JobSpec::leader("client-release-tracker", Duration::from_secs(30))
                .initial_delay(Duration::from_secs(2))
                .timeout(Duration::from_secs(30)),
            job(move |_ctx| {
                let tracker = Arc::clone(&cr_tracker);
                let rt = Arc::clone(&cr_routing);
                async move {
                    let doc = rt.current();
                    let _ = tracker.maybe_refresh(&doc).await;
                    Ok(JobOutcome::Done)
                }
            }),
        );

        // Account remediation reconciler (30s), AFO sync outbox dispatcher (5s),
        // and safe resource reaper (hourly) — all Leader-only.
        crate::cp_wire::remediation::register_jobs(&jobs, Arc::clone(&remediation_rt));

        let all_job_names = jobs.names();
        jobs.start();

        if is_leader {
            let local_codex_vms = collect_local_codex_vms(&vm_store);
            spawn_startup_shared_reconcile(
                Arc::clone(&codex_supervisor),
                local_codex_vms,
                (*routing.current()).clone(),
            );
            tokio::spawn(startup_per_slot_recovery(
                Arc::clone(&codex_supervisor),
                Arc::clone(&slot_plane.lifecycle),
                Arc::clone(&handover),
                ReaderTimings::default(),
            ));
        }

        let mut integration = IntegrationRuntime::new(
            vm2_store.clone(),
            Arc::clone(&afo_store),
            router.clone(),
            public_base_url.clone(),
        );
        extensions.attach_integration(&mut integration);
        integration.extension = Some(Arc::new(
            crate::cp_wire::remediation::RemediationIntegrationExt {
                inner: integration.extension.take(),
            },
        ));
        let clear_lists = integration.read_cache_invalidator();
        gemini_plane
            .panel
            .on_inventory_invalidated(clear_lists.clone());
        let inventory = Arc::downgrade(&gemini_plane.panel);
        let _ = integration_cache_invalidator.set(Arc::new(move || {
            if let Some(panel) = inventory.upgrade() {
                panel.invalidate_inventory_cache(None);
            } else {
                clear_lists();
            }
        }));

        info!(
            role = ?initial_gw_role,
            s9_jobs = s9_registered.len(),
            total_jobs = all_job_names.len(),
            jobs = ?all_job_names,
            "in-process Rust control plane mounted (monitors + test-chat/count-tokens loopback + full Gemini plane/4 loops + hot routing + proxy probe + retention archive + Leader JobRunner)"
        );

        let rt = Arc::new(Self {
            router,
            integration,
            panel_state,
            vm2_store,
            role,
            jobs,
            slots: slot_plane,
            host: host_plane,
            gemini_plane,
            monitors,
            retention,
            quota_flusher,
            account_quota_book,
            scheduler_store: Arc::clone(&wired.store.scheduler_store),
            engine: Arc::clone(&engine),
            lifecycle_flusher,
            cluster,
            credentials,
            codex_supervisor,
            vm_store,
            routing,
            handover,
            live_sources,
            host_memory,
            crs_mock,
            gemini_terminal,
            web_dist: WebDistServer::new(&cfg.project_root, public_base_url),
            event_bridge: parking_lot::Mutex::new(Some(event_bridge)),
            _usage_log_bridge: usage_log_bridge,
            activation_tasks: parking_lot::Mutex::new(Vec::new()),
            plugins: gateway_plugins,
        });

        // 11. Leader cold-start activation hooks (`panelwb::boot`, `local-egress`, `cluster` +
        //     `restore_slot_relays`, `crag` `subscription.recover(false)`, `panel-vms-prewarm`).
        if is_leader {
            rt.spawn_leader_activation_tasks(true);
            // A blue/green install has no post-upgrade `fleet-services` run; a colour that
            // boots as leader (`bg-deploy.sh --restart`) refreshes its helpers here.
            if rt.handover.bluegreen_enabled() {
                rt.spawn_egress_refresh();
            }
        }

        rt
    }

    /// Not an activation task: a demotion must not abort a rebuild halfway.
    fn spawn_egress_refresh(&self) {
        let egress = Arc::clone(&self.slots.egress_runner);
        tokio::spawn(async move {
            let report = egress.refresh_helpers().await;
            // `bg-deploy.sh` waits for this message and copies the line into its deploy log.
            if report["ok"] == true {
                info!(report = %report, "[egress] exit helper refresh finished");
            } else {
                warn!(report = %report, "[egress] exit helper refresh finished with a failure");
            }
        });
    }

    fn spawn_leader_activation_tasks(&self, start_cluster: bool) {
        let mut handles = self.activation_tasks.lock();
        for h in handles.drain(..) {
            h.abort();
        }

        let boot_store = self.vm2_store.clone();
        let boot_state = self.panel_state.clone();
        let boot_slots = Arc::clone(&self.slots);
        handles.push(tokio::spawn(async move {
            // Before the owner backfill, which goes by the slot's current owner.
            boot_slots
                .owner_changes
                .reconcile(&boot_slots.records())
                .await;
            crate::cp_wire::panelwb::boot(&boot_store, &boot_state).await;
        }));

        let local_egress = Arc::clone(&self.slots.local_egress);
        handles.push(tokio::spawn(async move {
            local_egress.run().await;
        }));

        if start_cluster {
            let cluster = Arc::clone(&self.cluster);
            handles.push(tokio::spawn(async move {
                if let Err(e) = cluster.start().await {
                    warn!(error = %e, "[cluster] start failed");
                }
                cluster.restore_slot_relays().await;
            }));
        }

        if !self.crs_mock {
            let subscription = Arc::clone(&self.host.subscription);
            handles.push(tokio::spawn(async move {
                if let Err(e) = subscription.recover(false).await {
                    warn!(
                        target: "crag-subscription",
                        code = %e.code,
                        "startup recovery deferred; use the administrator panel to retry"
                    );
                }
            }));
        }

        let role = Arc::clone(&self.role);
        let slots_svc = self.panel_state.slots.clone();
        handles.push(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            if !role.is_leader() {
                return;
            }
            let Some(svc) = slots_svc else {
                return;
            };
            let t0 = std::time::Instant::now();
            let ok = prewarm_admin_list(&svc).await;
            info!(
                ok,
                ms = t0.elapsed().as_millis() as u64,
                "[panel] /api/panel/vms prewarmed"
            );
        }));
    }

    pub fn live_sources(&self) -> &Arc<LiveSources> {
        &self.live_sources
    }

    pub fn retention(&self) -> &Arc<Retention> {
        &self.retention
    }

    pub async fn dispatch_integration(&self, req: Request) -> Response {
        self.integration.dispatch(req).await
    }

    pub fn credentials(&self) -> &Arc<HostCredentialsService> {
        &self.credentials
    }

    pub async fn try_serve_web_dist(
        &self,
        method: &http::Method,
        path: &str,
        headers: &HeaderMap,
    ) -> Option<Response> {
        self.web_dist.try_serve(method, path, headers).await
    }

    pub fn owns_extension_path(&self, path: &str) -> bool {
        self.panel_state
            .extension
            .as_ref()
            .is_some_and(|e| e.owns_path(path))
    }

    pub async fn dispatch_http(&self, req: Request) -> Response {
        let path = req.uri().path().to_owned();
        if vm2_panel::is_panel_path(&path) || self.owns_extension_path(&path) {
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

    pub async fn dispatch_ws(&self, req: Request) -> Response {
        match self.router.clone().oneshot(req).await {
            Ok(resp) => resp,
            Err(infallible) => match infallible {},
        }
    }

    pub fn stop_leader_jobs_for_handover(&self) -> Vec<&'static str> {
        for (id, model) in self.gemini_plane.panel.set_model_test_leader(false) {
            self.engine
                .request_gemini_recheck(&format!("gemini_env:{id}"), &model);
        }
        self.cluster.set_leader(false);
        self.panel_state.lifecycle.set_role(HandoverRole::Draining);
        self.role.stop_leader_jobs();
        for h in self.activation_tasks.lock().drain(..) {
            h.abort();
        }
        let cancelled = self.jobs.cancel_leader_runs();
        if !cancelled.is_empty() {
            info!(jobs = ?cancelled, "[handover] cancelled in-flight leader jobs");
        }
        cancelled
    }

    pub async fn wait_must_finish_jobs(&self, timeout: Duration) -> (bool, Vec<&'static str>) {
        let finished = self.jobs.wait_must_finish(timeout).await;
        let running = if finished {
            Vec::new()
        } else {
            self.jobs.must_finish_running()
        };
        (finished, running)
    }

    pub async fn finish_handover_demote(&self) {
        self.role.set_role(Vm2Role::Draining);
        self.cluster.demote(false).await;
        crate::cp_wire::jobs::flush_quota_on_demote(&self.quota_flusher).await;
        let _ = crate::cp_wire::slots::flush_lifecycles(
            &self.slots.tracker,
            &crate::cp_wire::slots::FlusherLifecycleStore(self.lifecycle_flusher.clone()),
        )
        .await;
        self.host.flush_stores().await;
        self.gemini_plane.flush_stores().await;
        self.plugins.flush_thinking_signature_stats().await;
        self.panel_state.streams.close_all();
        self.gemini_terminal.close();
        info!(
            "Rust control plane demoted for blue-green handover (SSE + terminal WS closed 1001, stores flushed, relays demoted)"
        );
    }

    pub async fn promote_to_leader(&self) -> Result<(), String> {
        self.role.set_overlap(true);
        self.role.set_role(Vm2Role::Leader);
        self.panel_state.lifecycle.set_role(HandoverRole::Leader);
        self.host.reload_stores().await;
        // The panel's settings may have changed (in PG) since this standby booted: plugins
        // re-read their rows before they start serving traffic as the Leader. A read that
        // fails or times out disables the plugin rather than letting the standby's stale
        // settings keep translating (review 3.2).
        self.plugins.load_translation(true).await;
        self.plugins.load_thinking_signature(true).await;
        self.gemini_plane.reload_stores(&self.vm2_store).await;
        // The old leader flushed its account rows during demote: pick them up so the first
        // passive snapshot does not queue this standby's boot-time copy back over PG (#4016).
        hydrate_account_book(&self.vm2_store, &self.account_quota_book).await;
        reseed_scheduler_quota_on_promotion(
            &self.engine,
            &self.account_quota_book,
            &self.scheduler_store,
            &self.vm_store.vms_dir(),
        )
        .await;
        self.monitors.schedule.reload();
        let local_codex_vms = collect_local_codex_vms(&self.vm_store);
        let routing = (*self.routing.current()).clone();
        let activation = async {
            if self.handover.bluegreen_enabled()
                && self.codex_supervisor.mode() == crate::codex_supervisor::CodexKernelMode::Shared
                && !local_codex_vms.is_empty()
                && std::env::var("KIN_CRS_MOCK").as_deref() != Ok("1")
            {
                let result = self
                    .codex_supervisor
                    .reconcile_shared_codex_accounts_verified(&local_codex_vms, &routing, 3)
                    .await;
                if !result.ok {
                    return Err(format!(
                        "shared Codex activation failed: {} missing",
                        result.missing.len()
                    ));
                }
            }
            self.cluster
                .promote_to_leader()
                .await
                .map_err(|e| format!("cluster promotion failed: {e}"))
        }
        .await;
        if let Err(e) = activation {
            warn!(error = %e, "promotion after SIGUSR2 failed; rolling back Standby leadership");
            self.cluster.demote(false).await;
            if self.handover.bluegreen_enabled() {
                self.codex_supervisor.stop_shared_codex_kernel().await;
            }
            self.role.set_overlap(false);
            self.role.set_role(Vm2Role::Standby);
            self.panel_state.lifecycle.set_role(HandoverRole::Standby);
            return Err(e);
        }
        if !self.handover.bluegreen_enabled() {
            spawn_startup_shared_reconcile(
                Arc::clone(&self.codex_supervisor),
                local_codex_vms,
                routing,
            );
        }
        self.gemini_plane.panel.set_model_test_leader(true);
        self.host_memory.refresh();
        self.spawn_leader_activation_tasks(false);
        info!(
            "Rust control plane promoted to Leader (relays, stores, monitors, Codex reconcile, activation hooks & Leader jobs active)"
        );
        Ok(())
    }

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

    pub async fn mark_exclusive_pass(&self) -> Vec<String> {
        let done = self.role.mark_exclusive().await;
        self.cluster.run_deferred_gates().await;
        // The old colour has exited: nothing else is using or rebuilding the exit helpers.
        self.spawn_egress_refresh();
        done
    }

    pub async fn wait_cluster_ready(&self, wait: Duration) -> Value {
        if let Err(e) = self.cluster.prewarm_links().await {
            warn!(error = %e, "cluster prewarm_links reported error");
        }
        let poll = Duration::from_millis(crate::cluster_ready::POLL_MS);
        let (ready, total) = self.cluster.prewarm_ready(wait, poll).await;
        json!({ "ready": ready, "total": total })
    }

    pub async fn recycle_stale_codex_kernels(&self) -> Value {
        let exclusive =
            self.handover.role() == GatewayRole::Leader && !self.handover.is_shutting_down();
        let inflight = self.handover.in_flight_count() as u64;
        let local_codex_vms = collect_local_codex_vms(&self.vm_store);
        let routing_cur = (*self.routing.current()).clone();
        let outcome = recycle_and_recover_codex_kernels(
            &self.codex_supervisor,
            &self.slots.lifecycle,
            exclusive,
            inflight,
            &local_codex_vms,
            &routing_cur,
        )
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

    /// Writes what the flushers still hold. Costs next to nothing when that is nothing.
    async fn save_state(&self) {
        // Only a finished handover sets this role, and a stop leaves it alone. `self.role` can say
        // Draining although the handover timed out and no other instance took over.
        let _ = if self.handover.role() == GatewayRole::Draining {
            self.quota_flusher.flush_after_handover().await
        } else {
            self.quota_flusher.flush().await
        };
        let _ = crate::cp_wire::slots::flush_lifecycles(
            &self.slots.tracker,
            &crate::cp_wire::slots::FlusherLifecycleStore(self.lifecycle_flusher.clone()),
        )
        .await;
        self.host.flush_stores().await;
        self.gemini_plane.flush_stores().await;
    }

    pub async fn shutdown(&self) {
        self.panel_state.lifecycle.begin_shutdown();
        self.role.set_shutting_down();
        for h in self.activation_tasks.lock().drain(..) {
            h.abort();
        }
        self.panel_state.streams.close_all();
        self.gemini_terminal.close();
        if let Some(handle) = self.event_bridge.lock().take() {
            handle.abort();
        }
        // The caller may end this at any time. Jobs and kernels can take all of it, so the state
        // is saved meanwhile, and a blocked write does not hold them up either.
        tokio::join!(self.save_state(), async {
            let _ = self.jobs.shutdown(Duration::from_secs(3)).await;
            match self.handover.role() {
                GatewayRole::Standby => self.codex_supervisor.mark_shutting_down(),
                GatewayRole::Draining if self.handover.bluegreen_enabled() => {
                    self.codex_supervisor.shutdown_after_handover().await;
                }
                _ => self.codex_supervisor.stop_all_codex_kernels().await,
            }
        });
        // The last jobs, and requests which outlived the drain, can still have changed it.
        self.save_state().await;
        self.cluster.set_leader(false);
        self.cluster.stop(false).await;
    }
}

pub(crate) fn collect_local_codex_vms(vm_store: &VmStore) -> Vec<Value> {
    scan_vm_records(&vm_store.vms_dir())
        .0
        .into_iter()
        .filter_map(|(_, vm)| {
            let val = vm_value(&vm);
            let is_remote = val
                .get("node_id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            let status = val
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_lowercase();
            let hard_down = matches!(status.as_str(), "stopped" | "dead" | "error" | "disabled");
            (vm2_schedcfg::codex::is_codex_vm(&val) && !is_remote && !hard_down).then_some(val)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway_store::traits::AuthStore;
    use gateway_store::{
        DbBackend, GatewayCache, GatewayCacheConfig, GatewayStore, StoreConfig, StoreDatabase,
        build_pg_pool,
    };
    use std::sync::Mutex as StdMutex;
    use vm2_panel::mutation::mutation_plan;
    use vm2_store::cache::{
        APIKEY_AUTH_PREFIX, CacheHub, Invalidation, SETTING_PREFIX, USER_ID_PREFIX,
    };
    use vm2_store::config::CacheConfig;

    /// One listener call: `(prefixes, reason)`.
    type ListenerCall = (Vec<String>, Option<String>);

    fn plan_prefixes(method: &str, path: &str) -> Vec<String> {
        let plan = mutation_plan(method, path).unwrap().unwrap();
        GatewayMutationObserver::invalidation(Some(&plan), false).prefixes
    }

    /// Every executed panel plan names real cache-key prefixes (no bare table / namespace names),
    /// key writes reach data-plane auth, and topology-relevant writes still wake the gateway's
    /// metadata / topology sync.
    #[test]
    fn mutation_plans_translate_to_real_cache_prefixes_and_wake_metadata_sync() {
        let real = |p: &str| {
            gateway_store::cache::ALL_CACHE_PREFIXES
                .iter()
                .any(|root| p.starts_with(root))
        };
        for path in [
            "/api/panel/api-keys/k1",
            "/api/panel/users/u1",
            "/api/panel/redeem/r1",
            "/api/panel/groups/1",
            "/api/panel/settings",
            "/api/panel/proxies/p1",
            "/api/panel/vms/vm1",
            "/api/panel/vm-pools/p1",
            "/api/panel/api-endpoints/e1",
            "/api/panel/pricing",
            "/api/panel/refusal-guards/g1",
            "/api/panel/backups/b1/restore",
        ] {
            let plan = mutation_plan("POST", path).unwrap().unwrap();
            let inv = GatewayMutationObserver::invalidation(Some(&plan), true);
            for p in inv.prefixes.iter().chain(inv.keys.iter()) {
                assert!(real(p), "{path}: `{p}` is not a cache key prefix");
            }
            assert!(
                crate::wiring::should_wake_metadata_sync(&inv.prefixes),
                "{path}: scheduler-synced mutation must wake metadata sync"
            );
        }
        let has = |path: &str, p: &str| plan_prefixes("POST", path).iter().any(|x| x == p);
        assert!(has("/api/panel/api-keys/k1", APIKEY_AUTH_PREFIX));
        assert!(has("/api/panel/api-keys/k1", "billing:bal:"));
        assert!(has("/api/panel/users/u1", APIKEY_AUTH_PREFIX));
        assert!(has("/api/panel/users/u1", "entity:user:"));
        assert!(has("/api/panel/users/u1", "entity:group:"));
        assert!(has("/api/panel/users/u1", "dash:stats-filtered:"));
        assert!(has("/api/panel/settings", SETTING_PREFIX));
        assert!(has("/api/panel/settings", "dash:panel-vms:"));
        assert!(has("/api/panel/pricing", "dash:billing-stats:"));
        assert!(has("/api/panel/refusal-guards/g1", "risk:bans:"));
        assert!(has("/api/panel/backups/b1/restore", "entity:names:"));
        let vm = GatewayMutationObserver::invalidation(
            Some(
                &mutation_plan("POST", "/api/panel/vms/vm1")
                    .unwrap()
                    .unwrap(),
            ),
            false,
        );
        assert_eq!(vm.keys, vec!["entity:vm:owner:vm1".to_owned()]);

        // Without a scheduler sync, settings / proxies / vms / pools / endpoints still wake it.
        for tables in [
            &["settings"][..],
            &["proxies"],
            &["vms"],
            &["scheduler_pools"],
            &["api_endpoints"],
            &["cluster_nodes"],
            &["accounts"],
        ] {
            assert!(
                crate::wiring::should_wake_metadata_sync(&vm2_store::cache::table_prefixes(tables)),
                "{tables:?} must wake metadata sync"
            );
        }
        // Pure key / user writes do not churn topology.
        assert!(!crate::wiring::should_wake_metadata_sync(
            &vm2_store::cache::table_prefixes(&["api_keys", "users"])
        ));
    }

    /// Hub writes reach the data-plane cache at once (L1, negative L1, listeners) without the two
    /// sharing an L1; data-plane / peer invalidations clear the hub's L1 and never loop back.
    #[tokio::test]
    async fn cache_hub_bridges_both_ways_without_shared_l1_or_echo() {
        let gw = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let hub = CacheHub::new(CacheConfig::from_env());
        let db = StoreDatabase::Postgres(
            build_pg_pool("postgresql://t:t@127.0.0.1:1/t", 1).expect("lazy pool"),
        );
        hub.bridge_gateway(Arc::clone(&gw), db);
        let seen: Arc<StdMutex<Vec<ListenerCall>>> = Arc::default();
        {
            let seen = Arc::clone(&seen);
            gw.register_listener(move |p, r| {
                seen.lock()
                    .unwrap()
                    .push((p.to_vec(), r.map(str::to_owned)));
            });
        }
        let users = hub.domain::<String>(USER_ID_PREFIX, 15_000);
        let key = format!("{APIKEY_AUTH_PREFIX}h1");

        // Separate L1s: same key, different value types.
        gw.set_l1(key.clone(), &42u32, Duration::from_secs(60));
        hub.gateway()
            .set_l1(key.clone(), &"cp-record", Duration::from_secs(60));
        assert_eq!(gw.get_l1::<u32>(&key), Some(42));
        assert_eq!(
            hub.gateway().get_l1::<String>(&key).as_deref(),
            Some("cp-record")
        );

        // Outbound keys: data-plane L1 / negative L1 gone, auth listener told `apikey:auth:`.
        gw.set_neg_cached("h2".to_owned(), Duration::from_secs(60));
        hub.invalidate(Invalidation::keys([
            key.clone(),
            format!("{APIKEY_AUTH_PREFIX}h2"),
        ]));
        assert!(gw.get_l1::<u32>(&key).is_none());
        assert!(hub.gateway().get_l1::<String>(&key).is_none());
        assert!(!gw.is_neg_cached("h2"));
        assert!(
            seen.lock()
                .unwrap()
                .iter()
                .any(|(p, _)| p.contains(&APIKEY_AUTH_PREFIX.to_owned()))
        );

        // Outbound table routing reaches data-plane L1 synchronously.
        gw.set_l1(format!("{SETTING_PREFIX}x"), &1u8, Duration::from_secs(60));
        hub.on_tables_mutated(&["settings"]);
        assert!(gw.get_l1::<u8>(&format!("{SETTING_PREFIX}x")).is_none());

        // Inbound: a data-plane prefix invalidation clears the hub's L1, once.
        users.put("u1", &"alice".to_owned());
        let before = seen.lock().unwrap().len();
        gateway_store::traits::CacheInvalidator::invalidate_prefixes(
            gw.as_ref(),
            &["entity:user:".to_owned()],
            Some("dataplane"),
        );
        assert!(users.get("u1").is_none());
        assert_eq!(
            seen.lock().unwrap().len(),
            before + 1,
            "no echo back into gateway"
        );

        // Inbound: a peer payload (keys only) clears the hub's L1 without republishing.
        users.put("u2", &"bob".to_owned());
        let before = seen.lock().unwrap().len();
        let payload = format!(r#"{{"origin":"peer","keys":["{USER_ID_PREFIX}u2"],"prefixes":[]}}"#);
        assert!(gw.apply_remote_invalidation(&payload) <= 1);
        assert!(users.get("u2").is_none());
        assert_eq!(
            seen.lock().unwrap().len(),
            before + 1,
            "no echo back into gateway"
        );
    }

    /// A leader with real tables whose jobs do not run. `sql` is outside of `schema`.
    async fn with_leader(
        bluegreen: bool,
        test: impl AsyncFnOnce(&Arc<ControlPlaneRuntime>, &deadpool_postgres::Object, &str),
    ) {
        with_leader_runtime(bluegreen, async |cp, sql, schema, wired| {
            test(cp, sql, schema).await;
            wired
                .stop_background_jobs_graceful(Duration::from_secs(2))
                .await;
        })
        .await;
    }

    async fn with_leader_runtime(
        bluegreen: bool,
        test: impl AsyncFnOnce(
            &Arc<ControlPlaneRuntime>,
            &deadpool_postgres::Object,
            &str,
            &mut WiredGatewayRuntime,
        ),
    ) {
        let Some(base) = gateway_store::test_pg_url() else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return;
        };
        let _spawn_guard = crate::codex_supervisor::TEST_FORK_LISTENER_GATE
            .read()
            .await;
        let schema = format!("t_cp_stop_{}", uuid::Uuid::new_v4().simple());
        let admin = build_pg_pool(&base, 2).unwrap();
        let sql = admin.get().await.unwrap();
        sql.batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
            .await
            .unwrap();
        let sep = if base.contains('?') { '&' } else { '?' };
        let tmp = std::env::temp_dir().join(&schema);
        std::fs::create_dir_all(tmp.join("data")).unwrap();
        std::fs::write(tmp.join("routing.json"), "{}").unwrap();
        let cfg = GatewayConfig {
            project_root: tmp.clone(),
            data_dir: tmp.join("data"),
            routing_file: tmp.join("routing.json"),
            database_url: Some(format!("{base}{sep}options=-csearch_path%3D{schema}")),
            pg_pool_max: 4,
            ..GatewayConfig::default()
        };
        vm2_store::migrations::apply_migrations(
            &cfg.to_store_config(),
            &vm2_store::migrations::MigrateOptions::default(),
        )
        .await
        .unwrap();
        let engine = Arc::new(SchedulerEngine::new(cfg.engine_options()));
        // Started as a standby: no leader job writes the rows before the stop does.
        let handover = Arc::new(HandoverCoordinator::with_options(
            GatewayRole::Standby,
            None,
            cfg.data_dir.clone(),
            bluegreen,
            30_000,
        ));
        let mut wired = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine))
            .await
            .unwrap();
        let cp = ControlPlaneRuntime::start(
            &cfg,
            engine,
            &wired,
            Arc::clone(&handover),
            Arc::new(RouteOwnership::embedded_default()),
            Arc::new(AtomicBool::new(false)),
        )
        .await;
        handover.set_role(GatewayRole::Leader);
        test(&cp, &sql, schema.as_str(), &mut wired).await;
        sql.batch_execute(&format!("DROP SCHEMA \"{schema}\" CASCADE"))
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn identity_drift_package_updates_only_unlock_after_credential_commit() {
        use axum::{Extension, body::Body, extract::State};
        use scheduler_proto::{BootstrapRequest, HealthObserveRequest, Role};
        use vm2_panel::handlers::{RequestMeta, slots::fleet::put_package};
        use vm2_slot::jscompat_local::json::JsValue;

        with_leader_runtime(false, async |cp, _, _, wired| {
            wired.stop_background_jobs_graceful(Duration::from_secs(2)).await;
            let slots = [
                ("vm-401", "claude_vm", "anthropic"),
                ("vm-402", "codex_vm", "openai"),
            ];
            let nodes = slots.map(|(id, kind, platform)| {
                json!({"node_id": id, "node_type": kind, "node_key": format!("{kind}:{id}"), "provider": platform})
            });
            cp.engine.bootstrap(BootstrapRequest {
                controller_epoch: "package".into(),
                role: Role::Leader,
                config_snapshot: serde_json::from_value(json!({"nodes": nodes})).unwrap(),
                ..Default::default()
            });
            for (id, kind, platform) in slots {
                let key = format!("{kind}:{id}");
                assert!(cp.engine.config_snapshot().get_node(&key).is_some(), "{kind}");
                assert!(cp.engine.is_node_effectively_schedulable(&key), "{kind}");
                let home = std::path::Path::new(&cp.vm_store.vms_dir()).join(id).join("cli-home");
                std::fs::create_dir_all(home).unwrap();
                let vm = json!({
                    "id": id, "name": id, "platform": platform, "status": "stopped",
                    "runtime_type": if platform == "openai" { "host" } else { "docker" }
                });
                let JsValue::Object(record) = vm2_slot::json_bridge::from_serde(&vm) else {
                    unreachable!()
                };
                cp.vm_store.write(id, &record).unwrap();
                cp.engine.observe_health(HealthObserveRequest {
                    node_key: key.clone().into(),
                    source: "inference".into(),
                    http_status: Some(409),
                    error_code: Some("principal_identity_drift".into()),
                    ..Default::default()
                });
                assert!(cp.engine.identity_drift_locked(&key));
                let credential = json!({
                    "platform": platform, "access_token": "fixture-access", "refresh_token": "fixture-refresh"
                });
                for (credential, expected, unlock) in [
                    (Some(json!({"platform": platform})), 400, false),
                    (None, 200, false),
                    (Some(credential), 200, true),
                ] {
                    let path = format!("/api/panel/vms/{id}/package");
                    let meta = RequestMeta {
                        method: "PUT".into(),
                        raw_url: path.clone(),
                        path,
                        search: String::new(),
                        headers: Default::default(),
                        remote_addr: None,
                        encrypted: false,
                    };
                    let mut doc = json!({
                        "type": "vm2api-vm-package", "version": 2, "vm": vm,
                        "proxy": {"kind": "local"}
                    });
                    if let Some(cred) = credential {
                        doc["credential"] = cred;
                    }
                    let resp = put_package(
                        State(cp.panel_state.clone()),
                        Extension(meta),
                        Extension(vm2_panel::auth::AuthContext::master()),
                        Body::from(doc.to_string()),
                    ).await;
                    assert_eq!(resp.status().as_u16(), expected, "{kind}");
                    assert!(cp.engine.config_snapshot().get_node(&key).is_some(), "{kind}");
                    assert_eq!(cp.engine.identity_drift_locked(&key), !unlock, "{kind}");
                    assert_eq!(cp.engine.is_node_effectively_schedulable(&key), unlock, "{kind}");
                }
            }
            wired.sync_topology_now("package_stopped").await.unwrap();
            for (id, kind, _) in slots {
                let key = format!("{kind}:{id}");
                let live = cp.engine.live_snapshot();
                let node = live.nodes.iter().find(|n| n.node_key.as_str() == key).unwrap();
                assert_eq!(node.unschedulable_reason.as_deref(), Some("vm_status_stopped"), "{kind}");
                assert!(!cp.engine.identity_drift_locked(&key), "{kind}");
                assert!(!cp.engine.is_node_effectively_schedulable(&key), "{kind}");
                cp.vm_store.patch(id, |vm| {
                    vm.set("status", "running");
                    vm2_slot::vm_file::Patch::Mutated
                }).unwrap().unwrap();
            }
            wired.sync_topology_now("package_running").await.unwrap();
            for (id, kind, _) in slots {
                let key = format!("{kind}:{id}");
                let live = cp.engine.live_snapshot();
                let node = live.nodes.iter().find(|n| n.node_key.as_str() == key).unwrap();
                assert!(node.enabled, "{kind}");
                assert!(!cp.engine.identity_drift_locked(&key), "{kind}");
                assert!(cp.engine.is_node_effectively_schedulable(&key), "{kind} {:?}", node.unschedulable_reason);
            }
        }).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stale_limit_save_keeps_the_flushed_claude_probe() {
        use crate::cp_wire::p6r::{Accounts, acct};

        with_leader(false, async |cp, _, _| {
            let accounts = Accounts {
                quota: cp.account_quota_book.clone(),
                flusher: cp.quota_flusher.clone(),
                store: cp.vm2_store.clone(),
                routing: cp.host.routing.clone(),
                slots: cp.vm_store.clone(),
            };
            let old = "2026-01-01T00:00:00.000Z";
            let at = "2026-01-01T00:42:00.000Z";
            let mut row = acct::new_row("acct", Some("vm-a"), None, 2.0, 0.0);
            row.insert("updated_at".into(), json!(old));
            row["unified"]["last_probe"] = json!({"at": old, "ok": false});
            let repo = accounts.store.accounts();
            let _ = repo.insert(&row).await.unwrap();
            hydrate_account_book(&accounts.store, &accounts.quota).await;
            // A limits edit takes its copy before /probe completes and saves it after the flush.
            let mut edit = accounts.get("acct").unwrap();
            accounts
                .quota
                .ingest_oauth_usage(
                    "acct",
                    &json!({"ok": true, "usage_status": 200, "probed_at": at}),
                    &Default::default(),
                    now_ms() as f64,
                )
                .unwrap();
            accounts.flusher.flush().await.unwrap();
            let before = repo.get("acct").await.unwrap().unwrap();
            assert_eq!(before.unified["last_probe"]["at"], at);
            assert!(before.updated_at.as_deref().unwrap() > old);

            acct::set_max_rpm(&mut edit, 27.0, true);
            accounts.save(edit);
            accounts.flusher.flush().await.unwrap();
            let after = repo.get("acct").await.unwrap().unwrap();
            assert_eq!(after.max_rpm, 27);
            assert_eq!(after.unified["last_probe"], before.unified["last_probe"]);
            assert_eq!(
                accounts.get("acct").unwrap()["last_probe"],
                before.unified["last_probe"]
            );
            assert!(after.updated_at >= before.updated_at);
            cp.shutdown().await;
        })
        .await;
    }

    /// A Codex kernel that is slow to stop must not use up the time to save the state.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_saves_state_while_a_kernel_is_still_stopping() {
        with_leader(false, async |cp, sql, schema| {
            cp.codex_supervisor.own_stubborn_per_slot_kernel("vm-slow");
            let queue = |id: &str| {
                let row = json!({ "account_id": id });
                cp.quota_flusher.account(row.as_object().unwrap().clone());
            };
            let saved = async || -> Vec<String> {
                let rows = sql
                    .query(
                        &format!("SELECT id FROM \"{schema}\".accounts ORDER BY id"),
                        &[],
                    )
                    .await
                    .unwrap();
                rows.iter().map(|r| r.get(0)).collect()
            };

            queue("a-before");
            let mut stop = std::pin::pin!(cp.shutdown());
            let stopped = tokio::time::timeout(Duration::from_secs(2), &mut stop).await;
            assert!(stopped.is_err(), "the kernel takes 4s to stop");
            let during = saved().await;
            queue("b-meanwhile");
            stop.await;
            assert_eq!(
                (during, saved().await),
                (
                    vec!["a-before".to_owned()],
                    vec!["a-before".to_owned(), "b-meanwhile".to_owned()]
                ),
                "saved during and after the kernel stop"
            );
        })
        .await;
    }

    /// What is stored for account `a` after a stop: the quota status, the window status and the
    /// number of allocation samples. A newer writer stored `new` before the last request ended.
    async fn stored_after_stop(handed_over: bool) -> Option<(String, String, i64)> {
        let mut stored = None;
        with_leader(true, async |cp, sql, schema| {
            let queue = |status: &str| {
                let row = json!({ "account_id": "a", "unified": { "5h": { "status": status } } });
                let row = row.as_object().unwrap().clone();
                cp.quota_flusher.account(row);
                cp.quota_flusher
                    .window(vm2_store::repos::accounts::WindowUpdate {
                        account_id: "a".into(),
                        session_window_status: Some(status.into()),
                        ..Default::default()
                    });
                cp.quota_flusher.allocation("a", Default::default());
            };
            let read = async || -> (String, String, i64) {
                let sql_text = format!(
                    "SELECT extra::jsonb #>> '{{unified,5h,status}}', session_window_status,
                            (SELECT count(*) FROM \"{schema}\".account_allocations)
                     FROM \"{schema}\".accounts WHERE id='a'"
                );
                let row = sql.query_one(&sql_text, &[]).await.unwrap();
                (row.get(0), row.get(1), row.get(2))
            };
            queue("old");
            if handed_over {
                cp.stop_leader_jobs_for_handover();
                let released = cp
                    .handover
                    .handle_sigusr1_bluegreen(
                        None,
                        None,
                        None,
                        None,
                        None,
                        async { (true, Vec::new()) },
                        cp.finish_handover_demote(),
                    )
                    .await;
                assert!(released);
            } else {
                cp.quota_flusher.flush().await.unwrap();
            }
            assert_eq!(read().await, ("old".into(), "old".into(), 1));
            sql.batch_execute(&format!(
                "UPDATE \"{schema}\".accounts SET session_window_status='new',
                        extra='{{\"unified\":{{\"5h\":{{\"status\":\"new\"}}}}}}' WHERE id='a'"
            ))
            .await
            .unwrap();
            // The answer to a request which this instance still had to finish.
            queue("late");
            cp.handover.set_shutting_down(true);
            cp.shutdown().await;
            cp.handover.stop_load_writer(true);
            stored = Some(read().await);
        })
        .await;
        stored
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_after_a_handover_keeps_the_newer_quota_and_adds_the_samples() {
        if let Some(stored) = stored_after_stop(true).await {
            assert_eq!(stored, ("new".into(), "new".into(), 2));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_without_a_handover_writes_the_quota() {
        if let Some(stored) = stored_after_stop(false).await {
            assert_eq!(stored, ("late".into(), "late".into(), 2));
        }
    }

    /// End to end on PG18 (+ Redis 8 when `TEST_REDIS_URL` is set): an active key served from
    /// the data-plane L1 / key snapshot / 300 s L2 stops authenticating the moment the control
    /// plane disables or deletes it; user / group / settings / redeem writes reach both caches.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn control_plane_key_disable_and_delete_fail_data_plane_auth_immediately() {
        let Some(base) = std::env::var("TEST_PG_URL")
            .or_else(|_| std::env::var("VM2API_TEST_PG_URL"))
            .ok()
            .filter(|v| !v.trim().is_empty())
        else {
            eprintln!("skip: TEST_PG_URL not set");
            return;
        };
        let redis_url = gateway_store::test_redis_url();
        let schema = format!("t_cp_cache_{}", uuid::Uuid::new_v4().simple());
        let admin = build_pg_pool(&base, 2).unwrap();
        admin
            .get()
            .await
            .unwrap()
            .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
            .await
            .unwrap();
        let sep = if base.contains('?') { '&' } else { '?' };
        let url = format!("{base}{sep}options=-csearch_path%3D{schema}");
        let tmp = std::env::temp_dir().join(&schema);
        std::fs::create_dir_all(&tmp).unwrap();
        let cfg = StoreConfig {
            project_root: tmp.clone(),
            data_dir: tmp.clone(),
            db_driver: DbBackend::Postgres,
            database_url: Some(url),
            redis_url,
            redis_key_prefix: format!("{schema}:"),
            pg_pool_max: 4,
            routing_file: tmp.join("routing.json"),
            ..StoreConfig::default()
        };
        vm2_store::migrations::apply_migrations(
            &cfg,
            &vm2_store::migrations::MigrateOptions::default(),
        )
        .await
        .unwrap();
        let gw = Arc::new(GatewayStore::open(&cfg).await.unwrap());
        if cfg.redis_url.is_some() {
            assert!(gw.health_stats().redis_connected);
        }
        let cp = Vm2Store::from_gateway(&gw);
        let pool = cp.db().pool(vm2_store::pool::PoolRole::Write).clone();
        let raw = ["sk-cp-disable", "sk-cp-delete", "sk-cp-user"];
        let hashes: Vec<String> = raw.iter().map(|k| gw.auth.hash_api_key(k)).collect();
        {
            let c = pool.get().await.unwrap();
            c.batch_execute(
                "INSERT INTO users (id, email, username, password_hash) VALUES ('u1', 'u1@x', 'u1', 'x')",
            )
            .await
            .unwrap();
            for (i, h) in hashes.iter().enumerate() {
                c.execute(
                    "INSERT INTO api_keys (id, key, key_hash, status, user_id) VALUES ($1, $2, $3, 'active', 'u1')",
                    &[&format!("k{i}"), &format!("enc-{i}"), h],
                )
                .await
                .unwrap();
            }
        }
        let auth_ok = |k: &'static str| {
            let gw = Arc::clone(&gw);
            async move { gw.auth.authenticate_api_key(k).await.unwrap().is_some() }
        };
        // Warm data-plane L1 / snapshots (and L2) plus the control plane's own auth cache.
        for (k, h) in raw.iter().zip(&hashes) {
            assert!(auth_ok(k).await);
            assert!(
                gw.cache
                    .get_l1_raw(&format!("{APIKEY_AUTH_PREFIX}{h}"))
                    .is_some()
            );
            assert!(cp.api_keys().auth_lookup(h).await.unwrap().is_some());
        }
        assert!(cp.caches().api_key_auth.get(&hashes[0]).is_some());

        // Disable via the control-plane repo: rejected on the very next request.
        let mut rec = cp.api_keys().get_by_id("k0").await.unwrap().unwrap();
        rec.status = Some("disabled".to_owned());
        cp.api_keys().update(&rec).await.unwrap();
        let after = gw.auth.authenticate_api_key(raw[0]).await.unwrap();
        assert!(
            after.as_ref().is_none_or(|r| r.status != "active"),
            "disabled key must not authenticate as active: {after:?}"
        );
        assert!(cp.caches().api_key_auth.get(&hashes[0]).is_none());

        // Delete: the next request is a 401.
        assert!(cp.api_keys().remove("k1").await.unwrap());
        assert!(
            !auth_ok(raw[1]).await,
            "deleted key must stop authenticating"
        );

        // Owner disabled through the users repo (auth record embeds the owner status).
        let before_user = cp.users().get_by_id("u1").await.unwrap();
        assert!(before_user.is_some());
        let c = pool.get().await.unwrap();
        c.execute("UPDATE users SET status = 'disabled' WHERE id = 'u1'", &[])
            .await
            .unwrap();
        cp.cache().on_tables_mutated(&["users"]);
        assert!(!auth_ok(raw[2]).await, "disabled owner must fail key auth");
        assert!(cp.caches().users_by_id.get("u1").is_none());

        // Settings / groups / redeem routing reaches both caches.
        gw.cache
            .set_l1(format!("{SETTING_PREFIX}k"), &1u8, Duration::from_secs(60));
        cp.settings().set("k", &json!(2)).await.unwrap();
        assert!(
            gw.cache
                .get_l1::<u8>(&format!("{SETTING_PREFIX}k"))
                .is_none()
        );
        for (tables, key) in [
            (&["groups"][..], "entity:group:rate:1"),
            (&["redeem_codes"], "billing:bal:u1"),
        ] {
            gw.cache.set_l1(key, &1u8, Duration::from_secs(60));
            cp.cache()
                .gateway()
                .set_l1(key, &1u8, Duration::from_secs(60));
            cp.cache().on_tables_mutated(tables);
            assert!(
                gw.cache.get_l1::<u8>(key).is_none(),
                "{tables:?} -> gateway {key}"
            );
            assert!(
                cp.cache().gateway().get_l1::<u8>(key).is_none(),
                "{tables:?} -> hub {key}"
            );
        }

        drop(c);
        drop(cp);
        drop(gw);
        let _ = admin
            .get()
            .await
            .unwrap()
            .batch_execute(&format!("DROP SCHEMA \"{schema}\" CASCADE"))
            .await;
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn topology_trigger_invalidates_slots_list_cache_for_codex_runtime_and_vms() {
        let cache = Arc::new(ListCache::new(Arc::new(|| 1_700_000_000_000)));
        let slot: Arc<OnceLock<Arc<ListCache>>> = Arc::new(OnceLock::new());
        let _ = slot.set(Arc::clone(&cache));
        let trigger = GatewayTopologyTrigger {
            cache: vm2_store::cache::CacheHub::new(vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            }),
            resync_wake: None,
            slots_list_cache: Arc::clone(&slot),
        };

        let (_, status1) = cache
            .get_or_load("k", false, || Box::pin(async { Ok(json!({ "v": 1 })) }))
            .await
            .unwrap();
        assert_eq!(status1, "miss");

        // Unrelated table should not invalidate slots.list_cache.
        trigger.trigger(&["proxies"]);
        let (b2, status2) = cache
            .get_or_load("k", false, || Box::pin(async { Ok(json!({ "v": 2 })) }))
            .await
            .unwrap();
        assert_eq!(status2, "hit");
        assert_eq!(*b2.value, json!({ "v": 1 }));

        // codex_slot_runtime must invalidate slots.list_cache immediately.
        trigger.trigger(&["codex_slot_runtime"]);
        let (b3, status3) = cache
            .get_or_load("k", false, || Box::pin(async { Ok(json!({ "v": 3 })) }))
            .await
            .unwrap();
        assert_eq!(status3, "miss");
        assert_eq!(*b3.value, json!({ "v": 3 }));

        // vms must also invalidate slots.list_cache immediately.
        trigger.trigger(&["vms"]);
        let (b4, status4) = cache
            .get_or_load("k", false, || Box::pin(async { Ok(json!({ "v": 4 })) }))
            .await
            .unwrap();
        assert_eq!(status4, "miss");
        assert_eq!(*b4.value, json!({ "v": 4 }));
    }

    #[test]
    fn schedcfg_gemini_telemetry_json_round_trips_into_dataplane_owned_engine() {
        let now_ms: u64 = 1_800_000_000_000;
        let reset_weekly_ms = now_ms + 3 * 86_400_000 + 12 * 3_600_000; // 3.5d -> tier 4
        let reset_5h_ms = now_ms + 2 * 3_600_000;
        let iso =
            |ms: u64| vm2_core::jscompat_local::time::iso_millis(ms as f64).expect("valid iso");
        let raw_env = json!({
            "id": "gem-e2e-rt",
            "proxy_id": "px-1",
            "auth_state": "authorized",
            "auth_method": "oauth",
            "models": ["gemini-2.5-pro"],
            "models_discovered": true,
            "account": {
                "state": "ok",
                "quota_groups": [{
                    "name": "gemini",
                    "windows": [
                        { "id": "gemini-5h", "period": "5h", "remaining_fraction": 0.85, "reset_at": iso(reset_5h_ms) },
                        { "id": "gemini-weekly", "period": "weekly", "remaining_fraction": 0.60, "reset_at": iso(reset_weekly_ms) }
                    ]
                }]
            }
        });
        let owner_of = |_: &str| -> Option<String> { None };
        let pool_policy = json!({});
        let pctx = vm2_schedcfg::gemini_envs::ProjectCtx {
            prefs: None,
            owner_of: &owner_of,
            proxy_ok: None,
            payload_mode_subscription: false,
            oauth_runtime_issue: false,
            pool_policy: &pool_policy,
            crag_admission: None,
        };
        let projected = vm2_schedcfg::gemini_envs::list_environments(&[raw_env], &pctx);
        let input = vm2_schedcfg::TopologyInput {
            gemini_envs: projected,
            routing: json!({ "pool": { "reset_priority": true } }),
            config_version: 1,
            now_ms: now_ms as f64,
            ..Default::default()
        };
        let snap = vm2_schedcfg::build_config_snapshot(&input)
            .config_snapshot()
            .expect("config snapshot decode");
        let live_ctx = vm2_schedcfg::telemetry::LiveCtx::default();
        let slot_live = |_: &Value| vm2_schedcfg::telemetry::SlotLive::default();
        let gem_ext = |_: &str, _: &str| 0.0;
        let raw_batch = vm2_schedcfg::telemetry::build_telemetry_batch(
            &input,
            &vm2_schedcfg::telemetry::BatchLive {
                ipv6_enabled: false,
                proxy_pool: None,
                ctx: &live_ctx,
                omit_codex_dynamic: true,
                slot_live: &slot_live,
                gemini_external: &gem_ext,
            },
        );
        let decoded_nodes: Vec<scheduler_proto::NodeTelemetryUpdate> = raw_batch
            .into_iter()
            .map(|u| serde_json::from_value(u).expect("NodeTelemetryUpdate JSON round-trip"))
            .collect();

        let clock = Arc::new(scheduler_core::ManualClock::new(now_ms));
        let engine = SchedulerEngine::with_clock(scheduler_core::EngineOptions::default(), clock);
        engine.bootstrap(scheduler_proto::BootstrapRequest {
            controller_epoch: compact_str::CompactString::const_new("ep-gem-rt"),
            role: scheduler_proto::Role::Leader,
            config_version: Some(1),
            config_snapshot: snap,
            ..Default::default()
        });
        engine.set_dataplane_owned_node_types(&[scheduler_proto::NodeType::GeminiEnv]);
        engine.update_telemetry_from(
            scheduler_proto::TelemetrySource::ControlPlane,
            scheduler_proto::TelemetryBatchRequest {
                source: scheduler_proto::TelemetrySource::ControlPlane,
                nodes: decoded_nodes,
            },
        );
        let live = engine.live_snapshot();
        let node = live
            .nodes
            .iter()
            .find(|n| n.node_key == "gemini_env:gem-e2e-rt")
            .expect("gemini node in live snapshot");
        assert_eq!(node.quota_reset_7d_at_ms, Some(reset_weekly_ms));
        assert!((node.quota_util_5h_pct - 15.0).abs() < 0.01);
        assert!((node.quota_util_7d_pct - 40.0).abs() < 0.01);
        assert_eq!(node.weight_tier, 4);
    }

    #[tokio::test]
    async fn resolve_default_key_concurrency_and_migration_gate_work() {
        use vm2_panel::services::MigrationGate as _;

        let r1 = json!({ "concurrency": { "default_key_concurrency": 42, "default_max_per_account": 8 } });
        assert_eq!(
            crate::cp_wire::panel::resolve_default_key_concurrency(&r1),
            42.0
        );
        let r2 = json!({ "concurrency": { "default_max_per_account": 6 } });
        assert_eq!(
            crate::cp_wire::panel::resolve_default_key_concurrency(&r2),
            6.0
        );
        let r3 = json!({ "concurrency": { "default_key_concurrency": 0, "default_max_per_account": -1 } });
        assert_eq!(
            crate::cp_wire::panel::resolve_default_key_concurrency(&r3),
            20.0
        );

        let dir =
            std::env::temp_dir().join(format!("vm2-mig-gate-{}", uuid::Uuid::new_v4().simple()));
        let vms_dir = dir.join("vms");
        std::fs::create_dir_all(&vms_dir).unwrap();
        let vm_store = Arc::new(VmStore::new(
            dir.to_string_lossy().into_owned(),
            Arc::new(vm2_slot::util::SystemClock),
        ));
        let registry = vm2_cluster::migration::Migrations::new();
        let gate = crate::cp_wire::p6::VmStoreMigrationGate {
            store: Arc::clone(&vm_store),
            registry,
        };
        assert!(!gate.migration_busy("vm-mig-1").await);
        let rec = vm2_slot::json_bridge::from_serde(&json!({
            "id": "vm-mig-1",
            "slot_migration": { "status": "needs_attention" }
        }));
        if let JsValue::Object(obj) = rec {
            vm_store.write("vm-mig-1", &obj).unwrap();
        }
        assert!(gate.migration_busy("vm-mig-1").await);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
