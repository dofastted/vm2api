//! Native Rust control-plane assembly (`vm2-panel`, `vm2-gemini-admin`, `vm2-catalog`,
//! `vm2-cluster`, `vm2-hostports`, `vm2-kernelops`, `vm2-jobs`, `vm2-slotjobs`, `vm2-jobports`,
//! `vm2-monitors`, `vm2-notify`, `vm2-proxyprobe`, `vm2-oauth`, `vm2-slot`, `vm2-store`) mounted
//! inside `kin-gateway` behind `RouteOwnership` and blue-green `HandoverCoordinator`.
//!
//! Architectural invariants:
//! - Instantiated **only** when `route_ownership.any_control_plane_rust()` is `true` (default
//!   deployments keep 0 control-plane overhead and 100% unchanged behavior).
//! - Shares the **single `Arc<SchedulerEngine>`**, the **single `GatewayStore` PostgreSQL pool**
//!   via `vm2_store::Store::from_gateway(&wired.store)`, the **single `PriceCatalog`**, the
//!   **single `SpecRegistry`**, and the **single `Vm2RiskEngine`** (`RiskWriter` + `RiskIndex`).
//! - Strictly Leader-gated via `HandoverCoordinator` + `vm2_core::role::RoleCell`:
//!   - Standby rejects control-plane requests (`503 controller_standby`), runs 0 side-effect jobs,
//!     and binds 0 cluster relay sockets.
//!   - `SIGUSR1` demotion flips panel lifecycle to `Draining`, cancels Leader jobs, demotes
//!     cluster relays, and closes all active panel SSE streams and terminal WebSockets (`1001`).
//!   - `SIGUSR2` promotion promotes `RoleCell`, panel lifecycle, cluster relays (`promote_to_leader`),
//!     reconciles Codex slots, runs `panelwb::boot`, and triggers an immediate topology resync.

use crate::codex_cooldown_revalidation::CodexCooldownRevalidator;
use crate::codex_supervisor::{CodexKernelSupervisor, spawn_startup_shared_reconcile};
use crate::config::GatewayConfig;
use crate::cp_routes::CpRoutesState;
use crate::cp_routes::codex_cred_runtime::{GatewaySlotCredRuntime, GptPolicyCache};
use crate::cp_routes::integration_v1::IntegrationRuntime;
use crate::cp_routes::jev_ops::{GatewayJevModelLister, GatewayJevRuntime};
use crate::cp_routes::other_routes::WebDistServer;
use crate::cp_wire::catalog::PgPolicySettings;
use crate::cp_wire::host::{HostInputs, HostPlane};
use crate::cp_wire::notify::{ProcessNotify, ProcessPorts};
use crate::cp_wire::p6::FullReload;
use crate::cp_wire::p6r::{AccountQuotaBook, P6Inputs, P6Runtime};
use crate::cp_wire::p10live::{apply_boot_routing_defaults, sticky_stats};
use crate::cp_wire::panel::{PanelInputs, resolve_panel_max_body_bytes};
use crate::cp_wire::panel_facts::spawn_event_forwarder;
use crate::cp_wire::panelwb::GatewayPriceEngine;
use crate::cp_wire::slots::{
    KernelWatchView, ResyncCallback, SlotAssembleInputs, SlotPlane, slot_env,
};
use crate::cp_wire::telemetry::{LiveSources, WorkerHealthCache, build_pool_health};
use crate::cp_wire::usage::Usage;
use crate::handover::{GatewayRole, HandoverCoordinator};
use crate::proxy::GatewayRuntimeMeta;
use crate::wiring::WiredGatewayRuntime;
use async_trait::async_trait;
use axum::Router;
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use reqwest::Client as ReqwestClient;
use scheduler_core::SchedulerEngine;
use scheduler_proto::{NodeKey, UnrestRequest};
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
use vm2_gemini_admin::collab::{NoScheduler, SchedulerView as GeminiSchedulerView};
use vm2_gemini_admin::gemini_host::host::{HostCallOptions, HostClient, HostOp};
use vm2_gemini_admin::gemini_host::maintenance::MaintenanceClient;
use vm2_gemini_admin::panel::{GeminiPanel, GeminiPanelDeps};
use vm2_gemini_admin::terminal::TerminalBridge;
use vm2_gemini_admin::terminal_ws::PanelTerminalTickets;
use vm2_hostports::credentials::HostCredentialsService;
use vm2_hostports::stores::GeminiSupplierTags;
use vm2_jobs::{JobOutcome, JobRunner, JobSpec, job};
use vm2_kernelops::installer::SharedRouting;
use vm2_notify::monitor::Monitor as NotifyMonitor;
use vm2_notify::noise::PgAudit;
use vm2_panel::PanelState;
use vm2_panel::handlers::slots::cache::ListCache;
use vm2_panel::handlers::slots::list::prewarm_admin_list;
use vm2_panel::lifecycle::HandoverRole;
use vm2_panel::mutation::MutationPlan;
use vm2_panel::notify::NotifyService;
use vm2_panel::routing::{RoutingHooks, RoutingRuntime};
use vm2_panel::services::MutationObserver;
use vm2_panel::streams::SchedulerEventHub;
use vm2_panel::usage::UsageDeps;
use vm2_proxyprobe::anthropic::Target as AnthropicProbeTarget;
use vm2_proxyprobe::geo::{GeoEnv, HttpGeo};
use vm2_proxyprobe::latency::HttpsTtfb;
use vm2_proxyprobe::nodeio::SystemDialer;
use vm2_proxyprobe::probe::{NoEgress, NoNodes, ProbeDeps, ProbeLoop};
use vm2_proxyprobe::tls::Trust as ProbeTrust;
use vm2_review::jev::health::JudgeHealth;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::to_serde;
use vm2_slot::vm_file::{VmStore, scan_vm_records};
use vm2_slotjobs::common::KernelFaults;
use vm2_slotjobs::host_memory::{HostMemoryPressure, read_local_meminfo};
use vm2_slotjobs::misc::PoolHealthPort as _;
use vm2_store::Store as Vm2Store;
use vm2_store::flushers::QuotaFlusher;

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
fn panel_config_root(project_root: &Path) -> std::path::PathBuf {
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
    engine: Arc<SchedulerEngine>,
    trigger: Arc<GatewayTopologyTrigger>,
    cooldown_revalidator: Arc<CodexCooldownRevalidator>,
    kernel_routing: Arc<OnceLock<Arc<SharedRouting>>>,
    usage_plane: Arc<OnceLock<Arc<Usage>>>,
    gemini_host: Arc<HostClient>,
}

#[async_trait]
impl RoutingHooks for GatewayRoutingHooks {
    fn usage_probe(&self, cfg: &Value) {
        if let Some(u) = self.usage_plane.get() {
            u.monitor().set_config(Some(cfg), true);
        }
    }

    fn scheduler_reload(&self, routing: &Value, _pool_scheduler_config: &Value) {
        if let Some(kr) = self.kernel_routing.get() {
            *kr.cur.write() = routing.clone();
        }
        self.trigger.trigger("panel_routing_save", &["routing"]);
    }

    fn quota_cooldown_revalidation(&self, cfg: &Value) {
        self.cooldown_revalidator.set_config(cfg);
    }

    async fn gemini_apply(&self, policy: &Value) -> Result<(f64, f64), String> {
        let res = self
            .gemini_host
            .call(
                HostOp::ApplyPolicy,
                &json!({ "policy": policy }),
                &HostCallOptions::default(),
            )
            .await
            .map_err(|e| e.code)?;
        let updated = res
            .get("shards_updated")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let total = res
            .get("shards_total")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        Ok((updated, total))
    }

    fn gemini_default_prompt_mode_changed(&self, mode: &str, gemini_policy: &Value) {
        let host = Arc::clone(&self.gemini_host);
        let mode_owned = mode.to_owned();
        let policy = gemini_policy.clone();
        tokio::spawn(async move {
            if let Err(err) = host
                .call(
                    HostOp::ApplyPolicy,
                    &json!({ "policy": policy }),
                    &HostCallOptions::default(),
                )
                .await
            {
                warn!(
                    mode = %mode_owned,
                    code = %err.code,
                    "background gemini apply-policy broadcast failed"
                );
            }
        });
    }

    fn scheduler_telemetry(&self) {
        self.trigger
            .trigger("panel_routing_telemetry", &["routing"]);
    }

    async fn sticky_stats(&self, routing: &Value) -> Value {
        sticky_stats(&self.engine, routing)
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
    activation_tasks: parking_lot::Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl ControlPlaneRuntime {
    /// Assemble and start the in-process Rust control plane sharing `wired.store` (single PG
    /// pool), `engine` (single `SchedulerEngine`), `wired.price_catalog`, `wired.spec_registry`,
    /// and `handover` (single blue-green Leader coordinator).
    pub async fn start(
        cfg: &GatewayConfig,
        engine: Arc<SchedulerEngine>,
        wired: &WiredGatewayRuntime,
        handover: Arc<HandoverCoordinator>,
    ) -> Arc<Self> {
        let initial_gw_role = handover.role();
        let role = Arc::new(RoleCell::new(vm2_role_from_gateway(initial_gw_role)));
        let is_leader = initial_gw_role == GatewayRole::Leader;
        let env_map = vm2_core::EnvMap::from_process();
        let crs_mock = env_map.get("KIN_CRS_MOCK") == Some("1");
        let tokio_handle = tokio::runtime::Handle::current();
        let clock_fn: Arc<dyn Fn() -> i64 + Send + Sync> = Arc::new(now_ms);
        let config_root = panel_config_root(&cfg.project_root);

        // 1. Single shared PG pool via `vm2_store::Store::from_gateway(&wired.store)`.
        let vm2_store = Vm2Store::from_gateway(&wired.store);

        let trigger = Arc::new(GatewayTopologyTrigger {
            gateway_store: Arc::clone(&wired.store),
            resync_wake: wired.topology_resync_wake(),
        });
        let trigger_for_slots = Arc::clone(&trigger);
        let on_resync: ResyncCallback = Arc::new(move |reason: &str| {
            trigger_for_slots.trigger(
                reason,
                &["vms", "cluster_nodes", "scheduler_pools", "settings"],
            );
        });

        // 2. Shared model policy store (`PgPolicySettings` with real awaited PG writes + cache
        //    invalidation) + persistent GPT policy cache (`GptPolicyCache`, PR #4294).
        let cat_settings = PgPolicySettings::load(&vm2_store, Arc::clone(&wired.store)).await;
        let policy_store = Arc::new(PolicyStore::load(
            cat_settings,
            Arc::new(|| vm2_store::jscompat_local::iso_from_ms(now_ms())),
        ));
        let gpt_policy =
            GptPolicyCache::load(vm2_store.clone(), tokio::runtime::Handle::current()).await;
        let codex_supervisor = Arc::new(CodexKernelSupervisor::new(cfg.project_root.clone()));

        // 3. Shared `UsageDeps` with `GatewayPriceEngine` (for `/pricing/reprice`) + PR #4294
        //    `codex_metrics` (`codex_runtime`, `codex_kernel_supervisor`, `codex_kernel_shared`).
        let usage_deps = Arc::new(
            UsageDeps::new(vm2_store.clone()).with_price_engine(Arc::new(GatewayPriceEngine(
                Arc::clone(&wired.price_catalog),
            ))),
        );
        {
            let sup_for_metrics = Arc::clone(&codex_supervisor);
            *usage_deps.codex_metrics.write() =
                Some(Arc::new(move || sup_for_metrics.dbmetrics_bundle()));
        }

        // 4. Routing runtime (`cfg.routing_file`) with boot defaults, full body/idle/capacity
        //    limits (128 MiB default), `usage`, and five-channel `notify` (`cp_wire::notify`).
        let routing_path = cfg.routing_file.clone();
        let mut routing_doc =
            vm2_core::routing::load_routing_config(&routing_path).unwrap_or_else(|_| json!({}));
        apply_boot_routing_defaults(&mut routing_doc);
        let cooldown_revalidator = Arc::new(CodexCooldownRevalidator::new(Some(&routing_doc)));
        let notify_backend = ProcessNotify::new(&env_map);
        let notify_svc = Arc::new(
            NotifyService::new(vm2_store.clone(), routing_doc.get("notify")).with_backend(
                Arc::clone(&notify_backend) as Arc<dyn vm2_panel::notify::NotifyBackend>,
            ),
        );
        let routing_kernel_cell: Arc<OnceLock<Arc<SharedRouting>>> = Arc::new(OnceLock::new());
        let routing_usage_cell: Arc<OnceLock<Arc<Usage>>> = Arc::new(OnceLock::new());
        let gemini_host_client = Arc::new(HostClient::from_env());
        let mut routing_rt = RoutingRuntime::new(
            routing_path,
            routing_doc.clone(),
            Arc::new(GatewayRoutingHooks {
                engine: Arc::clone(&engine),
                trigger: Arc::clone(&trigger),
                cooldown_revalidator: Arc::clone(&cooldown_revalidator),
                kernel_routing: Arc::clone(&routing_kernel_cell),
                usage_plane: Arc::clone(&routing_usage_cell),
                gemini_host: Arc::clone(&gemini_host_client),
            }),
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
                lifecycle_flusher: vm2_store::flushers::LifecycleFlusher::new(vm2_store.clone()),
                sched: Arc::clone(&engine),
                role: Arc::clone(&role),
                on_resync: Arc::clone(&on_resync),
                leader: is_leader,
            })
            .await
            .unwrap_or_else(|e| panic!("failed to assemble Rust slot control plane: {e}")),
        );
        let _ = slot_plane.kernel_watch.set(KernelWatchView {
            faults: Arc::clone(&kernel_faults),
            watchdog: std::sync::Weak::new(),
        });
        let vm_store = Arc::clone(&slot_plane.vm_store);
        let cluster = Arc::clone(&slot_plane.cluster);
        let proxy_service = Arc::clone(&slot_plane.proxies);

        // 6. Real `HostPlane` attached to `SlotPlane` + model policy attachment.
        let slots_cache_slot: Arc<OnceLock<Arc<ListCache>>> = Arc::new(OnceLock::new());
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
                    trigger_for_tags.trigger("supplier_tags_changed", &["vms", "gemini"]);
                })),
            })
            .await,
        );
        crate::cp_wire::catalog::attach(&policy_store, &host_plane);
        let _ = routing_kernel_cell.set(Arc::clone(&host_plane.kernel_routing));
        crate::cp_wire::host::attach(&slot_plane, &host_plane);

        let afo_store = Arc::clone(&host_plane.afo);
        let supplier_tags = Arc::clone(&host_plane.tags);

        // 6a. Unified host credentials service (cluster RFPUB + custom-erofs KVM + real wipe).
        let credentials = Arc::new(HostCredentialsService::new(
            cfg.project_root.clone(),
            Arc::clone(&vm_store),
            host_plane.node_runtime(),
        ));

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

        // 6c. Proxy probe loop (`ProbeLoop`) attached to `SlotPlane` & `EngineSlotRuntime`.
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
        let _ = slot_plane.probe_net.inner.set(Arc::clone(&probe_loop));
        let _ = slot_plane.runtime.probe.set(Arc::clone(&probe_loop));
        let _ = slot_plane.probe.set(probe_loop);

        // 7. P6Runtime + Usage plane (official Claude usage probe, monitor, reset cards) +
        //    PR #4294 Codex credential runtime delegation.
        let quota_flusher = QuotaFlusher::new(vm2_store.clone());
        let account_quota_book = AccountQuotaBook::new(Some(quota_flusher.clone()));
        let codex_cred = Arc::new(GatewaySlotCredRuntime::new(
            cfg.project_root.clone(),
            Arc::clone(&vm_store),
            Arc::clone(&routing),
            Arc::clone(&engine),
            Arc::clone(&codex_supervisor),
            Arc::clone(&wired.store),
            wired.topology_resync_wake(),
            Arc::clone(&supplier_tags),
        ));
        let p6_runtime = P6Runtime::new(P6Inputs {
            slots: Arc::clone(&slot_plane),
            host: Arc::clone(&host_plane),
            engine: Arc::clone(&engine),
            on_resync: Arc::clone(&on_resync),
            store: vm2_store.clone(),
            quota: account_quota_book,
            quota_flusher,
            credentials: Arc::clone(&credentials),
            codex_cred,
            gpt_policy: Arc::clone(&gpt_policy),
            crs_mock,
        });
        let usage_plane = p6_runtime.usage_plane();
        let _ = routing_usage_cell.set(Arc::clone(&usage_plane));
        {
            let uc = Arc::clone(&usage_plane.cache);
            *usage_deps.usage_cache_stats.write() = Some(Arc::new(move || uc.stats()));
        }

        // 8. Gemini admin panel (`vm2-gemini-admin`), JEV runtime, and outer `cp_routes/*` state.
        let gemini_host: Arc<dyn vm2_gemini_admin::host_api::HostApi> =
            Arc::clone(&gemini_host_client) as Arc<dyn vm2_gemini_admin::host_api::HostApi>;
        let gemini_maint = Arc::new(MaintenanceClient::from_env());
        let mut gemini_deps = GeminiPanelDeps::new(gemini_host_client, gemini_maint);
        gemini_deps.scheduler = Arc::new(EmbeddedGeminiScheduler {
            engine: Arc::clone(&engine),
            trigger: Arc::clone(&trigger),
        });
        gemini_deps.supplier_tags = Some(Arc::new(GeminiSupplierTags(Arc::clone(&supplier_tags))));
        gemini_deps.routing = Arc::clone(&live_routing);
        let gemini_subscription = crate::cp_wire::panel::build_gemini_crag_subscription(
            &env_map,
            &cfg.project_root,
            &cfg.data_dir,
            &host_plane,
            Arc::clone(&gemini_host),
        );
        if let Some(ref sub) = gemini_subscription {
            gemini_deps.crag = Some(sub.clone());
            gemini_deps.subscription = Some(sub.clone());
        }
        let gemini_panel = Arc::new(GeminiPanel::new(gemini_deps));
        let gemini_terminal = TerminalBridge::for_panel(Arc::clone(&gemini_panel));
        let _ = NoScheduler;
        let _panel_tickets_type: Option<PanelTerminalTickets> = None;

        let jev_builtins =
            gateway_risk::load_jev_builtins_graceful(&cfg.project_root, &cfg.data_dir);
        let jev_health = Arc::new(JudgeHealth::new());
        let http_direct = ReqwestClient::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| ReqwestClient::new());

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
            jev_builtins: Arc::clone(&jev_builtins),
            jev_health: Arc::clone(&jev_health),
            resync_wake: wired.topology_resync_wake(),
            http_direct: http_direct.clone(),
            codex_supervisor: Arc::clone(&codex_supervisor),
            handover: Arc::clone(&handover),
            cooldown_revalidator: Arc::clone(&cooldown_revalidator),
        });

        // 9. Scheduler event hub + full `cp_wire::panel::build` assembly.
        let sched_hub = Arc::new(SchedulerEventHub::new(engine.health().epoch.to_string()));
        let event_bridge =
            spawn_event_forwarder(&tokio_handle, Arc::clone(&engine), Arc::clone(&sched_hub));
        let restoring = Arc::new(AtomicBool::new(false));
        let database_url = cfg
            .database_url
            .clone()
            .or_else(|| env_map.get("VM2API_DATABASE_URL").map(str::to_owned))
            .unwrap_or_default();
        let pg_notify_active = !database_url.is_empty();

        let panel_parts = crate::cp_wire::panel::build(PanelInputs {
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
            live_routing,
            notify: Arc::clone(&notify_svc),
            usage: Arc::clone(&usage_deps),
            p6r: Arc::clone(&p6_runtime),
            policy_store: Arc::clone(&policy_store),
            gpt_policy: Arc::clone(&gpt_policy),
            credentials: Arc::clone(&credentials),
            price_catalog: Arc::clone(&wired.price_catalog),
            spec_registry: Arc::clone(&wired.spec_registry),
            host_memory: Arc::clone(&host_memory),
            risk: Arc::clone(wired.vm2_risk_engine().writer()),
            jev_builtins,
            jev_runtime: Arc::new(GatewayJevRuntime::new(Arc::clone(&jev_health))),
            jev_models: Arc::new(GatewayJevModelLister::new(http_direct.clone())),
            mutations: Arc::new(GatewayMutationObserver {
                trigger: Arc::clone(&trigger),
            }),
            gemini_panel,
            gemini_host,
            gemini_terminal: Arc::clone(&gemini_terminal),
            gemini_prefs: None,
            gemini_subscription,
            cp_routes_state: Arc::clone(&cp_routes_state),
            sched_events: Arc::clone(&sched_hub),
            http_client: http_direct,
            pg_notify_active,
        });

        // Attach backup restore full-reload hook.
        *panel_parts.backup.on_restored.write() = Some(Arc::new(FullReload {
            store: vm2_store.clone(),
            gateway_store: Arc::clone(&wired.store),
            plane: Arc::clone(&slot_plane),
            host: Arc::clone(&host_plane),
            routing: Arc::clone(&routing),
            on_resync,
            reloads: Arc::new(AtomicU64::new(0)),
        }));

        if let Some(ref svc) = panel_parts.state.slots {
            let _ = slots_cache_slot.set(Arc::clone(&svc.list_cache));
        }

        let panel_state = panel_parts.state;
        panel_state
            .lifecycle
            .set_role(panel_role_from_gateway(initial_gw_role));
        let router = panel_parts.router;

        // 10. Leader-gated background job runner (`vm2-jobs`).
        let jobs = JobRunner::new(tokio_handle, role.subscribe(), Duration::from_secs(2));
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

        // 10a. Pool notify monitor (`notify-monitor`).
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

        // 10b. `#4190` Codex quota cooldown out-of-band revalidation.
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

        // 10c. Official Claude usage probe monitor (`usage-probe-monitor`).
        let usage_for_job = Arc::clone(&usage_plane);
        let probe_interval =
            Duration::from_secs(usage_for_job.monitor().config().interval_sec.max(60) as u64);
        jobs.register(
            JobSpec::leader("usage-probe-monitor", probe_interval)
                .initial_delay(Duration::from_secs(25))
                .timeout(Duration::from_secs(120)),
            job(move |_ctx| {
                let u = Arc::clone(&usage_for_job);
                async move {
                    let _ = u.monitor().run_once().await;
                    Ok(JobOutcome::Done)
                }
            }),
        );

        // 10d. CRAG shop polling & subscription expiry refresh (Leader-only).
        if let Some(ref shop) = panel_parts.shop {
            vm2_crag::shop::jobs::register(
                &jobs,
                Arc::clone(shop),
                panel_parts.gemini_shop.clone(),
                crs_mock,
            );
        }
        vm2_crag::shop::jobs::register_subscription_refresh(
            &jobs,
            Arc::clone(&host_plane.subscription),
        );

        // 10e. Live telemetry producers feeding `LiveSources` → `wiring.rs` 238 node gate.
        let hm_job = Arc::clone(&host_memory);
        jobs.register(
            JobSpec::leader("host-memory-pressure", Duration::from_secs(15))
                .initial_delay(Duration::from_secs(5))
                .timeout(Duration::from_secs(10)),
            job(move |_ctx| {
                let hm = Arc::clone(&hm_job);
                async move {
                    hm.refresh();
                    Ok(JobOutcome::Done)
                }
            }),
        );
        let routing_for_health = Arc::clone(&routing);
        let pool_health = build_pool_health(
            cfg.project_root.clone(),
            &live_sources,
            Arc::new(move || (*routing_for_health.current()).clone()),
            Arc::clone(&engine),
        );
        let slots_for_health = Arc::clone(&slot_plane);
        jobs.register(
            JobSpec::leader("pool-maintenance", Duration::from_secs(5))
                .initial_delay(Duration::from_secs(2))
                .timeout(Duration::from_secs(15)),
            job(move |_ctx| {
                let ph = Arc::clone(&pool_health);
                let sp = Arc::clone(&slots_for_health);
                async move {
                    ph.housekeeping().await;
                    for rec in sp.records() {
                        let status = rec
                            .get("status")
                            .map(JsValue::to_js_string)
                            .unwrap_or_default()
                            .to_lowercase();
                        if status != "running" {
                            continue;
                        }
                        if vm2_slot::kind::is_codex_vm(&JsValue::Object(rec.clone())) {
                            continue;
                        }
                        if ph.node_offline(&rec) {
                            continue;
                        }
                        ph.refresh(&rec).await;
                    }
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
            "in-process Rust control plane mounted (single PG pool + SchedulerEngine + full P6/P6b/P8/P10 + dual-Redis dbmetrics + GitHub ReleaseSource)"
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
            activation_tasks: parking_lot::Mutex::new(Vec::new()),
        });

        // 11. Leader cold-start activation hooks (`panelwb::boot`, `local-egress`, `cluster` +
        //     `restore_slot_relays`, `crag` `subscription.recover(false)`, `panel-vms-prewarm`).
        if is_leader {
            rt.spawn_leader_activation_tasks(true);
        }

        rt
    }

    fn spawn_leader_activation_tasks(&self, start_cluster: bool) {
        let mut handles = self.activation_tasks.lock();
        for h in handles.drain(..) {
            h.abort();
        }

        let boot_store = self.vm2_store.clone();
        let boot_state = self.panel_state.clone();
        handles.push(tokio::spawn(async move {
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

    pub async fn dispatch_ws(&self, req: Request) -> Response {
        match self.router.clone().oneshot(req).await {
            Ok(resp) => resp,
            Err(infallible) => match infallible {},
        }
    }

    pub fn stop_leader_jobs_for_handover(&self) -> Vec<&'static str> {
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
        self.host.flush_stores().await;
        self.cluster.set_leader(false);
        self.cluster.demote_relays(false);
        self.panel_state.streams.close_all();
        self.gemini_terminal.close();
        info!(
            "Rust control plane demoted for blue-green handover (SSE + terminal WS closed 1001, relays demoted)"
        );
    }

    pub async fn begin_handover_demote(&self, timeout: Duration) {
        let _ = self.stop_leader_jobs_for_handover();
        let _ = self.wait_must_finish_jobs(timeout).await;
        self.finish_handover_demote().await;
    }

    pub async fn promote_to_leader(&self) {
        self.role.set_overlap(true);
        self.role.set_role(Vm2Role::Leader);
        self.panel_state.lifecycle.set_role(HandoverRole::Leader);
        self.host.reload_stores().await;
        self.cluster.set_leader(true);
        if let Err(e) = self.cluster.promote_to_leader().await {
            warn!(error = %e, "cluster relay promotion after SIGUSR2 reported error");
        }
        let local_codex_vms = collect_local_codex_vms(&self.vm_store);
        spawn_startup_shared_reconcile(
            Arc::clone(&self.codex_supervisor),
            local_codex_vms,
            (*self.routing.current()).clone(),
        );
        self.host_memory.refresh();
        self.spawn_leader_activation_tasks(false);
        info!(
            "Rust control plane promoted to Leader (relays, Codex reconcile, activation hooks & Leader jobs active)"
        );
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
        let _ = self.jobs.shutdown(Duration::from_secs(3)).await;
        self.codex_supervisor.stop_all_codex_kernels().await;
        self.host.flush_stores().await;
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
