use crate::config::{DATAPLANE_MODE, GatewayConfig};
#[cfg(test)]
use crate::cp_routes::vm_codex::write_codex_accounts;
use crate::cp_routes::vm_codex::{
    CODEX_DEFAULT_USER_AGENT, CODEX_OAUTH_CLIENT_ID, CODEX_OAUTH_SCOPE, CODEX_OAUTH_TOKEN_URL,
    codex_user_agent_override, host_proxy_url_for_vm, read_codex_accounts,
};
use crate::cp_wire::telemetry::{LiveSources, data_path_of};
use crate::handover::{
    GatewayRole, HandoverCoordinator, drain_and_persist_scheduler_state,
    hydrate_scheduler_state_from_store,
};
use crate::proxy::GatewayDataPlane;
use compact_str::CompactString;
use dashmap::DashMap;
use gateway_proto::{
    CLOUD_SPEC_REL_PATH, OVERRIDE_SPEC_REL_PATH, SPEC_OVERRIDE_ENV, SpecRegistry, SpecSourceTier,
    global_spec_registry,
};
use gateway_risk::{
    CragLicenseVerifier, JevHttpRequest, JevHttpResponse, JevHttpTransport, JevTransportError,
    LocalCragLicenseVerifier, PreDispatchGate, RemoteHttpJevClassifier, UnifiedPreDispatchGate,
    Vm2RiskEngine,
};
use gateway_store::{
    DbBackend, FleetSnapshotStore, GatewayCache, GatewayStore, SchedulerPersistenceStore,
    SidebandObservabilitySink, StoreError, is_vm_record_file, spawn_pg_notify_listener,
    spawn_redis_invalidation_subscriber, spawn_redis_reconnect_supervisor,
};
use gateway_upstream::{
    AgentSessionClient, AnthropicQuotaPersistEvent, AnthropicQuotaPersistHook, ApiDirectClient,
    ClusterDirectDialer, ClusterDirectLinkConfig, CodexAccessRefreshOutcome,
    CodexPerSlotRefreshHook, CodexRuntimePersistEvent, CodexRuntimePersistHook, CodexUdsClient,
    CragGeminiClient, CragUdsClient, FailoverRunner, GoogleAiPlanClient, GoogleAiPlanStore,
    PriceCatalog,
};
use parking_lot::Mutex;
use scheduler_core::SchedulerEngine;
use scheduler_core::snapshot::IndexedSnapshot;
use scheduler_proto::{
    ConfigSnapshot, ConfigSyncRequest, NodeTelemetryUpdate, NodeType, PoolConfig, Role,
    TelemetryBatchRequest, TelemetrySource,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{Notify, watch};
use tracing::{debug, info, warn};
use vm2_sched_helpers::slot::env::SlotEnv;
use vm2_sched_helpers::slot::jscompat_local::json::{JsObject, JsValue};
use vm2_sched_helpers::slot::kernel_config::{ManifestFs, ManifestStat};
use vm2_schedcfg::gate::{
    DataPath, GateLive, PoolCfg, SnapEntry, read_worker_files, resolve_gate_entry,
};
use vm2_schedcfg::telemetry::{BatchLive, LiveCtx, ProxyView, SlotGate, SlotLive};
use vm2_schedcfg::{BuildOutput, ManifestFsHandle, TopologyInput, drift};

/// Lightweight operational observability payload served at `GET /internal/v1/gateway/stats`.
#[derive(Clone, Debug, Serialize)]
pub struct GatewayStatsResponse {
    pub ok: bool,
    pub dataplane_mode: &'static str,
    pub role: &'static str,
    pub worker_threads: usize,
    pub inflight_streams: usize,
    pub active_leases: usize,
    pub active_session_gates: usize,
    pub dirty_deltas: usize,
    pub uptime_ms: u64,
    pub control_plane_bootstrapped: bool,
    pub db_driver: DbBackend,
    pub pg_pool_size: usize,
    pub pg_pool_available: usize,
    pub redis_configured: bool,
    pub redis_connected: bool,
    pub redis_circuit_open: bool,
    pub redis_state_configured: bool,
    pub redis_state_connected: bool,
    pub redis_state_circuit_open: bool,
    pub redis_state_separate: bool,
    pub l2_errors: u64,
    pub state_l2_errors: u64,
    pub log_queue_depth: usize,
    pub log_inflight: usize,
    pub billing_pending: usize,
    /// Finished requests which are not charged yet. Counts only requests with a hold.
    pub billing_uncharged_requests: usize,
    /// All bills in memory, also those which are charged and only wait for
    /// their cache refresh.
    pub billing_staged_bills: usize,
    pub background_tasks: Vec<&'static str>,
}

/// In-memory stats collector served by the HTTP gateway.
#[derive(Clone)]
pub struct GatewayStatsCollector {
    pub engine: Arc<SchedulerEngine>,
    pub handover: Arc<HandoverCoordinator>,
    pub store: Option<Arc<GatewayStore>>,
    pub worker_threads: usize,
    pub background_tasks: Arc<Vec<&'static str>>,
}

impl GatewayStatsCollector {
    pub fn snapshot(&self) -> GatewayStatsResponse {
        let sched = self.engine.health();
        let store_stats = self
            .store
            .as_ref()
            .map(|s| s.health_stats())
            .unwrap_or_default();
        let role = if self.handover.is_shutting_down() {
            "shutting_down"
        } else {
            match self.handover.role() {
                GatewayRole::Leader => "leader",
                GatewayRole::Standby => "standby",
                GatewayRole::Draining => "draining",
            }
        };
        GatewayStatsResponse {
            ok: !self.handover.is_shutting_down(),
            dataplane_mode: DATAPLANE_MODE,
            role,
            worker_threads: self.worker_threads,
            inflight_streams: self.handover.in_flight_count(),
            active_leases: sched.active_leases,
            active_session_gates: sched.active_session_gates,
            dirty_deltas: sched.dirty_deltas,
            uptime_ms: sched.uptime_ms,
            control_plane_bootstrapped: self.engine.is_control_plane_bootstrapped(),
            db_driver: store_stats.db_driver,
            pg_pool_size: store_stats.pg_pool_size,
            pg_pool_available: store_stats.pg_pool_available,
            redis_configured: store_stats.redis_configured,
            redis_connected: store_stats.redis_connected,
            redis_circuit_open: store_stats.redis_circuit_open,
            redis_state_configured: store_stats.redis_state_configured,
            redis_state_connected: store_stats.redis_state_connected,
            redis_state_circuit_open: store_stats.redis_state_circuit_open,
            redis_state_separate: store_stats.redis_state_separate,
            l2_errors: store_stats.l2_errors,
            state_l2_errors: store_stats.state_l2_errors,
            log_queue_depth: store_stats.log_queue_depth,
            log_inflight: store_stats.log_inflight,
            billing_pending: store_stats.billing_pending,
            billing_uncharged_requests: store_stats.billing_uncharged_requests,
            billing_staged_bills: store_stats.billing_staged_bills,
            background_tasks: (*self.background_tasks).clone(),
        }
    }
}

/// Per-slot failure details reported during `POST /internal/v1/spec/reload` CRAG fanout.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CragSlotReloadFailure {
    pub vm_id: String,
    pub error: String,
}

/// Summary of CRAG UDS `POST /internal/v1/spec/reload` fanout across active slots.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct CragSlotReloadSummary {
    pub attempted: usize,
    pub reloaded: usize,
    pub failed: Vec<CragSlotReloadFailure>,
}

/// JSON response payload served by `POST /internal/v1/spec/reload`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SpecReloadApiResponse {
    pub ok: bool,
    pub reloaded: bool,
    pub claude_version: String,
    pub spec_revision: String,
    pub spec_sha256: String,
    pub source_tier: SpecSourceTier,
    pub effective_path: Option<String>,
    pub fallback_warnings: Vec<String>,
    pub crag_slots: CragSlotReloadSummary,
}

/// Validate and parse the optional JSON body for `POST /internal/v1/spec/reload`.
/// Accepts empty body, `{}`, or `{"path": "<path>"}` and rejects unknown keys or `..` traversal.
pub fn parse_spec_reload_request_body(bytes: &[u8]) -> Result<Option<PathBuf>, String> {
    let trimmed = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map(|start| {
            let end = bytes
                .iter()
                .rposition(|b| !b.is_ascii_whitespace())
                .map(|i| i + 1)
                .unwrap_or(start);
            &bytes[start..end]
        })
        .unwrap_or(&[]);
    if trimmed.is_empty() {
        return Ok(None);
    }
    let val: serde_json::Value = serde_json::from_slice(trimmed)
        .map_err(|_| "spec reload body must be valid JSON".to_owned())?;
    let obj = val
        .as_object()
        .ok_or_else(|| "spec reload body must be a JSON object".to_owned())?;
    if let Some(unknown) = obj.keys().find(|k| k.as_str() != "path") {
        return Err(format!("unknown spec reload field: {unknown}"));
    }
    match obj.get("path") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(raw)) => {
            let p = raw.trim();
            if p.is_empty() || p.bytes().any(|b| b == 0 || b == b'\r' || b == b'\n') {
                return Err("path must be a valid non-empty string".to_owned());
            }
            let candidate = PathBuf::from(p);
            if candidate
                .components()
                .any(|c| matches!(c, Component::ParentDir))
            {
                return Err("path must not contain parent directory traversal".to_owned());
            }
            Ok(Some(candidate))
        }
        Some(_) => Err("path must be a string".to_owned()),
    }
}

/// Coordinates fail-closed 3-tier `SpecRegistry` reload + active CRAG slot UDS reload fanout.
#[derive(Clone)]
pub struct SpecReloadCoordinator {
    pub registry: Arc<SpecRegistry>,
    pub fleet_store: Option<Arc<dyn FleetSnapshotStore>>,
    pub crag_client: Option<Arc<CragUdsClient>>,
    pub sync_global_registry: bool,
}

impl SpecReloadCoordinator {
    pub fn new(
        registry: Arc<SpecRegistry>,
        fleet_store: Option<Arc<dyn FleetSnapshotStore>>,
        crag_client: Option<Arc<CragUdsClient>>,
    ) -> Self {
        Self {
            registry,
            fleet_store,
            crag_client,
            sync_global_registry: true,
        }
    }

    pub fn with_sync_global(mut self, sync_global: bool) -> Self {
        self.sync_global_registry = sync_global;
        self
    }

    /// Reload `SpecRegistry` fail-closed across the 3 tiers and push `POST /internal/v1/spec/reload`
    /// to every active CRAG slot over its UDS socket. Verifies each slot's returned `ok`,
    /// `spec_revision`, and `protocol_spec_sha256` against the gateway's active spec, and never
    /// reports `ok: true, reloaded: true` when an explicit override fails or any slot reload fails.
    pub async fn reload_and_fanout(&self, override_path: Option<&Path>) -> SpecReloadApiResponse {
        let outcome = self.registry.reload_with_override_path(override_path);
        if outcome.explicit_override_failed {
            return SpecReloadApiResponse {
                ok: false,
                reloaded: false,
                claude_version: outcome.claude_version,
                spec_revision: outcome.spec_revision,
                spec_sha256: outcome.spec_sha256,
                source_tier: outcome.source_tier,
                effective_path: outcome.effective_path.map(|p| p.display().to_string()),
                fallback_warnings: outcome.fallback_warnings,
                crag_slots: CragSlotReloadSummary::default(),
            };
        }

        if self.sync_global_registry {
            global_spec_registry().store_loaded((*self.registry.current()).clone());
        }

        let mut crag_slots = CragSlotReloadSummary::default();
        if let (Some(fleet), Some(crag)) = (&self.fleet_store, &self.crag_client) {
            let vms = fleet.list_vms();
            for vm in vms {
                let is_crag = vm.dataplane.eq_ignore_ascii_case("crag")
                    || vm.crag_kernel_version.is_some()
                    || vm.kernel_socket.is_some();
                if !is_crag {
                    continue;
                }
                crag_slots.attempted += 1;
                match crag
                    .reload_spec_for_vm(&vm, outcome.effective_path.as_deref())
                    .await
                {
                    Ok(slot_resp) => {
                        let rev_mismatch = !outcome.spec_revision.trim().is_empty()
                            && slot_resp.spec_revision.trim() != outcome.spec_revision.trim();
                        let hash_mismatch = !outcome.spec_sha256.trim().is_empty()
                            && !slot_resp
                                .protocol_spec_sha256
                                .trim()
                                .eq_ignore_ascii_case(outcome.spec_sha256.trim());
                        if !slot_resp.ok || rev_mismatch || hash_mismatch {
                            let reason = if !slot_resp.ok {
                                "slot returned ok=false".to_owned()
                            } else if hash_mismatch {
                                format!(
                                    "slot spec sha256 mismatch: expected {}, got {}",
                                    outcome.spec_sha256, slot_resp.protocol_spec_sha256
                                )
                            } else {
                                format!(
                                    "slot spec revision mismatch: expected {}, got {}",
                                    outcome.spec_revision, slot_resp.spec_revision
                                )
                            };
                            warn!(
                                vm_id = %vm.vm_id,
                                error = %reason,
                                "crag slot spec reload verification failed during gateway fanout"
                            );
                            crag_slots.failed.push(CragSlotReloadFailure {
                                vm_id: vm.vm_id.to_string(),
                                error: reason,
                            });
                        } else {
                            crag_slots.reloaded += 1;
                        }
                    }
                    Err(err) => {
                        warn!(
                            vm_id = %vm.vm_id,
                            error = %err,
                            "crag slot spec reload failed during gateway fanout"
                        );
                        crag_slots.failed.push(CragSlotReloadFailure {
                            vm_id: vm.vm_id.to_string(),
                            error: err.to_string(),
                        });
                    }
                }
            }
        }

        let all_slots_ok = crag_slots.failed.is_empty();
        SpecReloadApiResponse {
            ok: all_slots_ok,
            reloaded: all_slots_ok,
            claude_version: outcome.claude_version,
            spec_revision: outcome.spec_revision,
            spec_sha256: outcome.spec_sha256,
            source_tier: outcome.source_tier,
            effective_path: outcome.effective_path.map(|p| p.display().to_string()),
            fallback_warnings: outcome.fallback_warnings,
            crag_slots,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SpecFileSig {
    len: u64,
    mtime_nanos: u128,
}

fn spec_file_sig(path: &Path) -> Option<SpecFileSig> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some(SpecFileSig {
        len: meta.len(),
        mtime_nanos,
    })
}

fn watched_spec_paths(project_root: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::with_capacity(3);
    if let Ok(env_val) = std::env::var(SPEC_OVERRIDE_ENV) {
        let trimmed = env_val.trim();
        if !trimmed.is_empty() {
            paths.push(PathBuf::from(trimmed));
        }
    }
    paths.push(project_root.join(OVERRIDE_SPEC_REL_PATH));
    paths.push(project_root.join(CLOUD_SPEC_REL_PATH));
    paths.push(project_root.join(gateway_proto::LEGACY_CLOUD_SPEC_REL_PATH));
    paths
}

/// Spawn a graceful background watcher polling spec override & cloud spec files for hot-reload.
pub fn spawn_spec_hot_reload_watcher(
    project_root: PathBuf,
    coordinator: SpecReloadCoordinator,
    poll_interval: Duration,
    mut shutdown_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let interval = poll_interval.max(Duration::from_millis(100));
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_sigs: Vec<Option<SpecFileSig>> = watched_spec_paths(&project_root)
            .iter()
            .map(|p| spec_file_sig(p))
            .collect();

        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                _ = ticker.tick() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                    let paths = watched_spec_paths(&project_root);
                    let cur_sigs: Vec<Option<SpecFileSig>> =
                        paths.iter().map(|p| spec_file_sig(p)).collect();
                    if cur_sigs != last_sigs {
                        last_sigs = cur_sigs;
                        let resp = coordinator.reload_and_fanout(None).await;
                        info!(
                            claude_version = %resp.claude_version,
                            spec_revision = %resp.spec_revision,
                            source_tier = resp.source_tier.as_str(),
                            crag_reloaded = resp.crag_slots.reloaded,
                            crag_attempted = resp.crag_slots.attempted,
                            "spec hot-reload watcher applied updated protocol spec"
                        );
                    }
                }
            }
        }
    })
}

/// Production `reqwest::Client` implementation of [`JevHttpTransport`] injected into
/// [`RemoteHttpJevClassifier`] so `UnifiedPreDispatchGate` Stage 5 runs live `/v1/systemone`
/// classification instead of `NoopJevClassifier`.
#[derive(Clone, Debug)]
pub struct ReqwestJevTransport {
    client: reqwest::Client,
}

impl Default for ReqwestJevTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl ReqwestJevTransport {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .pool_max_idle_per_host(32)
            .tcp_keepalive(Duration::from_secs(30))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { client }
    }
}

#[async_trait::async_trait]
impl JevHttpTransport for ReqwestJevTransport {
    async fn post_json(&self, req: JevHttpRequest) -> Result<JevHttpResponse, JevTransportError> {
        let mut builder = self.client.post(&req.url).timeout(req.timeout);
        for (name, val) in req.headers {
            builder = builder.header(name, val);
        }
        let resp = builder.body(req.body).send().await.map_err(|e| {
            if e.is_timeout() {
                JevTransportError::Timeout
            } else if e.is_connect() || e.is_request() {
                JevTransportError::Network(e.to_string())
            } else {
                JevTransportError::Other(e.to_string())
            }
        })?;
        let status = resp.status().as_u16();
        let request_id = resp
            .headers()
            .get("x-request-id")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 256)
            .map(str::to_owned);
        let bytes = resp.bytes().await.map_err(|e| {
            if e.is_timeout() {
                JevTransportError::Timeout
            } else {
                JevTransportError::Network(e.to_string())
            }
        })?;
        Ok(JevHttpResponse {
            status,
            body: bytes.to_vec(),
            request_id,
        })
    }
}

/// Refresh the 3-layer [`PriceCatalog`] from DB `settings['model_price_overrides']` and
/// `settings['price_catalog_modelsdev']` (graceful no-op if tables/rows are absent).
pub async fn refresh_price_catalog_from_db(
    store: &SchedulerPersistenceStore,
    catalog: &PriceCatalog,
) -> bool {
    let seq = catalog.begin_refresh();
    match store.load_price_settings().await {
        Ok((overrides, models_dev)) => {
            catalog.commit_settings_json(seq, overrides.as_ref(), models_dev.as_ref());
            true
        }
        Err(e) => {
            debug!(error = %e, "refresh_price_catalog_from_db failed");
            false
        }
    }
}

/// Refresh [`ClusterDirectDialer`] target table from DB `cluster_node_direct_links`
/// (decrypting `enc:v1:...` tokens via `VM2API_DB_SECRET` / `KIN_DB_SECRET`).
pub async fn refresh_cluster_direct_links_from_db(
    store: &SchedulerPersistenceStore,
    dialer: &ClusterDirectDialer,
) -> usize {
    let rows = match store.load_cluster_direct_links().await {
        Ok(rows) => rows,
        Err(e) => {
            warn!(error = %e, "rust topology: refresh_cluster_direct_links_from_db failed");
            return 0;
        }
    };
    let mut configs = Vec::with_capacity(rows.len());
    for row in rows {
        match ClusterDirectLinkConfig::from_db_row(
            row.node_id.clone(),
            &row.address,
            Some(row.port),
            &row.raw_token,
            row.cert_sha256.as_deref(),
            None,
        ) {
            Ok(cfg) => configs.push(cfg),
            Err(e) => {
                warn!(
                    node_id = %row.node_id,
                    error = %e,
                    "skipping invalid cluster_node_direct_links row"
                );
            }
        }
    }
    let count = configs.len();
    dialer.replace_links(configs);
    count
}

/// Sync operational VM readiness facts from `RuntimeViewStore` (`vms/*.json`) into
/// `SchedulerEngine` using `TelemetrySource::ControlPlane` so Rust dataplane-owned
/// quota/busy/auth_dead telemetry is never clobbered.
///
/// Once a control-plane bootstrap has been applied (`engine.is_control_plane_bootstrapped()`), it
/// owns live `schedulable=true` and `plan_tier` evaluation: disk sync only enforces explicit
/// hard-down states (`!vm.schedulable`, stopped/error/dead/disabled/creating, or explicit
/// `proxy_ready=false`) and never resurrects a gated unschedulable VM or clobbers
/// `proxy_ready=true` on VMs using managed `proxy_id` egress.
pub fn sync_runtime_vm_telemetry(
    fleet: &dyn FleetSnapshotStore,
    engine: &SchedulerEngine,
) -> usize {
    let vms = fleet.list_vms();
    if vms.is_empty() {
        return 0;
    }
    let bootstrapped = engine.is_control_plane_bootstrapped();
    let updates: Vec<NodeTelemetryUpdate> = vms
        .into_iter()
        .filter_map(|vm| {
            let status_hard_down = vm.status.eq_ignore_ascii_case("stopped")
                || vm.status.eq_ignore_ascii_case("error")
                || vm.status.eq_ignore_ascii_case("dead")
                || vm.status.eq_ignore_ascii_case("disabled")
                || vm.status.eq_ignore_ascii_case("creating");
            let disk_schedulable = vm.schedulable && !status_hard_down;
            let schedulable = if !disk_schedulable {
                Some(false)
            } else if !bootstrapped {
                Some(true)
            } else {
                None
            };
            let proxy_ready = if !vm.proxy_ready {
                Some(false)
            } else if !bootstrapped {
                Some(true)
            } else {
                None
            };
            let plan_tier = if !bootstrapped {
                vm.plan_tier.clone().map(Some)
            } else {
                None
            };
            if schedulable.is_none() && proxy_ready.is_none() && plan_tier.is_none() {
                return None;
            }
            Some(NodeTelemetryUpdate {
                node_key: vm.node_key.clone(),
                schedulable,
                proxy_ready,
                plan_tier,
                ..NodeTelemetryUpdate::default()
            })
        })
        .collect();
    if updates.is_empty() {
        return 0;
    }
    engine
        .update_telemetry_from(
            TelemetrySource::ControlPlane,
            TelemetryBatchRequest {
                source: TelemetrySource::ControlPlane,
                nodes: updates,
            },
        )
        .updated
}

/// Waits until the published topology no longer lacks the Gemini host inventory. Hosts without
/// Gemini never report it missing.
pub async fn wait_gemini_inventory(engine: &SchedulerEngine, max: Duration) -> bool {
    tokio::time::timeout(max, async {
        while engine.config_snapshot().raw.gemini_inventory_unavailable {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .is_ok()
}

/// Hydrate or refresh [`SchedulerEngine`] topology directly from PG18 (`scheduler_pools`,
/// `scheduler_pool_members`, `proxies`) + [`FleetSnapshotStore`] while no control-plane bootstrap
/// (`/internal/v1/bootstrap`) has been applied. Returns `false` immediately once `is_control_plane_bootstrapped()`.
pub async fn refresh_topology_from_db(
    store: &SchedulerPersistenceStore,
    fleet: &dyn FleetSnapshotStore,
    engine: &SchedulerEngine,
) -> bool {
    match try_refresh_topology_from_db(store, fleet, engine).await {
        Ok(applied) => applied,
        Err(e) => {
            debug!(error = %e, "refresh_topology_from_db failed");
            false
        }
    }
}

async fn try_refresh_topology_from_db(
    store: &SchedulerPersistenceStore,
    fleet: &dyn FleetSnapshotStore,
    engine: &SchedulerEngine,
) -> Result<bool, StoreError> {
    if engine.is_control_plane_bootstrapped() {
        return Ok(false);
    }
    let Some(snapshot) = store.load_topology_snapshot(fleet).await? else {
        return Ok(false);
    };
    let applied = engine.hydrate_topology_from_db(snapshot);
    if applied {
        debug!("hydrated scheduler topology snapshot directly from PG18");
    }
    Ok(applied)
}

pub(crate) fn should_wake_metadata_sync(prefixes: &[String]) -> bool {
    prefixes.iter().any(|p| {
        p.starts_with("settings")
            || p.starts_with("entity:setting")
            || p.starts_with("cluster_node_direct_links")
            || p.starts_with("entity:cluster_node_direct_links")
            || p.starts_with("scheduler_pools")
            || p.starts_with("entity:scheduler_pools")
            || p.starts_with("sched:")
            || p.starts_with("entity:api_endpoints")
            || p.starts_with("api_endpoints")
            || p.starts_with("entity:proxies")
            || p.starts_with("proxies")
            || p.starts_with("entity:accounts")
            || p.starts_with("entity:vms")
            || p.starts_with("entity:gemini")
            || p.starts_with("gemini")
            || p.starts_with("entity:codex")
            || p.starts_with("codex")
            || p.starts_with("entity:cluster_nodes")
            || p.contains("price")
            || p.contains("direct_link")
    })
}

// ---------------------------------------------------------------------------
// Authoritative scheduler topology controller
// ---------------------------------------------------------------------------

const RUST_TOPOLOGY_TICK_INTERVAL: Duration = Duration::from_secs(2);
const TELEMETRY_FULL_HEARTBEAT_MS: u64 = 45_000;
const AUTO_TIER_CHECK_INTERVAL_MS: u64 = 30_000;
const CONFIG_SYNC_RETRY_MIN_MS: u64 = 10_000;
const CONFIG_SYNC_RETRY_MAX_MS: u64 = 60_000;
const HANDOVER_LOAD_MAX_AGE_MS: u64 = 15_000;
#[cfg(unix)]
const DEFAULT_GEMINI_HOST_SOCKET: &str = "/run/vm2api-gemini/control.sock";
const DEFAULT_GEMINI_HOST_LIST_TIMEOUT_MS: u64 = 10_000;
const MIN_GEMINI_HOST_LIST_TIMEOUT_MS: u64 = 500;
/// Cap max `/list` timeout at 15s (combined with freshness reuse + 5s promotion budget,
/// concurrent background tick + `SIGUSR2` promotion always finishes well inside `bg-deploy.sh`'s
/// 40s activation window).
const MAX_GEMINI_HOST_LIST_TIMEOUT_MS: u64 = 15_000;
const PROMOTION_GEMINI_HOST_LIST_TIMEOUT: Duration = Duration::from_secs(5);
const GEMINI_HOST_LIST_FRESH_TTL: Duration = Duration::from_secs(5);
const GEMINI_HOST_LIST_RETRY_MIN_MS: u64 = 5_000;
const GEMINI_HOST_LIST_RETRY_MAX_MS: u64 = 60_000;
#[cfg(unix)]
const GEMINI_HOST_LIST_MAX_BYTES: usize = 16 * 1024 * 1024;
// Cover a slow account check, but never keep renewing a disconnected host's inventory.
const GEMINI_HOST_LIST_MAX_AGE: Duration = Duration::from_secs(60);

/// `std::fs` implementation of `vm2_schedcfg::ManifestFs` for CRAG manifest capability lookup.
#[derive(Clone, Copy, Debug, Default)]
struct StdManifestFs;

impl ManifestFs for StdManifestFs {
    fn lstat(&self, path: &str) -> Option<ManifestStat> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        let ft = meta.file_type();
        Some(ManifestStat {
            is_file: ft.is_file(),
            is_symlink: ft.is_symlink(),
            len: meta.len(),
        })
    }

    fn read_to_string(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }
}

/// `#lastPushedTelemetryByKey` + `#lastFullTelemetryPushAt` (scheduler-runtime.mjs:4709-4766):
/// 2s diff dedup + 45s full heartbeat + full push on config sync or node removal.
#[derive(Default)]
struct PushedTelemetryState {
    by_key: HashMap<String, String>,
    last_full_at: u64,
    // Plugin decisions committed after this topology read started supersede its PG snapshot.
    degraded_changes: HashMap<CompactString, (bool, bool)>,
}

impl PushedTelemetryState {
    fn reset(&mut self) {
        self.by_key.clear();
        self.last_full_at = 0;
    }

    fn select(&mut self, mut batch: Vec<Value>, now_ms: u64, diff: bool) -> Vec<Value> {
        if batch.is_empty() {
            self.by_key.clear();
            return batch;
        }
        if !self.degraded_changes.is_empty() {
            for row in &mut batch {
                if let Some(key) = row["node_key"].as_str()
                    && let Some(&(degraded, restricted)) = self.degraded_changes.get(key)
                {
                    row["openai_degraded"] = Value::Bool(degraded);
                    row["openai_degraded_restricted"] = Value::Bool(restricted);
                }
            }
        }
        let serialized: Vec<(String, String)> = batch
            .iter()
            .map(|u| {
                (
                    u.get("node_key")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    u.to_string(),
                )
            })
            .collect();
        let full_due = !diff
            || self.last_full_at == 0
            || now_ms.saturating_sub(self.last_full_at) >= TELEMETRY_FULL_HEARTBEAT_MS;
        let has_removed = !full_due
            && !self.by_key.is_empty()
            && self
                .by_key
                .keys()
                .any(|k| !serialized.iter().any(|(s, _)| s == k));
        if full_due || has_removed {
            self.by_key = serialized.into_iter().collect();
            self.last_full_at = now_ms;
            return batch;
        }
        let mut changed = Vec::new();
        for ((key, json_str), upd) in serialized.into_iter().zip(batch) {
            if self.by_key.get(&key) != Some(&json_str) {
                self.by_key.insert(key, json_str);
                changed.push(upd);
            }
        }
        changed
    }
}

#[derive(Clone)]
struct LastTopologyBuild {
    out: BuildOutput,
    records_fingerprint: u64,
    routing_version: u64,
}

struct DiskTopologyScan {
    raw_vms: Vec<Value>,
    raw_by_id: HashMap<String, Value>,
    records_fingerprint: u64,
    worker_files: HashMap<String, (vm2_schedcfg::gate::WorkerProxy, String)>,
    slot_account_uuids: HashMap<String, String>,
    external_in_flight: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq)]
struct GeminiHostListView {
    environments: Vec<Value>,
    payload_mode_subscription: bool,
    oauth_runtime_issue: bool,
}

#[derive(Debug, PartialEq)]
enum GeminiHostListFetch {
    Loaded(GeminiHostListView),
    SocketAbsent,
    TransientError(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GeminiFetchPolicy {
    /// Background tick or startup: fetch unless in failure backoff.
    Normal,
    /// Drift rebuild or config retry: reuse cached view if freshly loaded within
    /// `GEMINI_HOST_LIST_FRESH_TTL`, and NEVER violate active failure backoff.
    ReuseIfFresh,
    /// Scheduled host retry, after its backoff expired.
    ForceRetryProbe,
    /// Standby promotion (`SIGUSR2`): reuse cached view if freshly loaded within
    /// `GEMINI_HOST_LIST_FRESH_TTL`, respect active failure backoff, and cap any fresh probe
    /// timeout to `PROMOTION_GEMINI_HOST_LIST_TIMEOUT`.
    Promotion,
}

/// Independent normal config retry state (`P1-2`): strictly separated from Gemini host probe
/// backoff so a pending config rebuild can NEVER be starved by ongoing Gemini `/list` errors.
#[derive(Clone, Copy, Debug, Default)]
struct ConfigRetryState {
    dirty: bool,
    retry_at_ms: u64,
    delay_ms: u64,
}

impl ConfigRetryState {
    fn is_due(&self, now_ms: u64) -> bool {
        self.dirty && now_ms >= self.retry_at_ms
    }

    fn mark_dirty(&mut self, now_ms: u64, min_delay_ms: u64) {
        self.dirty = true;
        let base = min_delay_ms.max(1);
        let delay = if self.delay_ms == 0 {
            base
        } else {
            (self.delay_ms.saturating_mul(2)).min(CONFIG_SYNC_RETRY_MAX_MS.max(base))
        };
        self.delay_ms = delay;
        self.retry_at_ms = now_ms.saturating_add(delay);
    }

    fn clear(&mut self) {
        self.dirty = false;
        self.retry_at_ms = 0;
        self.delay_ms = 0;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum GeminiRefresh {
    #[default]
    Current,
    Requested,
    AwaitingInventory,
}

/// Retains the last authoritative Gemini host `/list` snapshot across transient `control.sock`
/// failures (timeout, refused, IO/HTTP/JSON error) with bounded exponential backoff, matching
/// legacy Node `GeminiScheduler.listEnvironments()` so high-density Gemini nodes are never
/// wiped out of `SchedulerEngine` on a slow `/list` reply.
///
/// Socket removal or a valid empty list clears the environments immediately. Transient
/// failures never extend the upstream inventory's maximum age.
#[derive(Clone, Debug, Default)]
struct GeminiHostCache {
    refresh: GeminiRefresh,
    deferred_post_mutation: bool,
    inventory: GeminiHostInventory,
    // Only remember whether this host served environments. Socket removal
    // still revokes every grant, and an authoritative empty list clears this.
    had_environments: bool,
    last_loaded_at: Option<tokio::time::Instant>,
    next_retry_at_ms: u64,
    backoff_ms: u64,
    consecutive_errors: u32,
}

type GeminiHostCacheUpdate = (
    Option<Arc<GeminiHostListView>>,
    Option<&'static str>,
    Option<(u64, u64)>,
);

impl GeminiHostCache {
    fn is_fresh(&self, now_instant: tokio::time::Instant) -> bool {
        self.inventory.last.is_some()
            && self.last_loaded_at.is_some_and(|at| {
                now_instant.saturating_duration_since(at) < GEMINI_HOST_LIST_FRESH_TTL
            })
    }

    fn is_retry_due(&self, now_ms: u64) -> bool {
        self.consecutive_errors > 0 && now_ms >= self.next_retry_at_ms
    }

    fn should_fetch(
        &self,
        now_ms: u64,
        now_instant: tokio::time::Instant,
        policy: GeminiFetchPolicy,
    ) -> bool {
        match policy {
            GeminiFetchPolicy::ForceRetryProbe => true,
            GeminiFetchPolicy::Normal => {
                self.next_retry_at_ms == 0 || now_ms >= self.next_retry_at_ms
            }
            GeminiFetchPolicy::ReuseIfFresh | GeminiFetchPolicy::Promotion => {
                if self.is_fresh(now_instant) {
                    return false;
                }
                self.next_retry_at_ms == 0 || now_ms >= self.next_retry_at_ms
            }
        }
    }

    fn cached_view(&mut self) -> Option<Arc<GeminiHostListView>> {
        let view = self.inventory.resolve(None, tokio::time::Instant::now());
        if view.is_none() && self.next_retry_at_ms > 0 {
            // Expiry can happen on a skipped probe. Keep an earlier deadline intact.
            self.next_retry_at_ms = self
                .next_retry_at_ms
                .min(current_epoch_ms().saturating_add(GEMINI_HOST_LIST_RETRY_MIN_MS));
        }
        view
    }

    fn pending_retry(&self) -> Option<(u64, u64)> {
        (self.next_retry_at_ms > 0 && self.backoff_ms > 0)
            .then_some((self.next_retry_at_ms, self.backoff_ms))
    }

    /// Apply a `fetch_gemini_host_list` outcome, returning `(effective_view, transient_stage, retry_schedule)`.
    fn apply_fetch(
        &mut self,
        fetch: GeminiHostListFetch,
        now_ms: u64,
        now_instant: tokio::time::Instant,
    ) -> GeminiHostCacheUpdate {
        match fetch {
            GeminiHostListFetch::Loaded(view) => {
                self.had_environments = !view.environments.is_empty();
                let view = self.inventory.resolve(Some(view), now_instant);
                self.last_loaded_at = Some(now_instant);
                self.next_retry_at_ms = 0;
                self.backoff_ms = 0;
                self.consecutive_errors = 0;
                (view, None, None)
            }
            GeminiHostListFetch::SocketAbsent => {
                self.inventory.last = None;
                self.last_loaded_at = None;
                self.next_retry_at_ms = 0;
                self.backoff_ms = 0;
                self.consecutive_errors = 0;
                (None, None, None)
            }
            GeminiHostListFetch::TransientError(stage) => {
                self.last_loaded_at = None;
                self.consecutive_errors = self.consecutive_errors.saturating_add(1);
                let view = self.inventory.resolve(None, now_instant);
                let delay = if self.backoff_ms == 0
                    || view.as_ref().is_none_or(|v| v.environments.is_empty())
                {
                    GEMINI_HOST_LIST_RETRY_MIN_MS
                } else {
                    (self.backoff_ms.saturating_mul(2)).min(GEMINI_HOST_LIST_RETRY_MAX_MS)
                };
                self.backoff_ms = delay;
                let retry_at = now_ms.saturating_add(delay);
                self.next_retry_at_ms = retry_at;
                (view, Some(stage), Some((retry_at, delay)))
            }
        }
    }
}

type AccountSnapshotRow = (String, Option<Value>, Option<Value>);

struct PgTopologyReads {
    openai_degraded_res: Result<Option<HashMap<String, bool>>, String>,
    pools_res: Result<Vec<Value>, String>,
    accounts_res: Result<Vec<AccountSnapshotRow>, String>,
    endpoints_res: Result<Vec<Value>, String>,
    codex_rt_res: Result<HashMap<String, Value>, String>,
    gemini_owners_res: Result<Vec<(String, String)>, String>,
    proxies_res: Result<Vec<Value>, String>,
    risk_res: Result<Option<Value>, String>,
    proxy_cfg_res: Result<Option<Value>, String>,
    gemini_prefs_res: Result<Option<Value>, String>,
    cred_health_setting_res: Result<Option<Value>, String>,
    daily_used_res: Result<HashMap<String, u32>, String>,
    cluster_nodes_res: Result<HashSet<String>, String>,
}

struct ValidatedPgTopologyReads {
    openai_degraded: Option<HashMap<String, bool>>,
    db_pools: Vec<Value>,
    account_snaps: Vec<AccountSnapshotRow>,
    api_endpoints: Vec<Value>,
    codex_runtime: HashMap<String, Value>,
    gemini_owners: Vec<(String, String)>,
    proxies: Vec<Value>,
    risk_audit_policy: Option<Value>,
    proxy_cfg: Option<Value>,
    gemini_prefs: Option<Value>,
    cred_health_setting: Option<Value>,
    daily_sessions_used: HashMap<String, u32>,
    cluster_node_ids: HashSet<String>,
}

struct PgGatherError {
    failed_query: &'static str,
    error: String,
    now_u64: u64,
}

impl PgTopologyReads {
    /// Exhaustively validate every PG topology query fail-closed (no `.ok()` / `.unwrap_or_default()`
    /// fallback). Adding a new field to `PgTopologyReads` without handling it here is a compile error.
    fn try_into_validated(self) -> Result<ValidatedPgTopologyReads, (&'static str, String)> {
        let Self {
            openai_degraded_res,
            pools_res,
            accounts_res,
            endpoints_res,
            codex_rt_res,
            gemini_owners_res,
            proxies_res,
            risk_res,
            proxy_cfg_res,
            gemini_prefs_res,
            cred_health_setting_res,
            daily_used_res,
            cluster_nodes_res,
        } = self;
        Ok(ValidatedPgTopologyReads {
            openai_degraded: openai_degraded_res.map_err(|e| ("openai_degraded_restricted", e))?,
            db_pools: pools_res.map_err(|e| ("db_pools", e))?,
            account_snaps: accounts_res.map_err(|e| ("account_snapshots", e))?,
            api_endpoints: endpoints_res.map_err(|e| ("api_endpoints", e))?,
            codex_runtime: codex_rt_res.map_err(|e| ("codex_runtime", e))?,
            gemini_owners: gemini_owners_res.map_err(|e| ("gemini_owners", e))?,
            proxies: proxies_res.map_err(|e| ("proxies", e))?,
            risk_audit_policy: risk_res.map_err(|e| ("risk_audit_policy", e))?,
            proxy_cfg: proxy_cfg_res.map_err(|e| ("proxy_pool_config", e))?,
            gemini_prefs: gemini_prefs_res.map_err(|e| ("gemini_slot_prefs", e))?,
            cred_health_setting: cred_health_setting_res
                .map_err(|e| ("credential_health_policy", e))?,
            daily_sessions_used: daily_used_res.map_err(|e| ("daily_sessions_used", e))?,
            cluster_node_ids: cluster_nodes_res.map_err(|e| ("cluster_node_ids", e))?,
        })
    }
}

#[async_trait::async_trait]
trait TopologyDataPort: Send + Sync {
    async fn hydrate_startup(&self, engine: &SchedulerEngine) -> Result<(), String>;
    fn routing_snapshot(&self) -> Arc<gateway_store::RoutingSnapshot>;
    fn routing_applied(&self, _snapshot: Arc<gateway_store::RoutingSnapshot>) {}
    fn set_scope_accounts(&self, accounts: HashMap<String, Arc<Value>>);
    fn set_gemini_models(&self, _models: HashMap<String, Arc<Vec<String>>>) {}
    fn set_gemini_host_profiles(
        &self,
        _profiles: HashMap<String, Arc<gateway_store::GeminiEnvHostProfile>>,
    ) {
    }
    async fn load_pg(&self, day_key: &str) -> PgTopologyReads;
    async fn load_codex_daily_images_used(
        &self,
        _day_start_iso: &str,
    ) -> Result<HashMap<String, u32>, String> {
        Ok(HashMap::new())
    }
    async fn fetch_gemini(&self, timeout: Duration, body: &mut Vec<u8>) -> GeminiHostListFetch;
}

struct StoreTopologyDataPort {
    store: Arc<GatewayStore>,
}

#[async_trait::async_trait]
impl TopologyDataPort for StoreTopologyDataPort {
    async fn hydrate_startup(&self, engine: &SchedulerEngine) -> Result<(), String> {
        hydrate_scheduler_state_from_store(engine, &self.store.scheduler_store, "startup")
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn set_scope_accounts(&self, accounts: HashMap<String, Arc<Value>>) {
        self.store.runtime_view.set_scope_accounts(accounts);
    }

    fn set_gemini_models(&self, models: HashMap<String, Arc<Vec<String>>>) {
        self.store.runtime_view.set_gemini_models(models);
    }

    fn set_gemini_host_profiles(
        &self,
        profiles: HashMap<String, Arc<gateway_store::GeminiEnvHostProfile>>,
    ) {
        self.store.runtime_view.set_gemini_host_profiles(profiles);
    }

    fn routing_snapshot(&self) -> Arc<gateway_store::RoutingSnapshot> {
        self.store.runtime_view.routing()
    }

    fn routing_applied(&self, snapshot: Arc<gateway_store::RoutingSnapshot>) {
        self.store.runtime_view.record_scheduler_routing(snapshot);
    }

    async fn load_pg(&self, day_key: &str) -> PgTopologyReads {
        let s = &self.store.scheduler_store;
        let (
            openai_degraded_res,
            pools_res,
            accounts_res,
            endpoints_res,
            codex_rt_res,
            gemini_owners_res,
            proxies_res,
            risk_res,
            proxy_cfg_res,
            gemini_prefs_res,
            cred_health_setting_res,
            daily_used_res,
            cluster_nodes_res,
        ) = tokio::join!(
            s.load_topology_openai_degraded(),
            s.load_topology_db_pools(),
            s.load_topology_account_snapshots(),
            s.load_topology_api_endpoints(),
            s.load_topology_codex_runtime(),
            s.load_topology_gemini_owners(),
            s.load_topology_proxies(),
            s.load_setting_json("risk_audit_policy"),
            s.load_setting_json("proxy_pool_config"),
            s.load_setting_json("gemini_slot_prefs"),
            s.load_setting_json("credential_health_policy"),
            s.load_topology_daily_sessions_used(day_key),
            s.load_topology_cluster_node_ids(),
        );
        PgTopologyReads {
            openai_degraded_res: openai_degraded_res.map_err(|e| e.to_string()),
            pools_res: pools_res.map_err(|e| e.to_string()),
            accounts_res: accounts_res.map_err(|e| e.to_string()),
            endpoints_res: endpoints_res.map_err(|e| e.to_string()),
            codex_rt_res: codex_rt_res.map_err(|e| e.to_string()),
            gemini_owners_res: gemini_owners_res.map_err(|e| e.to_string()),
            proxies_res: proxies_res.map_err(|e| e.to_string()),
            risk_res: risk_res.map_err(|e| e.to_string()),
            proxy_cfg_res: proxy_cfg_res.map_err(|e| e.to_string()),
            gemini_prefs_res: gemini_prefs_res.map_err(|e| e.to_string()),
            cred_health_setting_res: cred_health_setting_res.map_err(|e| e.to_string()),
            daily_used_res: daily_used_res.map_err(|e| e.to_string()),
            cluster_nodes_res: cluster_nodes_res.map_err(|e| e.to_string()),
        }
    }

    async fn load_codex_daily_images_used(
        &self,
        day_start_iso: &str,
    ) -> Result<HashMap<String, u32>, String> {
        self.store
            .scheduler_store
            .load_topology_codex_daily_images_used(day_start_iso)
            .await
            .map_err(|e| e.to_string())
    }

    async fn fetch_gemini(&self, timeout: Duration, body: &mut Vec<u8>) -> GeminiHostListFetch {
        #[cfg(unix)]
        return fetch_gemini_host_list_into(&resolve_gemini_host_socket_path(), timeout, body)
            .await;
        #[cfg(not(unix))]
        {
            let _ = (timeout, body);
            GeminiHostListFetch::SocketAbsent
        }
    }
}

#[cfg(any(unix, test))]
fn parse_gemini_host_list(body: &[u8]) -> Result<GeminiHostListView, &'static str> {
    let mut parsed: Value = serde_json::from_slice(body).map_err(|_| "json_parse")?;
    if parsed.get("ok") == Some(&Value::Bool(false)) {
        return Err("host_error");
    }
    let Value::Array(environments) = parsed
        .get_mut("environments")
        .ok_or("invalid_payload")?
        .take()
    else {
        return Err("invalid_payload");
    };
    for env in &environments {
        if !env["id"]
            .as_str()
            .is_some_and(vm2_gemini_admin::panel::valid_id)
        {
            return Err("invalid_payload");
        }
    }
    Ok(GeminiHostListView {
        environments,
        payload_mode_subscription: parsed.get("payload_mode").and_then(Value::as_str)
            == Some("crag_subscription"),
        oauth_runtime_issue: parsed.get("oauth_runtime_issue") == Some(&Value::Bool(true)),
    })
}

#[derive(Clone, Debug, Default)]
struct GeminiHostInventory {
    last: Option<(tokio::time::Instant, Arc<GeminiHostListView>)>,
}

impl GeminiHostInventory {
    fn resolve(
        &mut self,
        fetched: Option<GeminiHostListView>,
        now: tokio::time::Instant,
    ) -> Option<Arc<GeminiHostListView>> {
        if let Some(view) = fetched {
            // A successful empty list is authoritative, including after the last slot is removed.
            self.last = Some((now, Arc::new(view)));
        } else if let Some((at, _)) = &self.last {
            if now.duration_since(*at) >= GEMINI_HOST_LIST_MAX_AGE {
                self.last = None;
            }
        }
        self.last.as_ref().map(|(_, view)| Arc::clone(view))
    }
}

struct GatheredTopology {
    routing_snapshot: Arc<gateway_store::RoutingSnapshot>,
    input: TopologyInput,
    records_fingerprint: u64,
    routing_version: u64,
    raw_by_id: HashMap<String, Value>,
    by_account: Vec<(String, SnapEntry)>,
    worker_files: HashMap<String, (vm2_schedcfg::gate::WorkerProxy, String)>,
    slot_account_uuids: HashMap<String, String>,
    external_in_flight: Map<String, Value>,
    proxy_rows: Vec<JsObject>,
    ipv6_enabled: bool,
    daily_sessions_used: HashMap<String, u32>,
    codex_daily_images_used: Option<HashMap<String, u32>>,
    daily_gate_enabled: bool,
    codex_daily_gate_enabled: bool,
    cluster_node_ids: HashSet<String>,
    gemini_inventory_stale: bool,
    gemini_inventory_unavailable: bool,
    gemini_host_profiles: HashMap<String, Arc<gateway_store::GeminiEnvHostProfile>>,
    /// Whether `input.codex_runtime` was read (an empty map then means no rows).
    codex_runtime_read: crate::codex_cooldown_revalidation::RuntimeRows,
}

fn current_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn fnv1a_mix(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
    }
    hash
}

fn scan_disk_topology(
    project_root: &Path,
    data_dir: &Path,
    run_root: &str,
    now_ms: u64,
) -> DiskTopologyScan {
    let vms_dir = project_root.join("vms");
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&vms_dir) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_vm_record_file(&name) {
                entries.push((name, entry.path()));
            }
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut fp: u64 = 0xcbf2_9ce4_8422_2325;
    let mut raw_vms = Vec::with_capacity(entries.len());
    let mut raw_by_id = HashMap::with_capacity(entries.len());
    let mut worker_files = HashMap::with_capacity(entries.len());
    let mut slot_account_uuids = HashMap::with_capacity(entries.len());
    let project_str = project_root.to_string_lossy();

    for (name, path) in entries {
        fp = fnv1a_mix(fp, name.as_bytes());
        if let Ok(meta) = std::fs::metadata(&path) {
            fp = fnv1a_mix(fp, &meta.len().to_le_bytes());
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            fp = fnv1a_mix(fp, &mtime.to_le_bytes());
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(doc) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        if !doc.is_object() {
            continue;
        }
        if let Some(id) = doc
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            worker_files.insert(id.to_owned(), read_worker_files(&project_str, id, run_root));
            let home = project_root.join("vms").join(id).join("cli-home");
            if let Some(uuid) =
                vm2_oauth::credfile::read_worker_credential_file(&home).and_then(|c| {
                    c.get("account_uuid")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
            {
                slot_account_uuids.insert(id.to_owned(), uuid);
            }
            raw_by_id.insert(id.to_owned(), doc.clone());
        }
        raw_vms.push(doc);
    }

    let external_in_flight = read_handover_external_load(data_dir, now_ms);
    DiskTopologyScan {
        raw_vms,
        raw_by_id,
        records_fingerprint: fp,
        worker_files,
        slot_account_uuids,
        external_in_flight,
    }
}

fn read_handover_external_load(data_dir: &Path, now_ms: u64) -> Map<String, Value> {
    let file = data_dir.join("run").join("handover-load.json");
    let Ok(bytes) = std::fs::read(&file) else {
        return Map::new();
    };
    let Ok(doc) = serde_json::from_slice::<Value>(&bytes) else {
        return Map::new();
    };
    let at = doc.get("at").and_then(Value::as_u64).unwrap_or(0);
    if at == 0 || now_ms.saturating_sub(at) > HANDOVER_LOAD_MAX_AGE_MS {
        return Map::new();
    }
    doc.pointer("/load/vms")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn resolve_day_key_in_tz(now_ms: u64, reset_tz: &str) -> String {
    let tz_name = if reset_tz.trim().is_empty() {
        "UTC"
    } else {
        reset_tz.trim()
    };
    let z = vm2_sched_helpers::panel::tz::zone(tz_name);
    let (year, month, day, _, _, _) = vm2_sched_helpers::panel::tz::zoned_parts(&z, now_ms as i64);
    format!("{year:04}-{month:02}-{day:02}")
}

fn build_proxy_latency_ms_by_vm(raw_vms: &[Value], proxies: &[Value]) -> HashMap<String, u32> {
    let parse_latency = |v: Option<&Value>| -> Option<u32> {
        let raw = v?.as_u64().or_else(|| {
            v?.as_f64()
                .filter(|f| f.is_finite() && *f > 0.0)
                .map(|f| f.round() as u64)
        })?;
        (1..=60_000).contains(&raw).then_some(raw as u32)
    };
    const PROXY_FAILED_SENTINEL_LATENCY_MS: u32 = 60_000;
    const PROXY_UNKNOWN_DEFAULT_LATENCY_MS: u32 = 350;
    let mut by_proxy_id: HashMap<String, u32> = HashMap::new();
    let mut by_vm_bound: HashMap<String, u32> = HashMap::new();
    for row in proxies {
        let disabled = row.get("enabled") == Some(&Value::Bool(false))
            || row.get("enabled").and_then(Value::as_i64) == Some(0);
        let failed = matches!(
            row.get("status").and_then(Value::as_str),
            Some("dead" | "fail" | "failed" | "error")
        );
        let lat = if disabled || failed {
            PROXY_FAILED_SENTINEL_LATENCY_MS
        } else {
            parse_latency(row.get("latency_ms")).unwrap_or(PROXY_UNKNOWN_DEFAULT_LATENCY_MS)
        };
        if let Some(pid) = row
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            by_proxy_id.insert(pid.to_owned(), lat);
        }
        if let Some(vid) = row
            .get("bound_vm_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            by_vm_bound.insert(vid.to_owned(), lat);
        }
        if let Some(arr) = row.get("bound_vm_ids").and_then(Value::as_array) {
            for item in arr {
                if let Some(vid) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    by_vm_bound.insert(vid.to_owned(), lat);
                }
            }
        }
    }
    let mut out: HashMap<String, u32> = HashMap::new();
    for vm in raw_vms {
        let Some(vm_id) = vm
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let pid = vm
            .pointer("/proxy/id")
            .and_then(Value::as_str)
            .or_else(|| vm.get("proxy_id").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let lat = pid
            .and_then(|id| by_proxy_id.get(id).copied())
            .or_else(|| by_vm_bound.get(vm_id).copied())
            .or_else(|| parse_latency(vm.pointer("/proxy/latency_ms")));
        if let Some(ms) = lat {
            out.insert(vm_id.to_owned(), ms);
        }
    }
    out
}

fn json_proxy_rows_to_js_objects(rows: &[Value]) -> Vec<JsObject> {
    rows.iter()
        .filter_map(
            |v| match vm2_sched_helpers::slot::json_bridge::from_serde(v) {
                JsValue::Object(o) => Some(o),
                _ => None,
            },
        )
        .collect()
}

fn is_proxy_usable_for_gemini(proxy_id: &str, proxy_rows: &[JsObject], ipv6_enabled: bool) -> bool {
    let Some(row) = proxy_rows
        .iter()
        .find(|r| r.get("id").map(JsValue::to_js_string).as_deref() == Some(proxy_id))
    else {
        return false;
    };
    let row_v = JsValue::Object(row.clone());
    if vm2_sched_helpers::slot::socks::proxy_blocked_reason(Some(&row_v), ipv6_enabled).is_some() {
        return false;
    }
    let enabled = row.get("enabled") != Some(&JsValue::Bool(false));
    if vm2_sched_helpers::slot::naming::is_local_egress_proxy(Some(&row_v)) {
        return enabled;
    }
    enabled && row.get("status").and_then(JsValue::as_str) != Some("dead")
}

fn parse_gemini_host_list_timeout_ms(raw: Option<&str>) -> Duration {
    let ms = raw
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|v| {
            v.clamp(
                MIN_GEMINI_HOST_LIST_TIMEOUT_MS,
                MAX_GEMINI_HOST_LIST_TIMEOUT_MS,
            )
        })
        .unwrap_or(DEFAULT_GEMINI_HOST_LIST_TIMEOUT_MS);
    Duration::from_millis(ms)
}

fn resolve_gemini_host_list_timeout() -> Duration {
    let raw = std::env::var("KIN_GEMINI_HOST_LIST_TIMEOUT_MS").ok();
    parse_gemini_host_list_timeout_ms(raw.as_deref())
}

#[cfg(unix)]
struct AbortOnDrop(tokio::task::JoinHandle<()>);

#[cfg(unix)]
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(unix)]
fn resolve_gemini_host_socket_path() -> PathBuf {
    let raw = std::env::var("KIN_GEMINI_HOST_SOCKET")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_GEMINI_HOST_SOCKET.to_owned());
    PathBuf::from(raw)
}

#[cfg(all(unix, test))]
async fn fetch_gemini_host_list_from(socket_path: &Path, timeout: Duration) -> GeminiHostListFetch {
    fetch_gemini_host_list_into(socket_path, timeout, &mut Vec::new()).await
}

#[cfg(unix)]
async fn fetch_gemini_host_list_into(
    socket_path: &Path,
    timeout: Duration,
    body_bytes: &mut Vec<u8>,
) -> GeminiHostListFetch {
    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper_util::rt::TokioIo;

    let fut = async {
        let stream = match tokio::net::UnixStream::connect(socket_path).await {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return GeminiHostListFetch::SocketAbsent;
            }
            Err(_) => return GeminiHostListFetch::TransientError("connect"),
        };
        let (mut sender, conn) =
            match hyper::client::conn::http1::handshake(TokioIo::new(stream)).await {
                Ok(pair) => pair,
                Err(_) => return GeminiHostListFetch::TransientError("handshake"),
            };
        let _conn_guard = AbortOnDrop(tokio::spawn(async move {
            let _ = conn.await;
        }));

        let req = match http::Request::builder()
            .method("POST")
            .uri("/list")
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header("content-length", "2")
            .header("connection", "close")
            .body(Full::new(Bytes::from_static(b"{}")))
        {
            Ok(r) => r,
            Err(_) => return GeminiHostListFetch::TransientError("request_build"),
        };
        let resp = match sender.send_request(req).await {
            Ok(r) => r,
            Err(_) => return GeminiHostListFetch::TransientError("send_request"),
        };
        if resp.status() != http::StatusCode::OK {
            return GeminiHostListFetch::TransientError("http_status");
        }

        let mut body = resp.into_body();
        while let Some(frame_res) = body.frame().await {
            let frame = match frame_res {
                Ok(f) => f,
                Err(_) => return GeminiHostListFetch::TransientError("body_read"),
            };
            if let Some(chunk) = frame.data_ref() {
                if body_bytes.len().saturating_add(chunk.len()) > GEMINI_HOST_LIST_MAX_BYTES {
                    return GeminiHostListFetch::TransientError("body_too_large");
                }
                body_bytes.extend_from_slice(chunk);
            }
        }
        drop(_conn_guard);

        match parse_gemini_host_list(body_bytes) {
            Ok(view) => GeminiHostListFetch::Loaded(view),
            Err(stage) => GeminiHostListFetch::TransientError(stage),
        }
    };

    match tokio::time::timeout(timeout, fut).await {
        Ok(res) => res,
        Err(_) => GeminiHostListFetch::TransientError("timeout"),
    }
}

fn project_gemini_envs_from_host(
    host: Option<&GeminiHostListView>,
    routing: &Value,
    gemini_owners: Option<&[(String, String)]>,
    gemini_prefs: &Map<String, Value>,
    proxy_rows: &[JsObject],
    ipv6_enabled: bool,
) -> Vec<Value> {
    let Some(host) = host else {
        return Vec::new();
    };
    let gemini_routing =
        vm2_core::routing::normalize::normalize_gemini_routing(routing.get("gemini"));
    let empty_pool = Value::Object(Map::new());
    let pool_policy = gemini_routing.get("pool").unwrap_or(&empty_pool);
    let owner_slice = gemini_owners.unwrap_or(&[]);
    let owner_of = |id: &str| -> Option<String> {
        owner_slice
            .iter()
            .rev()
            .find(|(env_id, _)| env_id == id)
            .map(|(_, o)| o.clone())
    };
    let prefs_fn = |id: &str| {
        gemini_prefs
            .get(id)
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or(Value::Null)
    };
    let proxy_check = |pid: &str, _owner: Option<&str>| -> bool {
        is_proxy_usable_for_gemini(pid, proxy_rows, ipv6_enabled)
    };
    let pctx = vm2_schedcfg::gemini_envs::ProjectCtx {
        prefs: Some(&prefs_fn),
        owner_of: &owner_of,
        proxy_ok: Some(&proxy_check),
        payload_mode_subscription: host.payload_mode_subscription,
        oauth_runtime_issue: host.oauth_runtime_issue,
        pool_policy,
        crag_admission: None,
    };
    vm2_schedcfg::gemini_envs::list_environments(&host.environments, &pctx)
}

/// Intersect rule tokens, not the models that happen to match a prefix today. In
/// particular a shorter prefix accepted by an old rule may itself admit siblings.
/// An empty intersection of two finite lists cannot be encoded as `[]` (allow all).
fn restrict_gemini_pool(pool: &mut PoolConfig, old: &PoolConfig) -> bool {
    if !old.enabled
        || !pool.enabled
        || old.provider_scope != pool.provider_scope
        || old.pool_role != pool.pool_role
        || old.plan_tags != pool.plan_tags
        || old.exclusive_members != pool.exclusive_members
    {
        return false;
    }
    let unrestricted =
        |rules: &[CompactString]| rules.is_empty() || rules.iter().any(|rule| rule == "*");
    if !unrestricted(&old.allowed_models) {
        if unrestricted(&pool.allowed_models) {
            pool.allowed_models.clone_from(&old.allowed_models);
        } else {
            let mut common = pool.allowed_models.clone();
            common.retain(|rule| {
                old.allowed_models
                    .iter()
                    .any(|prev| prev.eq_ignore_ascii_case(rule))
            });
            if common.is_empty() {
                return false;
            }
            pool.allowed_models = common;
        }
    }
    pool.image_model_rules_invalid |= old.image_model_rules_invalid;
    pool.allow_cross_prompt_fallback &= old.allow_cross_prompt_fallback;
    for cap in &old.required_runtime_capabilities {
        if !pool.required_runtime_capabilities.contains(cap) {
            pool.required_runtime_capabilities.push(cap.clone());
        }
    }
    true
}

/// Compare against what admission could actually see, not the raw PG build used
/// for drift detection. Each failed refresh starts from the last restricted graph.
fn restrict_stale_gemini(snap: &mut ConfigSnapshot, previous: &IndexedSnapshot) {
    let mut retained = HashSet::new();
    for node in &mut snap.nodes {
        if node.node_type != NodeType::GeminiEnv {
            continue;
        }
        let Some(old) = previous.get_node(&node.node_key) else {
            node.enabled = false;
            continue;
        };
        // Removing a peer changes the model union and can turn a finite list into
        // a wildcard. A successful telemetry-only tick may supersede the config.
        node.model_allowlist = previous
            .get_node_rt(&node.node_key)
            .and_then(|rt| {
                let state = rt.inner.lock();
                state
                    .model_allowlist_live_authoritative
                    .then(|| state.model_allowlist_live.clone())
            })
            .unwrap_or_else(|| old.model_allowlist.clone());
        node.supported_models.clone_from(&old.supported_models);
        node.plan_tier.clone_from(&old.plan_tier);
        node.enabled &= old.enabled && node.owner_id == old.owner_id;
        let capacity = &mut node.capacity;
        capacity.max_concurrency = capacity.max_concurrency.min(old.capacity.max_concurrency);
        capacity.max_sessions = capacity.max_sessions.min(old.capacity.max_sessions);
        capacity.sticky_overflow = capacity.sticky_overflow.min(old.capacity.sticky_overflow);
        let min_limit = |a: Option<u32>, b: Option<u32>| a.into_iter().chain(b).min();
        capacity.max_primary_sessions = min_limit(
            capacity.max_primary_sessions,
            old.capacity.max_primary_sessions,
        );
        capacity.max_subagents_per_session = min_limit(
            capacity.max_subagents_per_session,
            old.capacity.max_subagents_per_session,
        );
        capacity.max_rpm = min_limit(capacity.max_rpm, old.capacity.max_rpm);
        if node.enabled {
            retained.insert(&node.node_key);
        }
    }
    for pool in &mut snap.pools {
        let old = previous.get_pool(&pool.id);
        let has_gemini = pool
            .members
            .iter()
            .any(|m| m.node_type == NodeType::GeminiEnv);
        if !has_gemini {
            continue;
        }
        let newly_trusted = snap.trusted_downgrade_pool_ids.contains(&pool.id)
            && !previous.raw.trusted_downgrade_pool_ids.contains(&pool.id);
        let eligible = old.filter(|old| !newly_trusted && restrict_gemini_pool(pool, old));
        let old_members: HashMap<_, _> = eligible
            .into_iter()
            .flat_map(|p| &p.members)
            .filter(|m| m.enabled && m.node_type == NodeType::GeminiEnv)
            .map(|m| (&m.node_key, m.member_role))
            .collect();
        pool.members.retain(|member| {
            member.node_type != NodeType::GeminiEnv
                || (member.enabled
                    && retained.contains(&member.node_key)
                    && old_members.get(&member.node_key) == Some(&member.member_role))
        });
        if let Some(target) = pool.fallback_pool_id.as_deref()
            && !old.is_some_and(|old| {
                old.fallback_pool_id.as_deref() == Some(target)
                    && previous
                        .get_pool(target)
                        .is_some_and(|to| previous.fallback_prompt_allowed(old, to))
            })
        {
            pool.fallback_pool_id = None;
        }
    }
}

/// Authoritative Rust scheduler topology & telemetry controller (`KIN_SCHEDULER_TOPOLOGY_OWNER=rust`).
///
/// Builds `ConfigSnapshot` via `vm2_schedcfg::build_config_snapshot` (all 4 node types + 5 virtual
/// pools + PG 031/032 + `credential_health` + `gemini_turn_bindings`), pushes monotonically
/// versioned snapshots to `SchedulerEngine::sync_config`, preserves `GoogleAiPlanStore` overlays,
/// and runs the 2s 238-node-gate diff telemetry + 45s heartbeat + `drift::detect` loop.
#[derive(Clone)]
struct RustTopologyController {
    inner: Arc<RustTopologyInner>,
}

struct RustTopologyInner {
    project_root: PathBuf,
    data_dir: PathBuf,
    run_root: String,
    slot_env: SlotEnv,
    manifest_fs: ManifestFsHandle,
    engine: Arc<SchedulerEngine>,
    data_port: Arc<dyn TopologyDataPort>,
    fallback_dialer: Option<Arc<ClusterDirectDialer>>,
    google_ai_plan_store: Option<Arc<GoogleAiPlanStore>>,
    live_sources: OnceLock<Arc<LiveSources>>,
    version: AtomicU64,
    last: Mutex<Option<LastTopologyBuild>>,
    gemini_host: Mutex<GeminiHostCache>,
    gemini_panel: OnceLock<std::sync::Weak<vm2_gemini_admin::GeminiPanel>>,
    auto_tier_checked_at: AtomicU64,
    config_retry: Mutex<ConfigRetryState>,
    config_retry_min_ms: u64,
    pushed: Mutex<PushedTelemetryState>,
    sync_lock: tokio::sync::Mutex<()>,
}

impl RustTopologyController {
    #[allow(clippy::too_many_arguments)]
    fn new(
        project_root: PathBuf,
        data_dir: PathBuf,
        engine: Arc<SchedulerEngine>,
        store: Arc<GatewayStore>,
        google_ai_plan_store: Option<Arc<GoogleAiPlanStore>>,
    ) -> Self {
        Self::with_data_port(
            project_root,
            data_dir,
            engine,
            Arc::new(StoreTopologyDataPort { store }),
            None,
            google_ai_plan_store,
            CONFIG_SYNC_RETRY_MIN_MS,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn with_data_port(
        project_root: PathBuf,
        data_dir: PathBuf,
        engine: Arc<SchedulerEngine>,
        data_port: Arc<dyn TopologyDataPort>,
        fallback_dialer: Option<Arc<ClusterDirectDialer>>,
        google_ai_plan_store: Option<Arc<GoogleAiPlanStore>>,
        config_retry_min_ms: u64,
    ) -> Self {
        let slot_env = SlotEnv::from_process();
        let run_root = slot_env.trimmed("KIN_SLOT_RUN_ROOT");
        let initial_ver = engine.config_snapshot().config_version();
        // Embedded callers may have already supplied a complete bootstrap. A failed
        // gather installs nothing, so that graph can continue serving until replacement.
        if !engine.is_control_plane_bootstrapped() || !engine.health().bootstrapped {
            engine.begin_startup_hydration();
        }
        Self {
            inner: Arc::new(RustTopologyInner {
                project_root,
                data_dir,
                run_root,
                slot_env,
                manifest_fs: ManifestFsHandle(Arc::new(StdManifestFs)),
                engine,
                data_port,
                fallback_dialer,
                google_ai_plan_store,
                live_sources: OnceLock::new(),
                version: AtomicU64::new(initial_ver),
                last: Mutex::new(None),
                gemini_host: Mutex::new(GeminiHostCache::default()),
                gemini_panel: OnceLock::new(),
                auto_tier_checked_at: AtomicU64::new(0),
                config_retry: Mutex::new(ConfigRetryState::default()),
                config_retry_min_ms,
                pushed: Mutex::new(PushedTelemetryState::default()),
                sync_lock: tokio::sync::Mutex::new(()),
            }),
        }
    }

    fn attach_live_sources(&self, live: Arc<LiveSources>) {
        let _ = self.inner.live_sources.set(live);
        self.inner.pushed.lock().reset();
    }

    async fn gather(
        &self,
        config_version: u64,
        gemini_policy: GeminiFetchPolicy,
    ) -> Result<GatheredTopology, PgGatherError> {
        let now_u64 = current_epoch_ms();
        let now_instant = tokio::time::Instant::now();
        let now_f64 = now_u64 as f64;
        let routing_snap = self.inner.data_port.routing_snapshot();
        let routing_version = routing_snap.version;
        let mut routing = routing_snap.raw.clone();

        let project_root = self.inner.project_root.clone();
        let data_dir = self.inner.data_dir.clone();
        let run_root = self.inner.run_root.clone();
        let disk_fut = tokio::task::spawn_blocking(move || {
            scan_disk_topology(&project_root, &data_dir, &run_root, now_u64)
        });

        let gate_cfg = vm2_core::routing::normalize::normalize_daily_session_gate(
            routing.pointer("/quota/daily_session_gate"),
        );
        let daily_gate_enabled = gate_cfg.get("enabled") == Some(&Value::Bool(true));
        let codex_daily_gate_enabled = vm2_schedcfg::pools::codex_quota(&routing)
            .get("daily_session_limit")
            .and_then(Value::as_u64)
            .is_some_and(|v| v > 0);
        let reset_tz = gate_cfg
            .get("reset_timezone")
            .and_then(Value::as_str)
            .unwrap_or("UTC")
            .to_owned();
        let day_key = resolve_day_key_in_tz(now_u64, &reset_tz);

        let should_fetch_gemini = {
            let mut cache = self.inner.gemini_host.lock();
            if cache.refresh == GeminiRefresh::Requested {
                // Consume the one-shot bypass before awaiting I/O. A second mutation
                // during the fetch must invalidate even a successful older response.
                cache.refresh = GeminiRefresh::AwaitingInventory;
                cache.last_loaded_at = None;
                true
            } else {
                cache.should_fetch(now_u64, now_instant, gemini_policy)
            }
        };
        let gemini_timeout = {
            let base = resolve_gemini_host_list_timeout();
            if gemini_policy == GeminiFetchPolicy::Promotion {
                base.min(PROMOTION_GEMINI_HOST_LIST_TIMEOUT)
            } else {
                base
            }
        };
        let gemini_fetch_fut = async {
            if should_fetch_gemini {
                let started = std::time::Instant::now();
                let mut body = Vec::new();
                let result = self
                    .inner
                    .data_port
                    .fetch_gemini(gemini_timeout, &mut body)
                    .await;
                if matches!(result, GeminiHostListFetch::Loaded(_))
                    && let Some(panel) = self
                        .inner
                        .gemini_panel
                        .get()
                        .and_then(std::sync::Weak::upgrade)
                {
                    panel.observe_host_list(started, body);
                }
                Some(result)
            } else {
                None
            }
        };

        self.inner.pushed.lock().degraded_changes.clear();
        let (disk_res, pg_reads, gemini_fetch_opt) = tokio::join!(
            disk_fut,
            self.inner.data_port.load_pg(&day_key),
            gemini_fetch_fut,
        );

        let disk = disk_res.unwrap_or(DiskTopologyScan {
            raw_vms: Vec::new(),
            raw_by_id: HashMap::new(),
            records_fingerprint: 0,
            worker_files: HashMap::new(),
            slot_account_uuids: HashMap::new(),
            external_in_flight: Map::new(),
        });

        // Resolve Gemini host snapshot FIRST so any `/list` probe result (success or transient
        // error) updates cache freshness and backoff even when PG metadata fails in the same cycle.
        let (
            gemini_host_opt,
            gemini_inventory_stale,
            awaiting_inventory,
            gemini_inventory_unavailable,
        ) = {
            let mut cache = self.inner.gemini_host.lock();
            let resolved = match gemini_fetch_opt {
                Some(fetch) => {
                    let (view, transient_stage, retry_sched) =
                        cache.apply_fetch(fetch, current_epoch_ms(), tokio::time::Instant::now());
                    if transient_stage.is_none()
                        && cache.refresh == GeminiRefresh::AwaitingInventory
                    {
                        cache.refresh = GeminiRefresh::Current;
                    }
                    if let Some(stage) = transient_stage {
                        let retained_envs = view.as_ref().map_or(0, |v| v.environments.len());
                        warn!(
                            stage,
                            has_cached = view.is_some(),
                            retained_envs,
                            consecutive_errors = cache.consecutive_errors,
                            retry_in_ms = retry_sched.map_or(0, |(_, d)| d),
                            "rust topology: gemini control.sock /list transient error"
                        );
                    }
                    (view, retry_sched)
                }
                None => (cache.cached_view(), cache.pending_retry()),
            };
            // Defer once per publication. Without a view we still need to revoke
            // expired grants, even if another mutation races every /list.
            let raced = cache.refresh == GeminiRefresh::Requested;
            if raced && !cache.deferred_post_mutation {
                cache.deferred_post_mutation = true;
                return Err(PgGatherError {
                    failed_query: "gemini_host_list",
                    error: "waiting for post-mutation inventory".into(),
                    now_u64,
                });
            }
            // Even a successful /list can include a new environment before its
            // owner is visible to the parallel PG read. Never expand grants on that pair.
            let stale = resolved.1.is_some() || (raced && resolved.0.is_some());
            let unavailable =
                resolved.0.is_none() && (resolved.1.is_some() || cache.had_environments);
            (
                resolved.0,
                stale,
                cache.refresh != GeminiRefresh::Current,
                unavailable,
            )
        };

        // Fail closed on ANY PG topology query error (including `daily_sessions_used` and
        // `cluster_node_ids`) so we never synthesize `daily_sessions_used = Some(0)` over an
        // existing baseline, clear offline cluster node status, re-own Gemini envs to
        // `__platform__`, or re-enable `schedulable:false` envs.
        let pg = match pg_reads.try_into_validated() {
            Ok(pg) => pg,
            Err((failed_query, error)) => {
                return Err(PgGatherError {
                    failed_query,
                    error,
                    now_u64,
                });
            }
        };

        let db_pools = pg.db_pools;
        let mut accounts = Vec::with_capacity(pg.account_snaps.len());
        let mut by_account = Vec::with_capacity(pg.account_snaps.len());
        for (key, acc, state) in pg.account_snaps {
            if let Some(a) = &acc {
                accounts.push(a.clone());
            }
            by_account.push((
                key,
                SnapEntry {
                    account: acc,
                    state,
                },
            ));
        }
        let api_endpoints = pg.api_endpoints;
        let codex_runtime = pg.codex_runtime;
        let gemini_owners = Some(pg.gemini_owners);
        let proxy_rows = json_proxy_rows_to_js_objects(&pg.proxies);
        let proxy_latency_ms_by_vm = build_proxy_latency_ms_by_vm(&disk.raw_vms, &pg.proxies);
        let risk_audit_policy = pg.risk_audit_policy;
        let ipv6_enabled = pg
            .proxy_cfg
            .as_ref()
            .and_then(|v| v.get("ipv6_enabled").and_then(Value::as_bool))
            .unwrap_or(false);
        let gemini_prefs: Map<String, Value> = pg
            .gemini_prefs
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        if !routing
            .get("credential_health")
            .is_some_and(Value::is_object)
        {
            if let Some(setting @ Value::Object(_)) = pg.cred_health_setting {
                if let Value::Object(ref mut m) = routing {
                    m.insert("credential_health".into(), setting);
                }
            }
        }
        let daily_sessions_used = pg.daily_sessions_used;
        let cluster_node_ids = pg.cluster_node_ids;

        // Collect engine live 7d resets for auto-tier fallback (in-process, zero IPC).
        let live_snap = self.inner.engine.live_snapshot();
        let mut live_reset_7d_ms = HashMap::new();
        for node in &live_snap.nodes {
            if let Some(ms) = node.quota_reset_7d_at_ms.filter(|&ms| ms > 0) {
                live_reset_7d_ms.insert(node.node_key.to_string(), ms as f64);
            }
        }

        // Project Gemini host environments through `vm2_schedcfg::gemini_envs::list_environments`
        // against the validated PG metadata.
        let gemini_host_profiles: HashMap<String, Arc<gateway_store::GeminiEnvHostProfile>> =
            gemini_host_opt
                .as_deref()
                .map(|host| {
                    host.environments
                        .iter()
                        .filter_map(|raw_env| {
                            let id = raw_env.get("id")?.as_str()?;
                            let profile = gateway_store::parse_gemini_env_host_profile(raw_env);
                            Some((format!("gemini_env:{id}"), Arc::new(profile)))
                        })
                        .collect()
                })
                .unwrap_or_default();
        let mut gemini_envs = project_gemini_envs_from_host(
            gemini_host_opt.as_deref(),
            &routing,
            gemini_owners.as_deref(),
            &gemini_prefs,
            &proxy_rows,
            ipv6_enabled,
        );
        if gemini_inventory_stale {
            // The host cache proves neither current membership nor permission to reopen.
            // Delete removes the owner, preferences and PG pool memberships. Never infer
            // a platform grant from a missing tenant row while the host is unavailable.
            let members: HashSet<_> = db_pools
                .iter()
                .filter_map(|pool| pool["members"].as_array())
                .flatten()
                .filter(|m| m["node_type"] == "gemini_env")
                .filter_map(|m| m["node_id"].as_str())
                .collect();
            let previous = self.inner.engine.config_snapshot();
            let live: HashMap<_, _> = live_snap
                .nodes
                .iter()
                .map(|n| (n.node_key.as_str(), n.enabled && n.schedulable))
                .collect();
            gemini_envs.retain_mut(|env| {
                let Some(id) = env["id"].as_str() else {
                    return false;
                };
                let key = format!("gemini_env:{id}");
                let Some(old) = previous.get_node(&key) else {
                    return false;
                };
                let owner = env["owner_user_id"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty());
                if old.owner_id.as_deref()
                    != Some(owner.unwrap_or(vm2_schedcfg::PLATFORM_OWNER_SENTINEL))
                    || (awaiting_inventory
                        && owner.is_none()
                        && !gemini_prefs.contains_key(id)
                        && !members.contains(id))
                {
                    return false;
                }
                if live.get(key.as_str()) != Some(&true) && env["schedulable"] == true {
                    env["schedulable"] = Value::Bool(false);
                    env["unschedulable_reason"] = Value::from("awaiting_inventory");
                }
                true
            });
        }

        let vms = vm2_schedcfg::list_vms(&disk.raw_vms, &routing, now_f64);
        let codex_daily_image_gate_enabled = vm2_schedcfg::pools::codex_quota(&routing)
            .get("daily_image_limit")
            .and_then(Value::as_u64)
            .is_some_and(|v| v > 0)
            || vms.iter().any(|vm| {
                vm2_schedcfg::codex::is_codex_vm(vm)
                    && vm2_sched_helpers::panel::slots::summary::codex_window_override(vm)
                        .and_then(|ov| ov.get("daily_image_limit").and_then(Value::as_u64))
                        .is_some_and(|v| v > 0)
            });
        let codex_daily_images_used = if codex_daily_image_gate_enabled {
            let day_start_ms = scheduler_core::daily_gate::next_day_reset_ms(now_u64, &reset_tz)
                .saturating_sub(86_400_000);
            let day_start_iso = gateway_upstream::format_utc_rfc3339_ms(day_start_ms);
            match self
                .inner
                .data_port
                .load_codex_daily_images_used(&day_start_iso)
                .await
            {
                // The ledger names an account by the hash of its id.
                Ok(used) => Some(
                    used.into_iter()
                        .filter_map(|(account, n)| {
                            let key = match account.strip_prefix("openai:") {
                                Some(id) => vm2_schedcfg::codex::chatgpt_id_key(Some(id))?,
                                None => account,
                            };
                            Some((key, n))
                        })
                        .collect(),
                ),
                Err(e) => {
                    warn!(
                        error = %e,
                        "rust topology: load_codex_daily_images_used failed; preserving live baseline"
                    );
                    None
                }
            }
        } else {
            None
        };
        let daily_gate = Some(gate_cfg);

        let input = TopologyInput {
            vms,
            codex_runtime,
            proxy_latency_ms_by_vm,
            live_reset_7d_ms,
            api_endpoints,
            accounts,
            gemini_envs,
            gemini_owners,
            gemini_prefs,
            db_pools,
            routing,
            risk_audit_policy,
            daily_gate,
            project_root: self.inner.project_root.to_string_lossy().into_owned(),
            slot_env: self.inner.slot_env.clone(),
            manifest_fs: self.inner.manifest_fs.clone(),
            kernel_health: self
                .inner
                .live_sources
                .get()
                .and_then(|ls| ls.health.snapshot_map_nonempty()),
            openai_degraded: pg.openai_degraded,
            config_version,
            now_ms: now_f64,
        };

        Ok(GatheredTopology {
            routing_snapshot: routing_snap,
            input,
            records_fingerprint: disk.records_fingerprint,
            routing_version,
            raw_by_id: disk.raw_by_id,
            by_account,
            worker_files: disk.worker_files,
            slot_account_uuids: disk.slot_account_uuids,
            external_in_flight: disk.external_in_flight,
            proxy_rows,
            ipv6_enabled,
            daily_sessions_used,
            codex_daily_images_used,
            daily_gate_enabled,
            codex_daily_gate_enabled,
            cluster_node_ids,
            gemini_inventory_stale,
            gemini_inventory_unavailable,
            gemini_host_profiles,
            codex_runtime_read: crate::codex_cooldown_revalidation::RuntimeRows::Loaded,
        })
    }

    fn mark_config_dirty(&self, now_ms: u64) {
        self.inner
            .config_retry
            .lock()
            .mark_dirty(now_ms, self.inner.config_retry_min_ms);
    }

    fn data_path_for(
        vm: &Value,
        cluster: Option<&vm2_cluster::manager::ClusterManager>,
        fallback_dialer: Option<&ClusterDirectDialer>,
        registered_nodes: &HashSet<String>,
    ) -> DataPath {
        // Reachability is per slot. A stored direct-link target cannot override a failed
        // SSH link, dead relay or unhealthy gate reported by the cluster manager.
        if let Some(cluster) = cluster {
            return data_path_of(cluster, vm);
        }
        let Some(node_id) = vm
            .get("node_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return DataPath::Local;
        };
        // The gateway has no dialer here: at startup remote slots wait for attach_live_sources.
        // Only a caller of `with_data_port` can supply one.
        let Some(dialer) = fallback_dialer else {
            return DataPath::Offline;
        };
        if !registered_nodes.contains(node_id) {
            return DataPath::Offline;
        }
        if dialer.get_link(node_id).is_some() {
            DataPath::Direct
        } else {
            DataPath::Ssh
        }
    }

    /// Hand every slot account to the data plane as the risk scope sees it. Runs on each tick,
    /// because a plan can change without a config sync.
    fn publish_scope_accounts(&self, gathered: &GatheredTopology) {
        use vm2_panel::p5::{from_js, to_js};
        use vm2_review::jev::scope::{scope_account_from_gemini_env, scope_account_from_vm};
        // A failed PG read stops the gather before it can replace the previous account view.
        let now = gathered.input.now_ms;
        let slots = gathered.raw_by_id.iter().filter_map(|(id, raw)| {
            let uuid = gathered.slot_account_uuids.get(id).map(String::as_str);
            let (account, _) = resolve_gate_entry(id, raw, uuid, &gathered.by_account);
            let unified = account.and_then(Value::as_object).map(|a| {
                crate::cp_wire::p10live::format_account(a, None, 0.0, now)["unified"].clone()
            });
            let slot = crate::cp_wire::panelwb::scope_slot(raw, unified.as_ref(), now);
            let kind = match slot["platform"].as_str() {
                Some("openai") => "codex_vm",
                Some("google") => "gemini_env",
                _ => "claude_vm",
            };
            let view = scope_account_from_vm(Some(&to_js(&slot)), None)?;
            Some((format!("{kind}:{id}"), Arc::new(from_js(&view))))
        });
        let envs = gathered.input.gemini_envs.iter().filter_map(|env| {
            let id = env.get("id")?.as_str()?;
            let view = scope_account_from_gemini_env(&to_js(env))?;
            Some((format!("gemini_env:{id}"), Arc::new(from_js(&view))))
        });
        self.inner
            .data_port
            .set_scope_accounts(slots.chain(envs).collect());
    }

    /// Hand the probed models of every Google account to the model list. While the host cannot be
    /// read the last answer stays, so the list does not shrink with it.
    fn publish_gemini_models(&self, gathered: &GatheredTopology) {
        if gathered.gemini_inventory_stale {
            return;
        }
        let models = gathered.input.gemini_envs.iter().filter_map(|env| {
            let id = env.get("id")?.as_str()?;
            if gathered
                .input
                .gemini_prefs
                .get(id)
                .and_then(|p| p.get("schedulable"))
                == Some(&Value::Bool(false))
            {
                return None;
            }
            let models: Vec<String> = env
                .get("models")?
                .as_array()?
                .iter()
                .filter_map(|m| m.as_str().map(str::to_owned))
                .collect();
            (!models.is_empty()).then(|| (format!("gemini_env:{id}"), Arc::new(models)))
        });
        self.inner.data_port.set_gemini_models(models.collect());
    }

    /// Hand the runtime OS/home profile of every Gemini host environment (`POST /list`) to the
    /// data plane. While the host cannot be read the last answer stays.
    fn publish_gemini_host_profiles(&self, gathered: &GatheredTopology) {
        if gathered.gemini_inventory_stale {
            return;
        }
        self.inner
            .data_port
            .set_gemini_host_profiles(gathered.gemini_host_profiles.clone());
    }

    fn push_telemetry(&self, gathered: &GatheredTopology, diff: bool) -> Option<usize> {
        self.publish_scope_accounts(gathered);
        self.publish_gemini_models(gathered);
        self.publish_gemini_host_profiles(gathered);
        let now_u64 = gathered.input.now_ms as u64;
        if diff {
            let current = self.inner.engine.config_snapshot();
            seed_newly_configured_codex_slots(
                &self.inner.engine,
                &current,
                &current,
                &gathered.raw_by_id,
                &gathered.input.codex_runtime,
                gathered.codex_runtime_read,
                now_u64 as i64,
            );
        }
        let pool_cfg = PoolCfg::from_routing(&gathered.input.routing);
        let live_ctx = LiveCtx {
            omit_dynamic_quota: true,
            // Rust Gemini data plane does not yet natively poll/report CRAGGemini `/health`
            // `runtime_max_concurrency`, `kernel_busy`, and `model_group_quotas`.
            omit_gemini_dynamic: gathered.gemini_inventory_stale,
            pool: Some(pool_cfg),
        };
        // A successful empty PG read means the last exit was removed. Query errors abort gather.
        let proxy_view = ProxyView {
            rows: &gathered.proxy_rows,
            ipv6_enabled: gathered.ipv6_enabled,
        };
        let live_sources = self.inner.live_sources.get();
        let foreign_external = live_sources
            .and_then(|ls| (ls.foreign)())
            .and_then(|s| s.get("vms").and_then(Value::as_object).cloned());
        let slot_live = |vm: &Value| -> SlotLive {
            let id = vm.get("id").and_then(Value::as_str).unwrap_or_default();
            let codex = vm2_schedcfg::codex::is_codex_vm(vm);
            let node_key = vm2_schedcfg::claude::format_node_key(
                if codex { "codex_vm" } else { "claude_vm" },
                id,
            );
            let ext = foreign_external
                .as_ref()
                .and_then(|m| m.get(id).or_else(|| m.get(&node_key)))
                .filter(|v| !v.is_null())
                .and_then(Value::as_f64)
                .unwrap_or_else(|| {
                    gathered
                        .external_in_flight
                        .get(id)
                        .or_else(|| gathered.external_in_flight.get(&node_key))
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0)
                });
            let health = live_sources.and_then(|ls| ls.health.get(id));
            let unreachable_at_ms = live_sources.and_then(|ls| ls.health.unreachable_at(id));
            let kernel_faulted = live_sources.is_some_and(|ls| ls.faults.has(id));
            let host_memory_critical = live_sources.is_some_and(|ls| {
                let raw = gathered.raw_by_id.get(id).unwrap_or(vm);
                ls.host_memory_critical_for_value(raw)
            });
            let kernel_health = health.as_ref().map(|h| h.value.clone());
            let gate = if !codex {
                gathered.raw_by_id.get(id).map(|raw| {
                    let slot_account_uuid = gathered.slot_account_uuids.get(id).map(String::as_str);
                    let (account, state) =
                        resolve_gate_entry(id, raw, slot_account_uuid, &gathered.by_account);
                    let (worker_proxy, egress_mode) =
                        gathered.worker_files.get(id).cloned().unwrap_or_default();
                    SlotGate {
                        raw: raw.clone(),
                        account: account.cloned(),
                        state: state.cloned(),
                        live: GateLive {
                            health,
                            unreachable_at_ms,
                            kernel_faulted,
                            worker_proxy,
                            egress_mode,
                            data_path: Self::data_path_for(
                                raw,
                                live_sources.map(|ls| ls.cluster.as_ref()),
                                self.inner.fallback_dialer.as_deref(),
                                &gathered.cluster_node_ids,
                            ),
                        },
                    }
                })
            } else {
                None
            };
            let daily_sessions_used = {
                let acc_key = if codex {
                    vm2_schedcfg::codex::resolve_codex_account_session_key(vm)
                } else {
                    vm2_schedcfg::claude::resolve_account_session_key(vm)
                };
                let gate_enabled = if codex {
                    gathered.codex_daily_gate_enabled || gathered.daily_gate_enabled
                } else {
                    gathered.daily_gate_enabled
                };
                if let Some(&used) = gathered.daily_sessions_used.get(&acc_key) {
                    Some(used)
                } else if gate_enabled && !acc_key.is_empty() {
                    Some(0)
                } else {
                    None
                }
            };
            let daily_images_used = if codex {
                let acc_key = vm2_schedcfg::codex::resolve_codex_account_session_key(vm);
                gathered.codex_daily_images_used.as_ref().and_then(|map| {
                    (!acc_key.is_empty()).then(|| map.get(&acc_key).copied().unwrap_or(0))
                })
            } else {
                None
            };
            SlotLive {
                gate,
                host_memory_critical,
                crag_admitted: None,
                external_in_flight: ext,
                kernel_health,
                daily_sessions_used,
                daily_images_used,
            }
        };
        let gemini_external = |node_key: &str, node_id: &str| -> f64 {
            gathered
                .external_in_flight
                .get(node_key)
                .or_else(|| gathered.external_in_flight.get(node_id))
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
        };
        let batch_live = BatchLive {
            ipv6_enabled: gathered.ipv6_enabled,
            proxy_pool: Some(&proxy_view),
            ctx: &live_ctx,
            omit_codex_dynamic: true,
            slot_live: &slot_live,
            gemini_external: &gemini_external,
        };
        let batch = vm2_schedcfg::telemetry::build_telemetry_batch(&gathered.input, &batch_live);
        // Serialize through engine publication so a newer plugin push cannot be overwritten
        // between selecting this diff and applying it. No I/O under the lock.
        let mut pushed = self.inner.pushed.lock();
        let to_push = pushed.select(batch, now_u64, diff);
        let mut nodes = Vec::with_capacity(to_push.len());
        let mut complete = true;
        for row in to_push {
            match serde_json::from_value::<NodeTelemetryUpdate>(row) {
                // A stale heartbeat may revoke, but never clear a live gate, quota
                // or authoritative model table. Handover load is read separately.
                Ok(update)
                    if gathered.gemini_inventory_stale
                        && update.node_key.starts_with("gemini_env:") =>
                {
                    nodes.push(NodeTelemetryUpdate {
                        node_key: update.node_key,
                        schedulable: update.schedulable.filter(|ok| !ok),
                        unschedulable_reason: update.unschedulable_reason.filter(Option::is_some),
                        proxy_ready: update.proxy_ready.filter(|ok| !ok),
                        crag_license_ok: update.crag_license_ok.filter(|ok| !ok),
                        host_memory_pressure: update
                            .host_memory_pressure
                            .filter(|blocked| *blocked),
                        external_in_flight: update.external_in_flight,
                        ..Default::default()
                    });
                }
                Ok(update) => nodes.push(update),
                Err(error) => {
                    warn!(%error, "rust topology: failed to decode NodeTelemetryUpdate");
                    complete = false;
                }
            }
        }
        if !complete {
            // select() recorded the raw rows. A failed row must be retried even if unchanged.
            pushed.reset();
            self.mark_config_dirty(now_u64);
        }
        if nodes.is_empty() {
            return complete.then_some(0);
        }
        let updated = self
            .inner
            .engine
            .update_telemetry_from(
                TelemetrySource::ControlPlane,
                TelemetryBatchRequest {
                    source: TelemetrySource::ControlPlane,
                    nodes,
                },
            )
            .updated;
        complete.then_some(updated)
    }

    async fn sync_topology(&self, reason: &str) -> bool {
        if reason == "resync_wake" {
            self.inner.gemini_host.lock().refresh = GeminiRefresh::Requested;
        }
        self.sync_topology_with_policy(reason, GeminiFetchPolicy::Normal)
            .await
    }

    async fn sync_topology_with_policy(
        &self,
        reason: &str,
        gemini_policy: GeminiFetchPolicy,
    ) -> bool {
        let _guard = self.inner.sync_lock.lock().await;
        self.sync_topology_locked(reason, gemini_policy).await
    }

    async fn sync_topology_locked(&self, reason: &str, gemini_policy: GeminiFetchPolicy) -> bool {
        let previous = self.inner.engine.config_snapshot();
        let cur_engine_ver = previous.config_version();
        let next_ver = self
            .inner
            .version
            .load(Ordering::Acquire)
            .max(cur_engine_ver)
            .saturating_add(1);
        let gathered = match self.gather(next_ver, gemini_policy).await {
            Ok(g) => g,
            Err(err) => {
                warn!(
                    reason,
                    failed_query = err.failed_query,
                    error = %err.error,
                    "rust topology: input unavailable; preserving snapshot and scheduling config retry"
                );
                self.mark_config_dirty(err.now_u64);
                return false;
            }
        };
        let now_u64 = gathered.input.now_ms as u64;
        // P1-2: ONLY a pure Gemini host retry probe (when `!config_dirty`) may short-circuit
        // before `build_config_snapshot` when Gemini is still transiently failing and nothing
        // drifted. A pending `config_dirty` rebuild ALWAYS runs `build_config_snapshot`!
        let config_dirty = self.inner.config_retry.lock().dirty;
        if reason == "gemini_host_retry" && !config_dirty && gathered.gemini_inventory_stale {
            let prev = self.inner.last.lock().clone();
            if let Some(prev) = prev {
                let drifted = previous.raw.gemini_inventory_unavailable
                    != gathered.gemini_inventory_unavailable
                    || drift::detect(&prev.out, &gathered.input, false).is_some()
                    || gathered.records_fingerprint != prev.records_fingerprint
                    || gathered.routing_version != prev.routing_version;
                if !drifted {
                    let _ = self.push_telemetry(&gathered, true);
                    return false;
                }
            }
        }
        let out = vm2_schedcfg::build_config_snapshot(&gathered.input);
        let mut snap = match out.config_snapshot() {
            Ok(s) => s,
            Err(e) => {
                warn!(error = %e, reason, "rust topology: ConfigSnapshot decode failed");
                self.mark_config_dirty(now_u64);
                let _ = self.push_telemetry(&gathered, false);
                return false;
            }
        };
        snap.gemini_inventory_unavailable = gathered.gemini_inventory_unavailable;
        // Team members share chatgpt_account_id. As in batch import, conflicting
        // known emails rule out a reimport without changing the quota or billing key.
        for node in &snap.nodes {
            if node.node_type == NodeType::CodexVm
                && let Some(vm) = gathered.raw_by_id.get(node.node_id.as_str())
                && let Some(email) = vm
                    .pointer("/codex/email")
                    .or_else(|| vm.get("email"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            {
                use sha2::{Digest, Sha256};
                snap.codex_member_hashes.insert(
                    node.node_key.clone(),
                    Sha256::digest(email.to_ascii_lowercase()).into(),
                );
            }
        }
        if gathered.gemini_inventory_stale {
            restrict_stale_gemini(&mut snap, &previous);
        }
        let node_count = snap.nodes.len();
        let pool_count = snap.pools.len();
        let first = self.inner.last.lock().is_none();
        if first {
            self.inner.engine.begin_startup_hydration();
        }
        let res = self.inner.engine.sync_config(ConfigSyncRequest {
            config_version: next_ver,
            config_snapshot: snap,
        });
        if res.ok && res.applied {
            self.inner
                .data_port
                .routing_applied(gathered.routing_snapshot.clone());
            // Quota is omitted from regular telemetry. Seed only newly configured or
            // account-switched Codex slots so a failed initial sync, a later import,
            // or an account switch recovers persisted quota readings.
            {
                let current = self.inner.engine.config_snapshot();
                seed_newly_configured_codex_slots(
                    &self.inner.engine,
                    &previous,
                    &current,
                    &gathered.raw_by_id,
                    &gathered.input.codex_runtime,
                    gathered.codex_runtime_read,
                    now_u64 as i64,
                );
            }
            self.inner
                .version
                .store(res.config_version, Ordering::Release);
            // The persisted penalties and credential locks need the installed Codex grants.
            // `last` is set only after hydration succeeds, including a late first config retry.
            if first
                && let Err(error) = self
                    .inner
                    .data_port
                    .hydrate_startup(&self.inner.engine)
                    .await
            {
                warn!(%error, "scheduler state hydration failed after initial topology sync");
                self.mark_config_dirty(now_u64);
                return false;
            }
            if let Some(ref gs) = self.inner.google_ai_plan_store {
                gs.sync_standalone_envs_to_scheduler(&self.inner.engine);
            }
            self.inner.pushed.lock().reset();
            let Some(updated) = self.push_telemetry(&gathered, false) else {
                return false;
            };
            // A tick can gather twice before it publishes. Keep any newer request pending.
            self.inner.gemini_host.lock().deferred_post_mutation = false;
            self.inner.config_retry.lock().clear();
            self.inner
                .auto_tier_checked_at
                .store(now_u64, Ordering::Release);
            *self.inner.last.lock() = Some(LastTopologyBuild {
                out,
                records_fingerprint: gathered.records_fingerprint,
                routing_version: gathered.routing_version,
            });
            if first {
                self.inner.engine.finish_startup_hydration();
            }
            info!(
                reason,
                config_version = res.config_version,
                pools = pool_count,
                nodes = node_count,
                telemetry_updated = updated,
                "rust topology owner synced authoritative ConfigSnapshot"
            );
            true
        } else {
            self.mark_config_dirty(now_u64);
            let _ = self.push_telemetry(&gathered, false);
            false
        }
    }

    async fn tick(&self) {
        let _guard = self.inner.sync_lock.lock().await;
        let now_u64 = current_epoch_ms();
        let config_due = self.inner.config_retry.lock().is_due(now_u64);
        if config_due {
            // P1-2: Normal config retry runs `build_config_snapshot` while respecting Gemini host
            // backoff (reusing cached Gemini view rather than forcing an early `/list` probe).
            let _ = self
                .sync_topology_locked("config_sync_retry", GeminiFetchPolicy::ReuseIfFresh)
                .await;
            return;
        }
        let gemini_retry_due = self.inner.gemini_host.lock().is_retry_due(now_u64);
        if gemini_retry_due {
            let _ = self
                .sync_topology_locked("gemini_host_retry", GeminiFetchPolicy::ForceRetryProbe)
                .await;
            return;
        }
        let last = self.inner.last.lock().clone();
        let Some(last) = last else {
            if self.inner.config_retry.lock().dirty {
                return;
            }
            let _ = self
                .sync_topology_locked("initial", GeminiFetchPolicy::Normal)
                .await;
            return;
        };
        let last_ver = last
            .out
            .snapshot
            .get("config_version")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let gathered = match self.gather(last_ver, GeminiFetchPolicy::Normal).await {
            Ok(g) => g,
            Err(err) => {
                warn!(
                    failed_query = err.failed_query,
                    error = %err.error,
                    "rust topology: input unavailable during tick; preserving snapshot and scheduling config retry"
                );
                self.mark_config_dirty(err.now_u64);
                return;
            }
        };
        let now_u64 = gathered.input.now_ms as u64;
        let prev_checked = self.inner.auto_tier_checked_at.load(Ordering::Acquire);
        let auto_tier_due = now_u64.saturating_sub(prev_checked) >= AUTO_TIER_CHECK_INTERVAL_MS;
        if auto_tier_due {
            self.inner
                .auto_tier_checked_at
                .store(now_u64, Ordering::Release);
        }
        let drift_reason = match drift::detect(&last.out, &gathered.input, auto_tier_due) {
            Some(r) => Some(r.as_str()),
            None if self
                .inner
                .engine
                .config_snapshot()
                .raw
                .gemini_inventory_unavailable
                != gathered.gemini_inventory_unavailable =>
            {
                Some("gemini_inventory_availability")
            }
            None if gathered.records_fingerprint != last.records_fingerprint => {
                Some("vm_records_changed")
            }
            None if gathered.routing_version != last.routing_version => Some("routing_changed"),
            None => None,
        };
        if let Some(reason) = drift_reason {
            // P2-1: Drift rebuild reuses the fresh Gemini host view just fetched by `tick()`
            // instead of issuing a second back-to-back `/list` probe in the same tick.
            let _ = self
                .sync_topology_locked(reason, GeminiFetchPolicy::ReuseIfFresh)
                .await;
        } else {
            let _ = self.push_telemetry(&gathered, true);
        }
    }
}

// ---------------------------------------------------------------------------
// Codex Runtime PG Write-Behind (`P1-1`) & Per-Slot 401 OAuth Refresher (`P0-15`)
// ---------------------------------------------------------------------------

const CODEX_RUNTIME_QUEUE_CAPACITY: usize = 1024;
const CODEX_RUNTIME_FLUSH_INTERVAL: Duration = Duration::from_secs(1);
const CODEX_RUNTIME_TOPO_THROTTLE_NORMAL: Duration = Duration::from_secs(5);
const CODEX_RUNTIME_TOPO_THROTTLE_CRITICAL: Duration = Duration::from_secs(1);
const CODEX_PER_SLOT_REFRESH_TIMEOUT: Duration = Duration::from_secs(12);
const CODEX_PER_SLOT_ROTATION_COALESCE_MS: u64 = 15_000;

pub type CodexRuntimeTopologyTrigger = Arc<dyn Fn(&[&str]) + Send + Sync>;

/// Cheap in-process invalidator for `vm2-panel`'s `slots.list_cache` when Codex write-behind
/// persists updated quota/reset/cooldown state to `codex_slot_runtime`.
pub type CodexRuntimeListCacheInvalidator = Arc<dyn Fn() + Send + Sync>;

/// Control-plane consumer of passive Anthropic unified quota snapshots (#4016), attached once the
/// in-process Rust control plane exists. Without it the snapshots
/// only feed the scheduler engine, as before.
pub type AnthropicQuotaSink = Arc<dyn Fn(AnthropicQuotaPersistEvent) + Send + Sync>;

const ANTHROPIC_QUOTA_QUEUE_CAPACITY: usize = 4096;

/// The dataplane hook: never blocks the response path; a full queue drops the snapshot (the next
/// response of the slot carries a fresher one).
pub(crate) fn build_anthropic_quota_persist_hook(
    tx: tokio::sync::mpsc::Sender<AnthropicQuotaPersistEvent>,
) -> AnthropicQuotaPersistHook {
    Arc::new(move |ev: AnthropicQuotaPersistEvent| {
        if let Err(err) = tx.try_send(ev) {
            debug!(error = %err, "anthropic quota write-behind channel full or closed; dropping snapshot");
        }
    })
}

pub(crate) fn seed_newly_configured_codex_slots(
    engine: &SchedulerEngine,
    previous: &scheduler_core::snapshot::IndexedSnapshot,
    current: &scheduler_core::snapshot::IndexedSnapshot,
    raw_by_id: &HashMap<String, Value>,
    codex_runtime: &HashMap<String, Value>,
    rows: crate::codex_cooldown_revalidation::RuntimeRows,
    now_ms: i64,
) -> usize {
    let slots = raw_by_id.iter().filter_map(|(id, vm)| {
        let key = format!("codex_vm:{id}");
        let node = current.get_node(&key)?;
        let recovering = rows == crate::codex_cooldown_revalidation::RuntimeRows::Loaded
            && engine.set_codex_seed_pending(&key, false);
        if !recovering
            && previous
                .get_node(&key)
                .is_some_and(|old| old.account_session_key == node.account_session_key)
            && previous.raw.codex_grant_versions.get(key.as_str())
                == current.raw.codex_grant_versions.get(key.as_str())
        {
            return None;
        }
        Some((vm.clone(), codex_runtime.get(id).cloned()))
    });
    let seeded = crate::codex_cooldown_revalidation::seed_scheduler_from_codex_slots_read(
        engine, slots, now_ms, rows,
    );
    if seeded > 0 {
        info!(
            seeded,
            "[quota] persisted Codex readings seeded into the scheduler"
        );
    }
    seeded
}

/// The credits object a passive reading persists (`fetched_at` in epoch ms).
fn passive_credits_value(c: &gateway_upstream::quota_headers::CodexCreditsHeaders) -> Value {
    serde_json::json!({
        "has_credits": c.has_credits,
        "unlimited": c.unlimited,
        "balance": c.balance.as_deref(),
        "fetched_at": c.fetched_at_ms,
    })
}

fn passive_credits_from_value(
    v: &Value,
) -> Option<gateway_upstream::quota_headers::CodexCreditsHeaders> {
    let o = v.as_object()?;
    Some(gateway_upstream::quota_headers::CodexCreditsHeaders {
        has_credits: o.get("has_credits").and_then(Value::as_bool)?,
        unlimited: o.get("unlimited").and_then(Value::as_bool)?,
        balance: o.get("balance").and_then(Value::as_str).map(str::to_owned),
        fetched_at_ms: o
            .get("fetched_at")
            .and_then(scheduler_proto::codex_quota::parse_sample_time)?,
    })
}

/// The window patch a passive event merges: its typed 5h / 7d fields (classified by window
/// length by the passive parser, the same classification the scheduler node uses) under their
/// canonical roles, dated by the event's own window time. A patch that files a non-standard
/// window (24h, …) is merged as is. Non-window keys of `extra_patch` are kept.
fn passive_window_patch(ev: &CodexRuntimePersistEvent) -> Map<String, Value> {
    let mut patch = ev.extra_patch.clone();
    patch.remove("codex_limited_until");
    if let Some(account) = passive_account(ev) {
        patch.insert(
            vm2_schedcfg::codex_quota_record::ACCOUNT_KEY.into(),
            Value::String(account.to_owned()),
        );
    }
    // A previously coalesced batch already carries canonical windows with independent clocks.
    // Rebuilding from the typed columns would advance both clocks to the last frame.
    if patch.keys().any(|key| {
        key.ends_with("_sampled_at") && vm2_schedcfg::codex_quota_record::is_window_key(key)
    }) {
        return patch;
    }
    if vm2_schedcfg::codex_quota_record::has_custom_window(&patch)
        || vm2_schedcfg::codex_quota_record::weekly_first(&patch)
    {
        return patch;
    }
    patch.retain(|k, _| {
        k == vm2_schedcfg::codex_quota_record::ACCOUNT_KEY
            || !vm2_schedcfg::codex_quota_record::is_window_key(k)
    });
    let at = ev
        .extra_patch
        .get("codex_usage_updated_at")
        .and_then(scheduler_proto::codex_quota::parse_sample_time)
        .unwrap_or(ev.observed_at_ms);
    let mut any = false;
    for (role, minutes, used, reset) in [
        ("primary", 300, ev.used_5h_pct, ev.reset_5h_at_ms),
        ("secondary", 10_080, ev.used_7d_pct, ev.reset_7d_at_ms),
    ] {
        if used.is_none() && reset.is_none() {
            continue;
        }
        any = true;
        patch.insert(
            format!("codex_{role}_used_percent"),
            serde_json::json!(used),
        );
        patch.insert(
            format!("codex_{role}_window_minutes"),
            serde_json::json!(minutes),
        );
        patch.insert(
            format!("codex_{role}_reset_at"),
            reset.map_or(Value::Null, |ms| {
                Value::String(vm2_store::jscompat_local::iso_from_ms(ms as i64))
            }),
        );
    }
    if any {
        patch.insert(
            "codex_usage_updated_at".into(),
            Value::String(vm2_store::jscompat_local::iso_from_ms(at as i64)),
        );
    }
    patch
}

/// The account key a passive event's reading belongs to (`None` = not known).
fn passive_account(ev: &CodexRuntimePersistEvent) -> Option<&str> {
    scheduler_proto::codex_quota::quota_account(&ev.grant.account_key)
}

/// A standard window of a merged extra as the row columns hold it: `(used %, reset ms)`.
fn extra_window_columns(extra: &Value, id: &str) -> (Option<f64>, Option<u64>) {
    let Some(w) = vm2_schedcfg::codex::codex_window_reading(extra, id) else {
        return (None, None);
    };
    let reset = scheduler_proto::codex_quota::parse_sample_time(&w.absolute_reset());
    (w.used_percent, reset)
}

/// Coalesce two passive events of one slot in the same write-behind batch under the one merge
/// rule (#4649 review round 4): window by length and credits each by their own sample time, so
/// two frames that file a window under different roles (P1-3) keep both windows; an account
/// change within the batch drops the earlier account's fields. Non-window keys of the patch
/// (`codex_limited_until`, the reached type, …) come from the later event; `limited_until`
/// keeps the later deadline.
pub(crate) fn merge_codex_runtime_event(
    target: &mut CodexRuntimePersistEvent,
    incoming: CodexRuntimePersistEvent,
) {
    let clock = target.observed_at_ms.max(incoming.observed_at_ms);
    let keep_metadata = !scheduler_proto::codex_quota::incoming_wins(
        Some(incoming.observed_at_ms),
        Some(target.observed_at_ms),
        clock,
    );
    if matches!((passive_account(target), passive_account(&incoming)), (Some(a),Some(b)) if a != b)
    {
        if !keep_metadata {
            *target = incoming;
        }
        return;
    }
    let carries_limited_key = target.extra_patch.contains_key("codex_limited_until")
        || incoming.extra_patch.contains_key("codex_limited_until");
    let account = passive_account(&incoming)
        .or_else(|| passive_account(target))
        .map(str::to_owned);
    let held = Value::Object(passive_window_patch(target));
    let merged = vm2_schedcfg::codex_quota_record::merge_codex_reading(
        Some(&held),
        target.credits.as_ref().map(passive_credits_value).as_ref(),
        &passive_window_patch(&incoming),
        incoming
            .credits
            .as_ref()
            .map(passive_credits_value)
            .as_ref(),
        account.as_deref(),
        clock,
        scheduler_proto::codex_quota::SampleOrder::PassiveCarried {
            carried: incoming.carried,
        },
    );
    // A field keeps the carried flag and the node frame of whichever event supplied the merged
    // value.
    for (i, applied) in merged.applied.into_iter().enumerate() {
        if applied {
            target.carried[i] = incoming.carried[i];
            target.passive_gens[i] = incoming.passive_gens[i];
        }
    }
    let mut patch = merged.extra;
    if keep_metadata {
        // The earlier-observed event's other keys do not replace the later one's.
        for (k, v) in &target.extra_patch {
            if !incoming.extra_patch.contains_key(k)
                || vm2_schedcfg::codex_quota_record::is_window_key(k)
            {
                continue;
            }
            patch.insert(k.clone(), v.clone());
        }
    }
    let merged_value = Value::Object(patch.clone());
    let (u5, r5) = extra_window_columns(&merged_value, "5h");
    let (u7, r7) = extra_window_columns(&merged_value, "7d");
    target.used_5h_pct = u5;
    target.reset_5h_at_ms = r5;
    target.used_7d_pct = u7;
    target.reset_7d_at_ms = r7;
    target.credits = merged.credits.as_ref().and_then(passive_credits_from_value);
    target.extra_patch = patch;
    target.observed_at_ms = clock;
    if let Some(a) = account {
        target.grant.account_key = a.into();
    }
    target.limited_until_ms = match (target.limited_until_ms, incoming.limited_until_ms) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    if let Some(until) = target.limited_until_ms
        && carries_limited_key
    {
        target.extra_patch.insert(
            "codex_limited_until".to_owned(),
            Value::String(vm2_store::jscompat_local::iso_from_ms(until as i64)),
        );
    }
    target.critical |= incoming.critical;
}

fn credits_value_is_spendable(v: Option<&Value>) -> Option<bool> {
    let obj = v?.as_object()?;
    let unlimited = obj
        .get("unlimited")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_credits = obj
        .get("has_credits")
        .or_else(|| obj.get("hasCredits"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some(unlimited || has_credits)
}

fn codex_runtime_event_has_valid_quota_or_credits(ev: &CodexRuntimePersistEvent) -> bool {
    ev.used_5h_pct.is_some_and(|v| v.is_finite() && v >= 0.0)
        || ev.used_7d_pct.is_some_and(|v| v.is_finite() && v >= 0.0)
        || ev.reset_5h_at_ms.is_some_and(|ms| ms > 0)
        || ev.reset_7d_at_ms.is_some_and(|ms| ms > 0)
        || ev.credits.is_some()
}

fn codex_runtime_event_observed_after_refresh_error(
    rec: &vm2_store::repos::codex_slot_runtime::CodexSlotRuntimeRecord,
    observed_at_ms: u64,
) -> bool {
    let Ok(observed_ms) = i64::try_from(observed_at_ms) else {
        return false;
    };
    if observed_ms <= 0 {
        return false;
    }
    let error_ts = rec
        .refresh_error_at
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let u = rec.updated_at.trim();
            (!u.is_empty()).then_some(u)
        });
    match error_ts {
        Some(ts) => {
            vm2_store::jscompat_local::parse_date_ms(ts).is_some_and(|err_ms| observed_ms > err_ms)
        }
        None => true,
    }
}

fn current_codex_frame(
    engine: &SchedulerEngine,
    ev: &CodexRuntimePersistEvent,
) -> Option<scheduler_proto::CodexGrant> {
    let snapshot = engine.config_snapshot();
    let key = format!("codex_vm:{}", ev.vm_id);
    let current = snapshot.codex_grant(&key)?;
    current.resolve(&ev.vm_id, &ev.grant).map(|resolved| {
        if scheduler_proto::codex_quota::quota_account(&current.account_key).is_none()
            && scheduler_proto::codex_quota::quota_account(&ev.grant.account_key).is_none()
        {
            ev.grant.clone()
        } else {
            resolved
        }
    })
}

fn queue_codex_event(
    engine: &SchedulerEngine,
    pending: &mut HashMap<String, CodexRuntimePersistEvent>,
    mut ev: CodexRuntimePersistEvent,
) {
    let Some(current) = current_codex_frame(engine, &ev) else {
        return;
    };
    ev.grant = current;
    // The new owner wins even on a millisecond tie with the previous owner's queued frame.
    if let Some(held) = pending.get_mut(ev.vm_id.as_str())
        && ev.grant.resolve(&ev.vm_id, &held.grant).is_some()
    {
        // Bind before building the held patch. Otherwise the merge sees a
        // different owner and discards windows absent from this partial frame.
        held.grant.clone_from(&ev.grant);
        merge_codex_runtime_event(held, ev);
        return;
    }
    pending.insert(ev.vm_id.to_string(), ev);
}

pub(crate) fn apply_queued_codex_event(
    engine: &SchedulerEngine,
    existing: Option<vm2_store::repos::codex_slot_runtime::CodexSlotRuntimeRecord>,
    ev: &CodexRuntimePersistEvent,
    owner: &scheduler_proto::CodexGrant,
    writer_now_ms: u64,
) -> Option<(
    vm2_store::repos::codex_slot_runtime::CodexSlotRuntimeRecord,
    bool,
    scheduler_proto::codex_quota::Applied,
)> {
    // Ownership may change while the batch waits for the PG lock.
    let current = current_codex_frame(engine, ev)?;
    owner.resolve(&ev.vm_id, &current)?;
    let mut resolved;
    let ev = if owner != &ev.grant {
        resolved = ev.clone();
        resolved.grant = owner.clone();
        &resolved
    } else {
        ev
    };
    Some(apply_codex_runtime_event_to_record_applied(
        existing,
        ev,
        writer_now_ms,
    ))
}

/// The write-behind committed `ev` at row revision `rev`, its `applied` fields landing: the node
/// learns that the frames it took them from are now the committed row value (#4680 review P1-2).
pub(crate) fn ack_committed_codex_event(
    engine: &SchedulerEngine,
    ev: &CodexRuntimePersistEvent,
    applied: scheduler_proto::codex_quota::Applied,
    rev: u64,
) {
    engine.ack_codex_passive(
        &format!("codex_vm:{}", ev.vm_id),
        &ev.grant,
        ev.passive_gens,
        applied,
        Some(rev),
    );
}

#[cfg(test)]
pub(crate) fn apply_codex_runtime_event_to_record(
    existing: Option<vm2_store::repos::codex_slot_runtime::CodexSlotRuntimeRecord>,
    ev: &CodexRuntimePersistEvent,
    writer_now_ms: u64,
) -> (
    vm2_store::repos::codex_slot_runtime::CodexSlotRuntimeRecord,
    bool,
) {
    let (rec, changed, _) =
        apply_codex_runtime_event_to_record_applied(existing, ev, writer_now_ms);
    (rec, changed)
}

/// [`apply_codex_runtime_event_to_record`], also returning which fields of the event landed.
fn apply_codex_runtime_event_to_record_applied(
    existing: Option<vm2_store::repos::codex_slot_runtime::CodexSlotRuntimeRecord>,
    ev: &CodexRuntimePersistEvent,
    writer_now_ms: u64,
) -> (
    vm2_store::repos::codex_slot_runtime::CodexSlotRuntimeRecord,
    bool,
    scheduler_proto::codex_quota::Applied,
) {
    let mut rec =
        existing.unwrap_or_else(
            || vm2_store::repos::codex_slot_runtime::CodexSlotRuntimeRecord {
                vm_id: ev.vm_id.to_string(),
                extra: Value::Object(Map::new()),
                ..Default::default()
            },
        );
    if rec.vm_id.trim().is_empty() {
        rec.vm_id = ev.vm_id.to_string();
    }
    crate::cp_routes::vm_codex::prepare_codex_runtime_row(&mut rec, passive_account(ev));

    // The write-behind queue can drain after a newer explicit refresh committed: 5h, 7d and
    // credits each land only when sampled after the row's value, under the one merge rule
    // (#4649 review round 4). A window is identified by its length, not its role; a field the
    // frame lacks keeps the row's; a frame of another account drops the row's fields first.
    let existing_window_ms =
        vm2_schedcfg::codex_quota_record::codex_reading_fields(Some(&rec.extra), None)
            .fields
            .iter()
            .take(2)
            .filter_map(|f| f.as_ref().and_then(|f| f.at))
            .map(|at| scheduler_proto::codex_quota::held_rank(at, writer_now_ms))
            .max();
    let prev_spendable = credits_value_is_spendable(rec.credits.as_ref());
    let patch = passive_window_patch(ev);
    let merged = vm2_schedcfg::codex_quota_record::merge_codex_reading(
        Some(&rec.extra),
        rec.credits.as_ref(),
        &patch,
        ev.credits.as_ref().map(passive_credits_value).as_ref(),
        passive_account(ev),
        writer_now_ms,
        scheduler_proto::codex_quota::SampleOrder::PassiveCarried {
            carried: ev.carried,
        },
    );
    let [apply_5h, apply_7d, apply_credits, reset_5h, reset_7d] = merged.applied;
    let apply_window = apply_5h || apply_7d || reset_5h || reset_7d;
    rec.extra = Value::Object(merged.extra);
    let (u5, r5) = extra_window_columns(&rec.extra, "5h");
    let (u7, r7) = extra_window_columns(&rec.extra, "7d");
    rec.used_5h_pct = u5;
    rec.used_7d_pct = u7;
    rec.reset_5h_at = r5.map(|ms| vm2_store::jscompat_local::iso_from_ms(ms as i64));
    rec.reset_7d_at = r7.map(|ms| vm2_store::jscompat_local::iso_from_ms(ms as i64));
    if apply_window {
        let roll_now =
            scheduler_proto::codex_quota::clamp_sample_time(ev.observed_at_ms, writer_now_ms)
                as f64;
        rec.window_history = vm2_sched_helpers::dataplane::window::roll_codex_window_history(
            rec.window_history.as_ref(),
            rec.used_5h_pct,
            rec.reset_5h_at.as_deref(),
            rec.used_7d_pct,
            rec.reset_7d_at.as_deref(),
            roll_now,
        );
    }
    rec.credits = merged.credits;
    let credits_spendable_changed =
        apply_credits && prev_spendable != credits_value_is_spendable(rec.credits.as_ref());

    let incoming_limited_ms = ev.limited_until_ms.map(|ms| ms as i64).or_else(|| {
        ev.extra_patch
            .get("codex_limited_until")
            .and_then(Value::as_str)
            .and_then(vm2_store::jscompat_local::parse_date_ms)
    });
    let apply_limited = incoming_limited_ms.is_some()
        && scheduler_proto::codex_quota::incoming_wins(
            Some(ev.observed_at_ms),
            existing_window_ms,
            writer_now_ms,
        );
    if apply_limited && let Some(ms_i64) = incoming_limited_ms {
        let existing_limited_ms = rec.limited_until_ms.or_else(|| {
            rec.extra
                .get("codex_limited_until")
                .and_then(Value::as_str)
                .and_then(vm2_store::jscompat_local::parse_date_ms)
        });
        let next_until = existing_limited_ms.map_or(ms_i64, |prev| prev.max(ms_i64));
        if ev.limited_until_ms.is_some() {
            rec.limited_until_ms = Some(next_until);
        }
        if ev.extra_patch.contains_key("codex_limited_until")
            && let Some(obj) = rec.extra.as_object_mut()
        {
            obj.insert(
                "codex_limited_until".to_owned(),
                Value::String(vm2_store::jscompat_local::iso_from_ms(next_until)),
            );
        }
    }

    let mut cleared_refresh_error = false;
    if (apply_window || apply_credits)
        && (rec.refresh_error.is_some() || rec.refresh_error_at.is_some())
        && codex_runtime_event_has_valid_quota_or_credits(ev)
        && codex_runtime_event_observed_after_refresh_error(&rec, ev.observed_at_ms)
    {
        rec.refresh_error = None;
        rec.refresh_error_at = None;
        cleared_refresh_error = true;
    }

    if !apply_window && !apply_credits && !apply_limited && !cleared_refresh_error {
        return (rec, false, merged.applied);
    }

    let observed =
        scheduler_proto::codex_quota::clamp_sample_time(ev.observed_at_ms, writer_now_ms);
    let observed_iso = vm2_store::jscompat_local::iso_from_ms(observed as i64);
    let existing_usage_ms = rec
        .usage_updated_at
        .as_deref()
        .and_then(scheduler_proto::codex_quota::parse_sample_time_str);
    if scheduler_proto::codex_quota::incoming_wins(Some(observed), existing_usage_ms, writer_now_ms)
    {
        rec.usage_updated_at = Some(observed_iso.clone());
    }
    // Keep the row's modification watermark monotonic independently of quota sample times.
    if rec.updated_at.as_str() < observed_iso.as_str() {
        rec.updated_at = observed_iso;
    }
    (
        rec,
        credits_spendable_changed || cleared_refresh_error,
        merged.applied,
    )
}

pub(crate) fn should_trigger_codex_runtime_topology_resync(
    last_notified_at: Option<tokio::time::Instant>,
    now: tokio::time::Instant,
    critical: bool,
) -> bool {
    let min_gap = if critical {
        CODEX_RUNTIME_TOPO_THROTTLE_CRITICAL
    } else {
        CODEX_RUNTIME_TOPO_THROTTLE_NORMAL
    };
    match last_notified_at {
        None => true,
        Some(prev) => now.saturating_duration_since(prev) >= min_gap,
    }
}

pub(crate) fn build_codex_runtime_persist_hook(
    engine: Arc<SchedulerEngine>,
    tx: tokio::sync::mpsc::Sender<CodexRuntimePersistEvent>,
) -> CodexRuntimePersistHook {
    Arc::new(move |ev: CodexRuntimePersistEvent| {
        if let Err(err) = tx.try_send(ev) {
            let dropped = err.into_inner();
            // Carried fields may still have their own in-flight event. Release only
            // this delta, and only if it is still the node's latest generation.
            engine.ack_codex_passive(
                &format!("codex_vm:{}", dropped.vm_id),
                &dropped.grant,
                dropped.passive_gens,
                dropped.carried.map(|carried| !carried),
                None,
            );
            debug!("codex_slot_runtime queue full or closed; released dropped delta");
        }
    })
}

#[cfg(test)]
pub(crate) mod quota_pg_tests;

/// `account` is the account key (`account_session_key`) whose refresh token produced `reason`.
async fn persist_refresh_result_inner(
    store: vm2_store::Store,
    vm_id: String,
    reason: Option<String>,
    at: String,
    grant: &scheduler_proto::CodexGrant,
) -> bool {
    let repo = store.codex_slot_runtime();
    let result = match reason {
        Some(code) => repo.set_refresh_error(&vm_id, &code, &at, grant).await,
        None => repo.clear_refresh_error(&vm_id, &at, grant).await,
    };
    match result {
        Ok(committed) => committed.publish(store.cache().as_ref()),
        Err(e) => {
            warn!(vm_id, error = %e, "persisting Codex refresh status failed");
            false
        }
    }
}

#[cfg(test)]
pub(crate) async fn persist_refresh_result(
    store: vm2_store::Store,
    vm_id: String,
    reason: Option<String>,
    at: String,
    account: Option<String>,
) {
    let _ = persist_refresh_result_inner(
        store,
        vm_id,
        reason,
        at,
        &scheduler_proto::CodexGrant {
            account_key: account.unwrap_or_default().into(),
            version: None,
        },
    )
    .await;
}

async fn flush_codex_runtime_batch(
    engine: &SchedulerEngine,
    vm2_store: &vm2_store::Store,
    pending: &mut HashMap<String, CodexRuntimePersistEvent>,
    topology_resync_wake: Option<&Arc<Notify>>,
    topology_trigger_slot: &Arc<OnceLock<CodexRuntimeTopologyTrigger>>,
    list_cache_invalidator_slot: &Arc<OnceLock<CodexRuntimeListCacheInvalidator>>,
    last_topo_notify: &mut Option<tokio::time::Instant>,
) {
    if pending.is_empty() {
        return;
    }
    let drained: Vec<(String, CodexRuntimePersistEvent)> = pending.drain().collect();
    let repo = vm2_store.codex_slot_runtime();
    let mut persisted_any = false;
    let mut batch_critical = false;

    for (vm_id, ev) in drained {
        // Read, merge and write under the row lock: an official probe merging the same row
        // in between is neither lost nor overwritten.
        let mut credits_changed = false;
        let mut applied = [false; 5];
        let mut rolled_window = false;
        let merged = repo
            .merge_passive(&vm_id, &ev.grant, |existing, owner| {
                // A pre-lock clock would rank writes committed during our wait as future.
                let writer_now_ms = vm2_store.now_ms() as u64;
                let before_hist = existing.as_ref().and_then(|r| r.window_history.clone());
                let (next, changed, landed) =
                    apply_queued_codex_event(engine, existing, &ev, owner, writer_now_ms)?;
                credits_changed = changed;
                applied = landed;
                rolled_window = !vm2_sched_helpers::dataplane::window::rolled_prev_windows(
                    before_hist.as_ref(),
                    next.window_history.as_ref(),
                )
                .is_empty();
                Some(next)
            })
            .await;
        match merged {
            Ok(committed) => {
                // Defer cache invalidation to the batch throttler below; publishing per-row
                // emits `sched:` immediately and bypasses the 5s topology resync throttle.
                let Some(saved) = committed.into_parts().0 else {
                    continue;
                };
                if rolled_window {
                    vm2_panel::slot_usage::spawn_seal_codex_runtime(
                        vm2_store.clone(),
                        saved.clone(),
                        vm2_store.now_ms(),
                    );
                }
                ack_committed_codex_event(
                    engine,
                    &ev,
                    applied,
                    vm2_store::repos::codex_slot_runtime::row_revision(Some(&saved)),
                );
                persisted_any = true;
                batch_critical |= ev.critical || credits_changed;
            }
            Err(e) => {
                // This batch is terminal. Release only its own pending generations
                // so a later seed can reconcile them without inventing a commit.
                engine.ack_codex_passive(
                    &format!("codex_vm:{vm_id}"),
                    &ev.grant,
                    ev.passive_gens,
                    [true; 5],
                    None,
                );
                warn!(
                    vm_id = %vm_id,
                    error = %e,
                    "codex_slot_runtime async write-behind merge failed"
                );
            }
        }
    }

    if persisted_any {
        if let Some(invalidate) = list_cache_invalidator_slot.get() {
            invalidate();
        }
        let now = tokio::time::Instant::now();
        if should_trigger_codex_runtime_topology_resync(*last_topo_notify, now, batch_critical) {
            *last_topo_notify = Some(now);
            if let Some(cb) = topology_trigger_slot.get() {
                cb(&["codex_slot_runtime"]);
            } else {
                vm2_store
                    .cache()
                    .invalidate(vm2_store::cache::Invalidation::prefixes(
                        vm2_store::cache::topology_prefixes(&["codex_slot_runtime"]),
                    ));
                if let Some(wake) = topology_resync_wake {
                    wake.notify_one();
                }
            }
        }
    }
}

const CODEX_PER_SLOT_MAX_CACHED_SLOTS: usize = 2_048;

pub(crate) struct CodexPerSlotRefresher {
    project_root: PathBuf,
    runtime_view: Arc<dyn FleetSnapshotStore>,
    vm2_store: Option<vm2_store::Store>,
    list_cache_invalidator: Arc<OnceLock<CodexRuntimeListCacheInvalidator>>,
    token_url: String,
    locks: DashMap<String, Arc<tokio::sync::Mutex<()>>>,
    recent_rotations: DashMap<String, (String, u64)>,
    refresh_backoff: Arc<crate::cp_routes::codex_cred_runtime::CodexRefreshBackoff>,
}

impl CodexPerSlotRefresher {
    pub(crate) fn new(
        project_root: PathBuf,
        runtime_view: Arc<dyn FleetSnapshotStore>,
        vm2_store: Option<vm2_store::Store>,
    ) -> Self {
        Self {
            project_root,
            runtime_view,
            vm2_store,
            list_cache_invalidator: Arc::new(OnceLock::new()),
            token_url: CODEX_OAUTH_TOKEN_URL.to_owned(),
            locks: DashMap::new(),
            recent_rotations: DashMap::new(),
            refresh_backoff: Arc::new(
                crate::cp_routes::codex_cred_runtime::CodexRefreshBackoff::default(),
            ),
        }
    }

    pub(crate) fn refresh_backoff(
        &self,
    ) -> Arc<crate::cp_routes::codex_cred_runtime::CodexRefreshBackoff> {
        Arc::clone(&self.refresh_backoff)
    }

    pub(crate) fn with_list_cache_invalidator(
        mut self,
        slot: Arc<OnceLock<CodexRuntimeListCacheInvalidator>>,
    ) -> Self {
        self.list_cache_invalidator = slot;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_token_url(mut self, url: impl Into<String>) -> Self {
        self.token_url = url.into();
        self
    }

    pub(crate) fn as_hook(self: Arc<Self>) -> CodexPerSlotRefreshHook {
        Arc::new(move |vm_id: String, grant| {
            let this = Arc::clone(&self);
            Box::pin(async move { this.refresh_for_grant(&vm_id, grant).await })
        })
    }

    fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    fn first_account_tokens(accounts: &[Value]) -> (String, String) {
        let Some(first) = accounts.first().and_then(Value::as_object) else {
            return (String::new(), String::new());
        };
        let access = first
            .get("access_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        let refresh = first
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        (access, refresh)
    }

    fn is_grant_dead_oauth_error(
        status: u16,
        payload: &Value,
        raw_text: &str,
    ) -> Option<CompactString> {
        if status != 400 && status != 401 && status != 403 {
            return None;
        }
        let err_code = payload
            .get("error")
            .and_then(Value::as_str)
            .or_else(|| {
                payload
                    .get("error")
                    .and_then(Value::as_object)
                    .and_then(|o| o.get("code"))
                    .and_then(Value::as_str)
            })
            .unwrap_or("");
        let err_desc = payload
            .get("error_description")
            .and_then(Value::as_str)
            .or_else(|| {
                payload
                    .get("error")
                    .and_then(Value::as_object)
                    .and_then(|o| o.get("message"))
                    .and_then(Value::as_str)
            })
            .unwrap_or("");
        let blob = format!("{err_code} {err_desc} {raw_text}").to_ascii_lowercase();
        if blob.contains("refresh_token_reused") {
            return Some(CompactString::const_new("refresh_token_reused"));
        }
        if blob.contains("token_revoked")
            || blob.contains("oauth_revoked")
            || blob.contains("invalidated oauth token")
            || blob.contains("token has been revoked")
            || blob.contains("refresh_token_revoked")
            || blob.contains("invalid_grant")
        {
            return Some(CompactString::const_new("oauth_revoked"));
        }
        None
    }

    pub(crate) fn token_url(&self) -> &str {
        &self.token_url
    }

    pub(crate) fn slot_lock(&self, vm_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let key = vm_id.trim();
        if !self.locks.contains_key(key) && self.locks.len() >= CODEX_PER_SLOT_MAX_CACHED_SLOTS {
            // Only evict idle per-slot locks (no active holder or waiter outside the map).
            self.locks.retain(|_, lock| Arc::strong_count(lock) > 1);
        }
        self.locks
            .entry(key.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub(crate) fn record_rotation(&self, vm_id: &str, access_token: &str) {
        let vm_id = vm_id.trim();
        let access_token = access_token.trim();
        if !vm_id.is_empty() && !access_token.is_empty() {
            self.refresh_backoff.clear(vm_id);
            let now = Self::now_ms();
            if !self.recent_rotations.contains_key(vm_id)
                && self.recent_rotations.len() >= CODEX_PER_SLOT_MAX_CACHED_SLOTS
            {
                self.prune_stale_rotations(now);
            }
            self.recent_rotations
                .insert(vm_id.to_owned(), (access_token.to_owned(), now));
        }
    }

    fn prune_stale_rotations(&self, now_ms: u64) {
        self.recent_rotations
            .retain(|_, (_, ts)| now_ms.saturating_sub(*ts) <= CODEX_PER_SLOT_ROTATION_COALESCE_MS);
        if self.recent_rotations.len() >= CODEX_PER_SLOT_MAX_CACHED_SLOTS {
            if let Some(oldest_key) = self
                .recent_rotations
                .iter()
                .min_by_key(|e| e.value().1)
                .map(|e| e.key().clone())
            {
                self.recent_rotations.remove(&oldest_key);
            }
        }
    }

    #[cfg(test)]
    pub(crate) async fn refresh_per_slot(&self, vm_id: &str) -> CodexAccessRefreshOutcome {
        let store = vm2_slot::vm_file::VmStore::new(
            self.project_root.to_string_lossy().into_owned(),
            Arc::new(vm2_slot::util::SystemClock),
        );
        let grant = store
            .read(vm_id)
            .unwrap()
            .as_ref()
            .map(crate::cp_routes::vm_codex::record_grant)
            .unwrap_or_default();
        self.refresh_for_grant(vm_id, grant).await
    }

    async fn refresh_for_grant(
        &self,
        vm_id: &str,
        grant: scheduler_proto::CodexGrant,
    ) -> CodexAccessRefreshOutcome {
        let vm_id = vm_id.trim();
        if vm_id.is_empty() {
            return CodexAccessRefreshOutcome::Skipped {
                reason: CompactString::const_new("empty_vm_id"),
            };
        }

        // Capture pre-lock access token to detect concurrent rotation by another waiter.
        let (pre_lock_access, _) =
            Self::first_account_tokens(&read_codex_accounts(&self.project_root, vm_id));

        let lock = self.slot_lock(vm_id);
        let _guard = lock.lock().await;
        let grant = grant.for_slot(vm_id);
        let current = || {
            let store = vm2_slot::vm_file::VmStore::new(
                self.project_root.to_string_lossy().into_owned(),
                Arc::new(vm2_slot::util::SystemClock),
            );
            let record = store.read(vm_id).ok()??;
            (crate::cp_routes::vm_codex::record_grant(&record) == grant).then_some(record)
        };
        let stale = || CodexAccessRefreshOutcome::Skipped {
            reason: CompactString::const_new("account_changed"),
        };
        let Some(record) = current() else {
            return stale();
        };

        let accounts = read_codex_accounts(&self.project_root, vm_id);
        let (disk_access, refresh_token) = Self::first_account_tokens(&accounts);
        let now_ms = Self::now_ms();

        // Singleflight coalesce: if another concurrent request rotated this slot while we waited
        // (or within the coalesce window), reuse the rotated token without double-refreshing.
        if !disk_access.is_empty() && !pre_lock_access.is_empty() && disk_access != pre_lock_access
        {
            return CodexAccessRefreshOutcome::Rotated;
        }
        if let Some(entry) = self.recent_rotations.get(vm_id) {
            let (ref rotated_access, rotated_at) = *entry.value();
            if !rotated_access.is_empty()
                && rotated_access == &disk_access
                && now_ms.saturating_sub(rotated_at) <= CODEX_PER_SLOT_ROTATION_COALESCE_MS
            {
                return CodexAccessRefreshOutcome::Rotated;
            }
        }

        if refresh_token.is_empty() {
            return CodexAccessRefreshOutcome::Skipped {
                reason: CompactString::const_new("missing_refresh_token"),
            };
        }

        if self
            .refresh_backoff
            .remaining_ms(vm_id, now_ms as i64)
            .is_some()
        {
            return CodexAccessRefreshOutcome::Skipped {
                reason: CompactString::const_new("refresh_backoff"),
            };
        }

        // The scheduler snapshot can be absent and does not carry the slot's node binding.
        let vm = vm2_slot::json_bridge::to_serde(&vm2_slot::jscompat_local::json::JsValue::Object(
            record,
        ));
        let node_proxy = match crate::cp_routes::vm_codex::node_credential_proxy(&vm) {
            Ok(url) => url,
            Err(reason) => {
                return CodexAccessRefreshOutcome::Skipped {
                    reason: CompactString::const_new(reason),
                };
            }
        };
        let proxy_url = node_proxy.or_else(|| {
            self.runtime_view.get_vm(vm_id).and_then(|vm| {
                let mut proxy_obj = Map::new();
                if let Some(ref id) = vm.proxy_id {
                    proxy_obj.insert("id".into(), Value::String(id.to_string()));
                }
                if let Some(ref url) = vm.proxy_url {
                    proxy_obj.insert("url".into(), Value::String(url.clone()));
                }
                if proxy_obj.is_empty() {
                    None
                } else {
                    host_proxy_url_for_vm(&serde_json::json!({ "proxy": Value::Object(proxy_obj) }))
                }
            })
        });
        let user_agent = codex_user_agent_override(&self.runtime_view.routing().raw)
            .unwrap_or_else(|| CODEX_DEFAULT_USER_AGENT.to_owned());

        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .timeout(CODEX_PER_SLOT_REFRESH_TIMEOUT);
        if let Some(ref p) = proxy_url {
            match reqwest::Proxy::all(p) {
                Ok(proxy) => {
                    builder = builder.proxy(proxy);
                }
                Err(e) => {
                    warn!(vm_id = %vm_id, error = %e, "codex per-slot refresh invalid proxy url");
                    return CodexAccessRefreshOutcome::Skipped {
                        reason: CompactString::const_new("invalid_proxy_url"),
                    };
                }
            }
        }
        let client = match builder.build() {
            Ok(c) => c,
            Err(e) => {
                warn!(vm_id = %vm_id, error = %e, "codex per-slot refresh failed to build http client");
                return CodexAccessRefreshOutcome::Skipped {
                    reason: CompactString::const_new("http_client_build_failed"),
                };
            }
        };

        let form = [
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token.as_str()),
            ("client_id", CODEX_OAUTH_CLIENT_ID),
            ("scope", CODEX_OAUTH_SCOPE),
        ];
        let resp = match client
            .post(&self.token_url)
            .header("accept", "application/json")
            .header("user-agent", user_agent.as_str())
            .form(&form)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                warn!(vm_id = %vm_id, error = %e, "codex per-slot refresh request failed");
                self.refresh_backoff.record_transient_failure(
                    vm_id,
                    0,
                    None,
                    Self::now_ms() as i64,
                );
                return CodexAccessRefreshOutcome::Skipped {
                    reason: CompactString::const_new(if e.is_timeout() {
                        "refresh_timeout"
                    } else {
                        "refresh_fetch_failed"
                    }),
                };
            }
        };

        let status = resp.status().as_u16();
        let retry_after_ms = crate::cp_routes::codex_cred_runtime::parse_retry_after_ms(
            resp.headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok()),
            Self::now_ms() as i64,
        );
        let raw_text = resp.text().await.unwrap_or_default();
        let payload: Value = serde_json::from_str(&raw_text).unwrap_or(Value::Null);

        if current().is_none() {
            return stale();
        }
        if let Some(reason) = Self::is_grant_dead_oauth_error(status, &payload, &raw_text) {
            self.refresh_backoff.clear(vm_id);
            let observed_at_ms = Self::now_ms();
            if let Some(ref store) = self.vm2_store {
                let store = store.clone();
                let inv_slot = Arc::clone(&self.list_cache_invalidator);
                let vm_id_owned = vm_id.to_owned();
                let reason_owned = Some(reason.to_string());
                let at = vm2_store::jscompat_local::iso_from_ms(observed_at_ms as i64);
                if persist_refresh_result_inner(store, vm_id_owned, reason_owned, at, &grant).await
                    && let Some(invalidate) = inv_slot.get()
                {
                    invalidate();
                }
            }
            return CodexAccessRefreshOutcome::GrantDead {
                reason,
                grant,
                observed_at_ms,
            };
        }

        if status >= 400 {
            self.refresh_backoff.record_transient_failure(
                vm_id,
                status,
                retry_after_ms,
                Self::now_ms() as i64,
            );
            return CodexAccessRefreshOutcome::Skipped {
                reason: CompactString::from(format!("refresh_http_{status}")),
            };
        }

        let new_access = payload
            .get("access_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        if new_access.is_empty() {
            return CodexAccessRefreshOutcome::Skipped {
                reason: CompactString::const_new("refresh_empty_access_token"),
            };
        }
        let next_refresh = payload
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(refresh_token.as_str())
            .to_owned();
        let id_token = payload
            .get("id_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        let expires_at = payload
            .get("expires_in")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite() && *n > 0.0)
            .map(|s| Self::now_ms() as i64 + (s * 1000.0) as i64)
            .unwrap_or(0);

        let files = vm2_slot::vm_file::VmStore::new(
            self.project_root.to_string_lossy().into_owned(),
            Arc::new(vm2_slot::util::SystemClock),
        );
        let outcome = crate::cp_routes::vm_codex::RefreshOutcome {
            access_token: new_access,
            refresh_token: next_refresh,
            id_token,
            expires_at,
        };
        if let Err((reason, _)) = crate::cp_routes::vm_codex::persist_refreshed_codex_tokens_to(
            &self.project_root,
            &files,
            self.vm2_store.as_ref(),
            vm_id,
            &outcome,
            &grant,
        )
        .await
        {
            return CodexAccessRefreshOutcome::Skipped {
                reason: if reason == "credential_write_failed" {
                    CompactString::const_new("credentials_write_failed")
                } else {
                    reason.into()
                },
            };
        }
        self.record_rotation(vm_id, &outcome.access_token);
        if let Some(invalidate) = self.list_cache_invalidator.get() {
            invalidate();
        }
        CodexAccessRefreshOutcome::Rotated
    }
}

/// Fully wired production Rust dataplane runtime connecting all workspace crates and
/// supervising every background task via a unified `tokio::sync::watch` cancellation channel.
pub struct WiredGatewayRuntime {
    pub store: Arc<GatewayStore>,
    pub dataplane: GatewayDataPlane,
    pub spec_registry: Arc<SpecRegistry>,
    pub spec_reload: SpecReloadCoordinator,
    pub price_catalog: Arc<PriceCatalog>,
    pub direct_dialer: Arc<ClusterDirectDialer>,
    pub agent_sessions: Arc<AgentSessionClient>,
    pub(crate) codex_per_slot_refresher: Arc<CodexPerSlotRefresher>,
    /// The `claude-translation` plugin engine: the data plane writes through it, the panel
    /// (`cp_wire::plugins`) loads and changes its settings.
    pub translation: Arc<gateway_translation::engine::Engine>,
    engine: Arc<SchedulerEngine>,
    vm2_risk_engine: Arc<Vm2RiskEngine>,
    rust_topology_controller: Option<RustTopologyController>,
    topology_resync_wake: Option<Arc<Notify>>,
    codex_runtime_topology_trigger: Arc<OnceLock<CodexRuntimeTopologyTrigger>>,
    anthropic_quota_sink: Arc<OnceLock<AnthropicQuotaSink>>,
    codex_runtime_list_cache_invalidator: Arc<OnceLock<CodexRuntimeListCacheInvalidator>>,
    codex_degraded_monitor:
        Arc<OnceLock<Arc<vm2_monitors::openai_degraded::OpenAiDegradedMonitor>>>,
    shutdown_tx: watch::Sender<bool>,
    bg_tasks: Vec<(&'static str, tokio::task::JoinHandle<()>)>,
    task_names: Vec<&'static str>,
}

impl WiredGatewayRuntime {
    pub async fn open(
        cfg: &GatewayConfig,
        engine: Arc<SchedulerEngine>,
    ) -> Result<Self, StoreError> {
        Self::open_with_handover(cfg, engine, None).await
    }

    pub async fn open_with_handover(
        cfg: &GatewayConfig,
        engine: Arc<SchedulerEngine>,
        handover: Option<Arc<HandoverCoordinator>>,
    ) -> Result<Self, StoreError> {
        let store = Arc::new(GatewayStore::open(&cfg.to_store_config()).await?);
        match std::env::var("KIN_EXECUTION_BOARD").as_deref() {
            Ok("redis") => engine
                .install_execution_board(
                    crate::execution::connect(cfg, store.db.pool().clone()).await?,
                )
                .map_err(|e| StoreError::Config(e.into()))?,
            Ok("local") | Err(std::env::VarError::NotPresent) => {}
            _ => {
                return Err(StoreError::Config(
                    "KIN_EXECUTION_BOARD must be local or redis".into(),
                ));
            }
        }
        let spec_registry = Arc::new(SpecRegistry::new(cfg.project_root.clone()));
        global_spec_registry().store_loaded((*spec_registry.current()).clone());

        let price_catalog = Arc::new(PriceCatalog::new());
        let direct_dialer = Arc::new(ClusterDirectDialer::new());

        let runs_topology_controller = !cfg.external_topology;

        let google_ai_plan_store = match GoogleAiPlanStore::new(
            cfg.data_dir.clone(),
            Some(Arc::clone(&store.scheduler_store)),
        ) {
            Ok(s) => {
                s.set_fleet_store(store.runtime_view.clone());
                if let Err(e) = s.hydrate_from_storage().await {
                    warn!(error = %e, "initial GoogleAiPlanStore hydration degraded");
                }
                Some(s)
            }
            Err(e) => {
                warn!(error = %e, "failed to initialize GoogleAiPlanStore");
                None
            }
        };

        // Establish authoritative topology & `self.nodes` behind the admission barrier
        // BEFORE hydrating the 5 persisted scheduler tables (including `credential_health_states`)
        // so credential locks, routing hints, and daily reset timezones apply immediately on restart.
        let _ = refresh_price_catalog_from_db(&store.scheduler_store, &price_catalog).await;
        let _ = refresh_cluster_direct_links_from_db(&store.scheduler_store, &direct_dialer).await;
        let rust_topology_controller: Option<RustTopologyController> = if runs_topology_controller {
            let controller = RustTopologyController::new(
                cfg.project_root.clone(),
                cfg.data_dir.clone(),
                Arc::clone(&engine),
                Arc::clone(&store),
                google_ai_plan_store.clone(),
            );
            controller.sync_topology("startup").await;
            Some(controller)
        } else {
            engine.begin_startup_hydration();
            try_refresh_topology_from_db(
                &store.scheduler_store,
                store.runtime_view.as_ref(),
                &engine,
            )
            .await?;
            if let Some(ref gs) = google_ai_plan_store {
                gs.sync_standalone_envs_to_scheduler(&engine);
            }
            hydrate_scheduler_state_from_store(&engine, &store.scheduler_store, "startup").await?;
            let _ = sync_runtime_vm_telemetry(store.runtime_view.as_ref(), &engine);
            engine.finish_startup_hydration();
            None
        };

        let jev_classifier = Arc::new(RemoteHttpJevClassifier::new(ReqwestJevTransport::new()));
        let vm2_risk_engine = Vm2RiskEngine::start(
            store.vm2_risk.clone(),
            store.risk.clone(),
            &cfg.project_root,
            &cfg.data_dir,
        );
        let pre_dispatch: Arc<dyn PreDispatchGate> = Arc::new(
            UnifiedPreDispatchGate::with_classifier(store.risk.clone(), jev_classifier)
                .with_vm2_engine(Arc::clone(&vm2_risk_engine)),
        );
        let license_verifier: Arc<dyn CragLicenseVerifier> =
            Arc::new(LocalCragLicenseVerifier::new());
        let crag_client = Arc::new(
            CragUdsClient::new(
                cfg.project_root.clone(),
                store.runtime_view.clone(),
                license_verifier,
            )
            .with_direct_dialer(Arc::clone(&direct_dialer)),
        );
        let api_direct_client = Arc::new(
            ApiDirectClient::default()
                .with_spec_registry(Arc::clone(&spec_registry))
                .with_runtime_view(Arc::clone(&store.runtime_view)),
        );
        let codex_client = Arc::new(
            CodexUdsClient::new(
                cfg.project_root.clone(),
                store.runtime_view.clone(),
                Arc::clone(&api_direct_client),
            )
            .with_shared_run_dir(cfg.codex_run_dir())
            .with_shared_takeover_check({
                let coordinator = handover.as_ref().map(Arc::downgrade);
                move || {
                    coordinator
                        .as_ref()
                        .and_then(|h| h.upgrade())
                        .is_some_and(|h| h.codex_takeover_pending())
                }
            })
            .with_direct_dialer(Arc::clone(&direct_dialer)),
        );
        let gemini_client = Arc::new(
            CragGeminiClient::new(
                cfg.project_root.clone(),
                store.runtime_view.clone(),
                Arc::clone(&api_direct_client),
            )
            .with_turn_cache(Arc::clone(&store.cache))
            .with_direct_dialer(Arc::clone(&direct_dialer)),
        );
        let google_ai_plan_client = google_ai_plan_store
            .as_ref()
            .map(|s| GoogleAiPlanClient::new(Arc::clone(s), store.runtime_view.clone()));
        let agent_sessions = Arc::new(
            AgentSessionClient::new(Arc::clone(&crag_client))
                .with_direct_dialer(Arc::clone(&direct_dialer)),
        );
        let codex_vm2_store = vm2_store::Store::from_gateway(&store);
        let (codex_runtime_tx, mut codex_runtime_rx) =
            tokio::sync::mpsc::channel::<CodexRuntimePersistEvent>(CODEX_RUNTIME_QUEUE_CAPACITY);
        let codex_runtime_persist_hook =
            build_codex_runtime_persist_hook(engine.clone(), codex_runtime_tx);
        let codex_runtime_topology_trigger: Arc<OnceLock<CodexRuntimeTopologyTrigger>> =
            Arc::new(OnceLock::new());
        let codex_runtime_list_cache_invalidator: Arc<OnceLock<CodexRuntimeListCacheInvalidator>> =
            Arc::new(OnceLock::new());
        let codex_per_slot_refresher = Arc::new(
            CodexPerSlotRefresher::new(
                cfg.project_root.clone(),
                store.runtime_view.clone(),
                Some(codex_vm2_store.clone()),
            )
            .with_list_cache_invalidator(Arc::clone(&codex_runtime_list_cache_invalidator)),
        );
        let (anthropic_quota_tx, mut anthropic_quota_rx) = tokio::sync::mpsc::channel::<
            AnthropicQuotaPersistEvent,
        >(ANTHROPIC_QUOTA_QUEUE_CAPACITY);
        let anthropic_quota_persist_hook = build_anthropic_quota_persist_hook(anthropic_quota_tx);
        let anthropic_quota_sink: Arc<OnceLock<AnthropicQuotaSink>> = Arc::new(OnceLock::new());
        let (codex_degraded_tx, mut codex_degraded_rx) =
            tokio::sync::mpsc::channel::<gateway_upstream::CodexDegradedPassiveEvent>(1024);
        let codex_degraded_passive_hook: gateway_upstream::CodexDegradedPassiveHook = Arc::new(
            move |ev| {
                if let Err(err) = codex_degraded_tx.try_send(ev) {
                    tracing::debug!(error = %err, "codex degraded passive queue full; dropping event");
                }
            },
        );
        let codex_degraded_monitor: Arc<
            OnceLock<Arc<vm2_monitors::openai_degraded::OpenAiDegradedMonitor>>,
        > = Arc::new(OnceLock::new());
        // Off until the panel settings say otherwise; the control plane loads them later.
        let translation = crate::cp_wire::plugins::new_translation_engine();
        translation.attach_store(Arc::new(crate::cp_wire::plugins::GatewaySentStore(
            Arc::clone(&store.cache),
        )));

        let mut failover_builder = FailoverRunner::new(
            Arc::clone(&engine),
            store.auth.clone(),
            store.runtime_view.clone(),
            store.logs.clone(),
            Arc::clone(&pre_dispatch),
            Arc::clone(&crag_client),
            api_direct_client,
        )
        .with_codex_client(codex_client)
        .with_codex_file_cache(Arc::clone(&store.cache))
        .with_gemini_client(gemini_client)
        .with_spec_registry(Arc::clone(&spec_registry))
        .with_price_catalog(Arc::clone(&price_catalog))
        .with_observability(store.observability.clone())
        .with_codex_runtime_persist_hook(codex_runtime_persist_hook)
        .with_anthropic_quota_persist_hook(anthropic_quota_persist_hook)
        .with_codex_per_slot_refresh_hook(Arc::clone(&codex_per_slot_refresher).as_hook())
        .with_codex_degraded_passive_hook(codex_degraded_passive_hook)
        .with_prompt_translator(Arc::new(
            crate::cp_wire::plugins::GatewayPromptTranslator(Arc::clone(&translation)),
        ));
        if let Some(ref gap_cli) = google_ai_plan_client {
            failover_builder = failover_builder.with_google_ai_plan_client(Arc::clone(gap_cli));
        }
        let failover = Arc::new(failover_builder);
        let spec_reload = SpecReloadCoordinator::new(
            Arc::clone(&spec_registry),
            Some(store.runtime_view.clone()),
            Some(crag_client),
        );
        let dataplane = GatewayDataPlane {
            engine: Arc::clone(&engine),
            auth_store: store.auth.clone(),
            fleet_store: store.runtime_view.clone(),
            pre_dispatch,
            failover,
            log_sink: store.logs.clone(),
            agent_sessions: Arc::clone(&agent_sessions),
            price_catalog: Arc::clone(&price_catalog),
            direct_dialer: Arc::clone(&direct_dialer),
            observability: Some(store.observability.clone()),
        };

        let (shutdown_tx, _) = watch::channel(false);
        let mut bg_tasks: Vec<(&'static str, tokio::task::JoinHandle<()>)> = Vec::new();
        let mut task_names: Vec<&'static str> = vec![
            "log_sink_flusher",
            "risk_snapshot_refresher",
            "runtime_view_watcher",
        ];

        // 0. With a topology controller, supervise the 2s diff telemetry + 45s heartbeat +
        //    drift::detect loop (the initial startup snapshot is already synced before 5-table
        //    hydration).
        let topology_resync_wake: Option<Arc<Notify>> =
            if let Some(controller) = rust_topology_controller.clone() {
                let wake = Arc::new(Notify::new());
                let task_wake = Arc::clone(&wake);
                let mut rx = shutdown_tx.subscribe();
                let handle = tokio::spawn(async move {
                    let mut ticker = tokio::time::interval_at(
                        tokio::time::Instant::now() + RUST_TOPOLOGY_TICK_INTERVAL,
                        RUST_TOPOLOGY_TICK_INTERVAL,
                    );
                    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    loop {
                        tokio::select! {
                            _ = rx.changed() => {
                                if *rx.borrow() {
                                    break;
                                }
                            }
                            _ = task_wake.notified() => {
                                if *rx.borrow() {
                                    break;
                                }
                                // Coalesce rapid metadata invalidation bursts so topology sync
                                // does not starve `gemini_host_list` or burn CPU rebuilding.
                                tokio::select! {
                                    _ = rx.changed() => {
                                        if *rx.borrow() {
                                            break;
                                        }
                                    }
                                    _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                                }
                                let _ = controller.sync_topology("metadata_wake").await;
                            }
                            _ = ticker.tick() => {
                                if *rx.borrow() {
                                    break;
                                }
                                controller.tick().await;
                            }
                        }
                    }
                });
                bg_tasks.push(("rust_topology_syncer", handle));
                task_names.push("rust_topology_syncer");
                Some(wake)
            } else {
                None
            };

        // 1. Billing write-behind batch flusher (always active).
        let billing_handle = store.auth.spawn_billing_flusher_with_shutdown(
            Duration::from_millis(250),
            256,
            shutdown_tx.subscribe(),
        );
        bg_tasks.push(("billing_flusher", billing_handle));
        task_names.push("billing_flusher");
        let pool = store.db.pool().clone();
        let mut stop = shutdown_tx.subscribe();
        let reaper = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(30));
            loop {
                tokio::select! {
                    _ = stop.changed() => break,
                    _ = interval.tick() => {
                        if !matches!(tokio::time::timeout(Duration::from_secs(10), gateway_store::recover_image_holds(&pool)).await, Ok(Ok(_))) {
                            tracing::warn!("image hold recovery incomplete");
                        }
                    }
                }
            }
        });
        bg_tasks.push(("image_hold_recovery", reaper));
        task_names.push("image_hold_recovery");

        // 1b. Protocol spec file hot-reload watcher (override & cloud CRAG spec).
        let spec_watcher = spawn_spec_hot_reload_watcher(
            cfg.project_root.clone(),
            spec_reload.clone(),
            Duration::from_secs(2),
            shutdown_tx.subscribe(),
        );
        bg_tasks.push(("spec_hot_reload_watcher", spec_watcher));
        task_names.push("spec_hot_reload_watcher");

        // 1c. Native 1.4 scheduler persistence flusher (1s interval + immediate admin-mutation wake, leader-only, ACK after DB commit).
        {
            let eng = Arc::clone(&engine);
            let sched_store = Arc::clone(&store.scheduler_store);
            let flusher_handover = handover.clone();
            let persistence_wake = eng.persistence_wake();
            let mut rx = shutdown_tx.subscribe();
            let handle = tokio::spawn(async move {
                let mut ticker = tokio::time::interval(Duration::from_secs(1));
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let mut ticks: u64 = 0;
                loop {
                    tokio::select! {
                        _ = rx.changed() => {
                            if *rx.borrow() {
                                break;
                            }
                        }
                        _ = persistence_wake.notified() => {
                            if *rx.borrow() {
                                break;
                            }
                            if is_active_leader(&eng, &flusher_handover) {
                                let _ = drain_and_persist_scheduler_state(
                                    &eng,
                                    Some(sched_store.as_ref()),
                                    "bg_flusher_wake",
                                ).await;
                            }
                        }
                        _ = ticker.tick() => {
                            if *rx.borrow() {
                                break;
                            }
                            ticks = ticks.wrapping_add(1);
                            if is_active_leader(&eng, &flusher_handover) {
                                let _ = drain_and_persist_scheduler_state(
                                    &eng,
                                    Some(sched_store.as_ref()),
                                    "bg_flusher",
                                ).await;
                                if ticks % 3600 == 0 {
                                    let cutoff = SystemTime::now()
                                        .duration_since(UNIX_EPOCH)
                                        .map(|d| d.as_millis() as u64)
                                        .unwrap_or(0)
                                        .saturating_sub(7 * 24 * 3_600 * 1_000);
                                    let _ = sched_store.prune_daily_session_creations(cutoff).await;
                                }
                            }
                        }
                    }
                }
            });
            bg_tasks.push(("scheduler_persistence_flusher", handle));
            task_names.push("scheduler_persistence_flusher");
        }

        // 1b'. Passive Anthropic unified quota snapshots → control-plane account book (#4016).
        //      Events are applied in arrival order; the book's per-window timestamp guard keeps
        //      late or out-of-order snapshots from replacing newer windows.
        {
            let sink = Arc::clone(&anthropic_quota_sink);
            let mut rx = shutdown_tx.subscribe();
            let handle = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = rx.changed() => {
                            if *rx.borrow() {
                                break;
                            }
                        }
                        maybe_ev = anthropic_quota_rx.recv() => {
                            let Some(ev) = maybe_ev else { break };
                            if let Some(apply) = sink.get() {
                                apply(ev);
                            }
                        }
                    }
                }
            });
            bg_tasks.push(("anthropic_quota_write_behind", handle));
            task_names.push("anthropic_quota_write_behind");
        }

        // 1b''. Passive real-time OpenAI Codex degradation observer → `openai-degraded` plugin.
        {
            let monitor_slot = Arc::clone(&codex_degraded_monitor);
            let mut rx = shutdown_tx.subscribe();
            let handle = tokio::spawn(async move {
                let mut e2_last_probe_at: HashMap<String, tokio::time::Instant> = HashMap::new();
                loop {
                    tokio::select! {
                        _ = rx.changed() => {
                            if *rx.borrow() {
                                break;
                            }
                        }
                        maybe_ev = codex_degraded_rx.recv() => {
                            let Some(ev) = maybe_ev else { break };
                            let Some(mon) = monitor_slot.get().cloned() else {
                                continue;
                            };
                            let input = vm2_monitors::openai_degraded::PassiveDegradationInput {
                                vm_id: ev.vm_id.clone(),
                                degraded: ev.observation.degraded,
                                model: ev.observation.model.clone(),
                                detail: ev.observation.detail.clone(),
                                signals: ev.observation.signals_json(),
                            };
                            match futures_util::FutureExt::catch_unwind(
                                std::panic::AssertUnwindSafe(mon.record_passive_observation(input)),
                            )
                            .await
                            {
                                Ok(Ok(Some(st_rec))) => {
                                    // E2 paired micro-probe: on the first passive degradation hit
                                    // of an unrestricted slot, fire one 88-tok audio probe within
                                    // seconds (rate-limited to once per 15m per slot).
                                    if ev.observation.degraded
                                        && !st_rec.restricted
                                        && st_rec.consecutive_degraded == 1
                                    {
                                        let now_inst = tokio::time::Instant::now();
                                        let should_probe = e2_last_probe_at
                                            .get(&st_rec.vm_id)
                                            .is_none_or(|prev| {
                                                now_inst.duration_since(*prev)
                                                    >= Duration::from_secs(900)
                                            });
                                        if should_probe {
                                            if e2_last_probe_at.len() >= 512 {
                                                e2_last_probe_at.retain(|_, t| {
                                                    now_inst.duration_since(*t)
                                                        < Duration::from_secs(3600)
                                                });
                                            }
                                            e2_last_probe_at.insert(st_rec.vm_id.clone(), now_inst);
                                            let mon_pair = Arc::clone(&mon);
                                            let pair_vm_id = st_rec.vm_id.clone();
                                            tokio::spawn(async move {
                                                if let Err(err) = mon_pair
                                                    .run_e2_paired_probe(&pair_vm_id)
                                                    .await
                                                {
                                                    if matches!(
                                                        err.code,
                                                        "plugin_disabled"
                                                            | "scheduled_probe_disabled"
                                                    ) {
                                                        tracing::debug!(
                                                            code = err.code,
                                                            "[plugin:openai-degraded] e2 paired probe skipped"
                                                        );
                                                    } else {
                                                        tracing::warn!(
                                                            code = err.code,
                                                            status = err.status,
                                                            "[plugin:openai-degraded] e2 paired probe failed"
                                                        );
                                                    }
                                                }
                                            });
                                        }
                                    }
                                }
                                Ok(Ok(None)) => {}
                                Ok(Err(e)) => {
                                    tracing::warn!(
                                        error = %e,
                                        "codex degraded passive observation failed"
                                    );
                                }
                                Err(_) => {
                                    tracing::error!(
                                        "codex degraded passive consumer caught panic; continuing"
                                    );
                                }
                            }
                        }
                    }
                }
            });
            bg_tasks.push(("codex_degraded_passive_consumer", handle));
            task_names.push("codex_degraded_passive_consumer");
        }

        // 1c. Async throttled PG write-behind for Codex runtime headers (`P1-1`).
        {
            let quota_engine = Arc::clone(&engine);
            let vm2_store_bg = codex_vm2_store.clone();
            let topo_wake_bg = topology_resync_wake.clone();
            let topo_trigger_bg = Arc::clone(&codex_runtime_topology_trigger);
            let list_cache_inv_bg = Arc::clone(&codex_runtime_list_cache_invalidator);
            let mut rx = shutdown_tx.subscribe();
            let handle = tokio::spawn(async move {
                let mut pending: HashMap<String, CodexRuntimePersistEvent> = HashMap::new();
                let mut last_topo_notify: Option<tokio::time::Instant> = None;
                let mut ticker = tokio::time::interval_at(
                    tokio::time::Instant::now() + CODEX_RUNTIME_FLUSH_INTERVAL,
                    CODEX_RUNTIME_FLUSH_INTERVAL,
                );
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tokio::select! {
                        _ = rx.changed() => {
                            if *rx.borrow() {
                                while let Ok(ev) = codex_runtime_rx.try_recv() {
                                    queue_codex_event(&quota_engine, &mut pending, ev);
                                }
                                flush_codex_runtime_batch(
                                    &quota_engine,
                                    &vm2_store_bg,
                                    &mut pending,
                                    topo_wake_bg.as_ref(),
                                    &topo_trigger_bg,
                                    &list_cache_inv_bg,
                                    &mut last_topo_notify,
                                ).await;
                                break;
                            }
                        }
                        maybe_ev = codex_runtime_rx.recv() => {
                            let Some(ev) = maybe_ev else {
                                flush_codex_runtime_batch(
                                    &quota_engine,
                                    &vm2_store_bg,
                                    &mut pending,
                                    topo_wake_bg.as_ref(),
                                    &topo_trigger_bg,
                                    &list_cache_inv_bg,
                                    &mut last_topo_notify,
                                ).await;
                                break;
                            };
                            let mut has_critical = ev.critical;
                            queue_codex_event(&quota_engine, &mut pending, ev);
                            while let Ok(more) = codex_runtime_rx.try_recv() {
                                has_critical |= more.critical;
                                queue_codex_event(&quota_engine, &mut pending, more);
                            }
                            if has_critical {
                                flush_codex_runtime_batch(
                                    &quota_engine,
                                    &vm2_store_bg,
                                    &mut pending,
                                    topo_wake_bg.as_ref(),
                                    &topo_trigger_bg,
                                    &list_cache_inv_bg,
                                    &mut last_topo_notify,
                                ).await;
                            }
                        }
                        _ = ticker.tick() => {
                            if !pending.is_empty() {
                                flush_codex_runtime_batch(
                                    &quota_engine,
                                    &vm2_store_bg,
                                    &mut pending,
                                    topo_wake_bg.as_ref(),
                                    &topo_trigger_bg,
                                    &list_cache_inv_bg,
                                    &mut last_topo_notify,
                                ).await;
                            }
                        }
                    }
                }
            });
            bg_tasks.push(("codex_runtime_write_behind", handle));
            task_names.push("codex_runtime_write_behind");
        }

        // 1d. Native 1.2/1.3/1.4 metadata & telemetry syncer (5s timer + immediate cache invalidation wake).
        {
            let metadata_wake = Arc::new(Notify::new());
            {
                let wake = Arc::clone(&metadata_wake);
                let topo_wake = topology_resync_wake.clone();
                let topology = rust_topology_controller
                    .as_ref()
                    .map(|c| Arc::downgrade(&c.inner));
                store.cache.register_listener(move |prefixes, _reason| {
                    if should_wake_metadata_sync(prefixes) {
                        if let Some(inner) = topology.as_ref().and_then(std::sync::Weak::upgrade)
                            && prefixes
                                .iter()
                                .any(|p| p.starts_with("entity:gemini") || p.starts_with("gemini"))
                        {
                            inner.gemini_host.lock().refresh = GeminiRefresh::Requested;
                        }
                        wake.notify_one();
                        if let Some(ref tw) = topo_wake {
                            tw.notify_one();
                        }
                    }
                });
            }
            let sched_store = Arc::clone(&store.scheduler_store);
            let catalog = Arc::clone(&price_catalog);
            let dialer = Arc::clone(&direct_dialer);
            let fleet = Arc::clone(&store.runtime_view);
            let eng = Arc::clone(&engine);
            let gap_store_sync = google_ai_plan_store.clone();
            let mut rx = shutdown_tx.subscribe();
            let handle = tokio::spawn(async move {
                let mut ticker = tokio::time::interval_at(
                    tokio::time::Instant::now() + Duration::from_secs(5),
                    Duration::from_secs(5),
                );
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let mut tick_count: u64 = 0;
                loop {
                    tokio::select! {
                        _ = rx.changed() => {
                            if *rx.borrow() {
                                break;
                            }
                        }
                        _ = metadata_wake.notified() => {
                            if *rx.borrow() {
                                break;
                            }
                            let _ = refresh_price_catalog_from_db(&sched_store, &catalog).await;
                            let _ = refresh_cluster_direct_links_from_db(&sched_store, &dialer).await;
                            if !runs_topology_controller && !eng.is_control_plane_bootstrapped() {
                                let _ = refresh_topology_from_db(&sched_store, fleet.as_ref(), &eng).await;
                            }
                            if let Some(ref gs) = gap_store_sync {
                                let _ = gs.refresh_slot_prefs_from_storage().await;
                                gs.sync_standalone_envs_to_scheduler(&eng);
                            }
                            if !runs_topology_controller {
                                let _ = sync_runtime_vm_telemetry(fleet.as_ref(), &eng);
                            }
                        }
                        _ = ticker.tick() => {
                            if *rx.borrow() {
                                break;
                            }
                            tick_count = tick_count.wrapping_add(1);
                            let _ = refresh_price_catalog_from_db(&sched_store, &catalog).await;
                            let _ = refresh_cluster_direct_links_from_db(&sched_store, &dialer).await;
                            if !runs_topology_controller && !eng.is_control_plane_bootstrapped() {
                                let _ = refresh_topology_from_db(&sched_store, fleet.as_ref(), &eng).await;
                            }
                            if let Some(ref gs) = gap_store_sync {
                                let _ = gs.refresh_slot_prefs_from_storage().await;
                                gs.sync_standalone_envs_to_scheduler(&eng);
                            }
                            if !runs_topology_controller {
                                let _ = sync_runtime_vm_telemetry(fleet.as_ref(), &eng);
                            }
                            #[cfg(all(target_os = "linux", target_env = "gnu"))]
                            if tick_count.is_multiple_of(12) {
                                drop(tokio::task::spawn_blocking(|| {
                                    // SAFETY: glibc `malloc_trim(0)` is thread-safe and returns
                                    // unused free heap pages to the OS without moving live allocations.
                                    unsafe {
                                        libc::malloc_trim(0);
                                    }
                                }));
                            }
                        }
                    }
                }
            });
            bg_tasks.push(("metadata_telemetry_syncer", handle));
            task_names.push("metadata_telemetry_syncer");
        }

        // 1e. Native 1.6 sideband observability flusher (500ms interval).
        {
            let obs = Arc::clone(&store.observability);
            let mut rx = shutdown_tx.subscribe();
            let handle = tokio::spawn(async move {
                let mut ticker = tokio::time::interval(Duration::from_millis(500));
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tokio::select! {
                        _ = rx.changed() => {
                            if *rx.borrow() {
                                break;
                            }
                        }
                        _ = ticker.tick() => {
                            if *rx.borrow() {
                                break;
                            }
                            match futures_util::FutureExt::catch_unwind(
                                std::panic::AssertUnwindSafe(obs.flush()),
                            )
                            .await
                            {
                                Ok(Ok(_)) => {}
                                Ok(Err(err)) => {
                                    warn!(error = %err, "observability_flusher flush failed");
                                }
                                Err(_) => {
                                    tracing::error!(
                                        "observability_flusher caught panic during flush; continuing"
                                    );
                                }
                            }
                        }
                    }
                }
            });
            bg_tasks.push(("observability_flusher", handle));
            task_names.push("observability_flusher");
        }

        // 2. PG18 `LISTEN vm2api_cache_invalidate` dedicated auto-reconnecting listener.
        //    When Redis Pub/Sub is configured, supervise it on-demand so healthy deployments
        //    do not hold an idle PG connection (set `VM2API_PG_NOTIFY_ALWAYS=1` to force always-on).
        if cfg.db_driver == DbBackend::Postgres {
            if let Some(ref db_url) = cfg.database_url {
                let redis_configured = cfg.redis_url.is_some();
                let always_on = pg_notify_always_enabled();
                let pg_listener =
                    if should_run_pg_notify_listener(redis_configured, true, always_on) {
                        spawn_pg_notify_listener(
                            db_url.clone(),
                            Arc::clone(&store.cache),
                            shutdown_tx.subscribe(),
                        )
                    } else {
                        debug!(
                            "Redis Pub/Sub configured; supervising pg_notify_listener on-demand"
                        );
                        spawn_on_demand_pg_notify_listener(
                            db_url.clone(),
                            Arc::clone(&store.cache),
                            shutdown_tx.subscribe(),
                        )
                    };
                bg_tasks.push(("pg_notify_listener", pg_listener));
                task_names.push("pg_notify_listener");
            }
        }

        // 3. Redis 8 Pub/Sub invalidation subscriber (cache Redis) + dual-slot reconnect supervisor.
        if let Some(ref redis_url) = cfg.redis_url {
            let redis_sub = spawn_redis_invalidation_subscriber(
                redis_url.clone(),
                Arc::clone(&store.cache),
                shutdown_tx.subscribe(),
            );
            bg_tasks.push(("redis_invalidation_subscriber", redis_sub));
            task_names.push("redis_invalidation_subscriber");
        }
        if store.cache.is_redis_configured() || store.cache.is_state_redis_configured() {
            let redis_sup =
                spawn_redis_reconnect_supervisor(Arc::clone(&store.cache), shutdown_tx.subscribe());
            bg_tasks.push(("redis_reconnect_supervisor", redis_sup));
            task_names.push("redis_reconnect_supervisor");
        }

        Ok(Self {
            store,
            dataplane,
            spec_registry,
            spec_reload,
            price_catalog,
            direct_dialer,
            agent_sessions,
            codex_per_slot_refresher,
            translation,
            engine,
            vm2_risk_engine,
            rust_topology_controller,
            topology_resync_wake,
            codex_runtime_topology_trigger,
            anthropic_quota_sink,
            codex_runtime_list_cache_invalidator,
            codex_degraded_monitor,
            shutdown_tx,
            bg_tasks,
            task_names,
        })
    }

    /// Synchronously ensure topology & `self.nodes` are populated before hydration
    /// (used prior to blue-green `SIGUSR2` standby promotion).
    pub async fn sync_topology_now(&self, reason: &str) -> Result<(), &'static str> {
        if let Some(ref controller) = self.rust_topology_controller {
            if !controller
                .sync_topology_with_policy(reason, GeminiFetchPolicy::Promotion)
                .await
            {
                return Err("standby topology sync failed before scheduler hydration");
            }
        } else if !self.engine.is_control_plane_bootstrapped()
            && !refresh_topology_from_db(
                &self.store.scheduler_store,
                self.store.runtime_view.as_ref(),
                &self.engine,
            )
            .await
            && !self.engine.is_control_plane_bootstrapped()
        {
            return Err("standby topology unavailable before scheduler hydration");
        }
        Ok(())
    }

    pub(crate) fn degraded_update_callback(&self) -> crate::cp_wire::plugins::DegradedUpdate {
        let engine = Arc::clone(&self.engine);
        let controller = self.rust_topology_controller.clone();
        Arc::new(move |record| {
            let node_key = CompactString::from(format!("codex_vm:{}", record.vm_id));
            let degraded = vm2_monitors::openai_degraded::needs_recovery(record);
            let restricted = record.restricted;
            let mut pushed = controller.as_ref().map(|ctrl| ctrl.inner.pushed.lock());
            if let Some(state) = &mut pushed {
                state.by_key.remove(node_key.as_str());
                state
                    .degraded_changes
                    .insert(node_key.clone(), (degraded, restricted));
            }
            engine.update_telemetry(TelemetryBatchRequest {
                source: TelemetrySource::Full,
                nodes: vec![NodeTelemetryUpdate {
                    node_key,
                    openai_degraded: Some(degraded),
                    openai_degraded_restricted: Some(restricted),
                    ..Default::default()
                }],
            });
        })
    }

    #[cfg(unix)]
    pub(crate) fn attach_gemini_panel(&self, plane: &crate::cp_wire::gemini::GeminiPlane) {
        if let Some(controller) = &self.rust_topology_controller
            && plane.host_client.socket_path() == resolve_gemini_host_socket_path()
        {
            let _ = controller
                .inner
                .gemini_panel
                .set(Arc::downgrade(&plane.panel));
        }
    }

    pub(crate) fn gemini_resync_callback(
        &self,
        wake: crate::cp_wire::slots::ResyncCallback,
    ) -> crate::cp_wire::slots::ResyncCallback {
        let controller = self.rust_topology_controller.clone();
        Arc::new(move |reason| {
            if let Some(controller) = &controller {
                controller.inner.gemini_host.lock().refresh = GeminiRefresh::Requested;
            }
            wake(reason);
        })
    }

    /// Trigger an immediate `vm2-schedcfg` topology + full telemetry resync (no-op in `node` mode).
    pub fn notify_topology_resync(&self) {
        if let Some(ref wake) = self.topology_resync_wake {
            wake.notify_one();
        }
    }

    /// Attach live control-plane telemetry sources (`WorkerHealthCache`, `KernelFaults`,
    /// `HostMemoryPressure`, `ClusterManager`) so the 238 node gate in `RustTopologyController`
    /// reads real kernel health, faults, data path, and host memory pressure.
    pub fn attach_live_sources(&self, live: Arc<LiveSources>) {
        if let Some(ref controller) = self.rust_topology_controller {
            controller.attach_live_sources(live);
        }
    }

    /// Borrow the process-wide `Vm2RiskEngine` (shared 16-lane `RiskWriter` + `RiskIndex`).
    pub fn vm2_risk_engine(&self) -> Arc<Vm2RiskEngine> {
        Arc::clone(&self.vm2_risk_engine)
    }

    /// Borrow the topology-resync wake channel so control-plane mutations immediately trigger
    /// an in-process `vm2-schedcfg` reload without polling lag.
    pub fn topology_resync_wake(&self) -> Option<Arc<Notify>> {
        self.topology_resync_wake.clone()
    }

    /// Attach the control-plane topology trigger callback so `codex_runtime_write_behind`
    /// can fire throttled `codex_slot_runtime` cache invalidation + topology resync (`P1-1`).
    pub fn attach_codex_runtime_topology_trigger(&self, trigger: CodexRuntimeTopologyTrigger) {
        let _ = self.codex_runtime_topology_trigger.set(trigger);
    }

    /// Attach the control-plane consumer of passive Anthropic quota snapshots (#4016).
    pub fn attach_anthropic_quota_sink(&self, sink: AnthropicQuotaSink) {
        let _ = self.anthropic_quota_sink.set(sink);
    }

    /// Attach the `openai-degraded` plugin monitor to receive passive real-time Codex
    /// degradation observations from upstream responses.
    pub fn attach_codex_degraded_monitor(
        &self,
        monitor: Arc<vm2_monitors::openai_degraded::OpenAiDegradedMonitor>,
    ) {
        let _ = self.codex_degraded_monitor.set(monitor);
    }

    /// Attach the panel `slots.list_cache` invalidator invoked whenever Codex write-behind
    /// persists `codex_slot_runtime` updates (including within the topology resync throttle).
    pub fn attach_codex_runtime_list_cache_invalidator(
        &self,
        invalidator: CodexRuntimeListCacheInvalidator,
    ) {
        let _ = self.codex_runtime_list_cache_invalidator.set(invalidator);
    }

    /// Manually flush scheduler persistence deltas and sideband observability buffers immediately.
    pub async fn flush_scheduler_and_observability(&self) -> usize {
        let _ = self.store.observability.flush().await;
        drain_and_persist_scheduler_state(
            &self.engine,
            Some(self.store.scheduler_store.as_ref()),
            "manual_flush",
        )
        .await
    }

    pub fn background_task_names(&self) -> Vec<&'static str> {
        self.task_names.clone()
    }

    /// Immediately signal cancellation, close store watchers, and abort supervised background tasks.
    pub fn stop_background_jobs(&mut self) {
        let _ = self.shutdown_tx.send(true);
        self.vm2_risk_engine.shutdown();
        self.store.close_background_watchers();
        for (_, handle) in std::mem::take(&mut self.bg_tasks) {
            handle.abort();
        }
    }

    /// Gracefully signal and stop all supervised background tasks and store watchers,
    /// awaiting clean task exit up to `timeout` before aborting any stragglers.
    pub async fn stop_background_jobs_graceful(&mut self, timeout: Duration) {
        let _ = self.shutdown_tx.send(true);
        self.store.close_background_watchers();

        let mut tasks = std::mem::take(&mut self.bg_tasks);
        // Runs next to the other tasks, so a slow write does not use up their time.
        let risk = Arc::clone(&self.vm2_risk_engine);
        tasks.push((
            "jev_usage_writer",
            tokio::spawn(async move { risk.shutdown_graceful(timeout).await }),
        ));
        let deadline = tokio::time::Instant::now() + timeout;
        for (name, mut handle) in tasks {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                warn!(
                    task = name,
                    "background task exceeded stop timeout; aborting"
                );
                handle.abort();
                continue;
            }
            match tokio::time::timeout(left, &mut handle).await {
                Ok(Ok(())) => info!(task = name, "background task stopped cleanly"),
                Ok(Err(e)) => warn!(task = name, error = %e, "background task join error"),
                Err(_) => {
                    warn!(task = name, "background task timed out on stop; aborting");
                    handle.abort();
                }
            }
        }
    }
}

const PG_NOTIFY_ALWAYS_ENV: &str = "VM2API_PG_NOTIFY_ALWAYS";
const PG_NOTIFY_SUPERVISOR_POLL_INTERVAL: Duration = Duration::from_secs(1);
const PG_NOTIFY_REDIS_RECOVERY_TICKS: u8 = 2;
const PG_NOTIFY_CHILD_STOP_TIMEOUT: Duration = Duration::from_secs(3);

fn parse_env_bool(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn pg_notify_always_enabled() -> bool {
    std::env::var(PG_NOTIFY_ALWAYS_ENV)
        .ok()
        .is_some_and(|v| parse_env_bool(&v))
}

fn should_run_pg_notify_listener(redis_configured: bool, has_redis: bool, always_on: bool) -> bool {
    always_on || !redis_configured || !has_redis
}

async fn stop_child_pg_notify_listener(
    child_tx: watch::Sender<bool>,
    mut handle: tokio::task::JoinHandle<()>,
    timeout: Duration,
) {
    let _ = child_tx.send(true);
    if tokio::time::timeout(timeout, &mut handle).await.is_err() {
        warn!("on-demand pg_notify_listener exceeded stop timeout; aborting");
        handle.abort();
    }
}

async fn run_on_demand_pg_notify_supervisor<H, S, F>(
    poll_interval: Duration,
    recovery_ticks: u8,
    stop_timeout: Duration,
    mut shutdown: watch::Receiver<bool>,
    has_redis: H,
    mut spawn_child: S,
    mut on_fallback_activated: F,
) where
    H: Fn() -> bool,
    S: FnMut(watch::Receiver<bool>) -> tokio::task::JoinHandle<()>,
    F: FnMut(),
{
    let required_recovery = recovery_ticks.max(1);
    let mut ticker = tokio::time::interval(poll_interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticker.tick().await; // consume immediate first tick so initial check runs once at t=0

    let mut active_child: Option<(watch::Sender<bool>, tokio::task::JoinHandle<()>)> = None;
    let mut healthy_streak: u8 = 0;
    let mut ever_saw_redis_healthy = false;

    loop {
        if *shutdown.borrow() {
            break;
        }

        let want_listener = should_run_pg_notify_listener(true, has_redis(), false);
        if want_listener {
            healthy_streak = 0;
            if active_child
                .as_ref()
                .is_some_and(|(_, handle)| handle.is_finished())
            {
                let _ = active_child.take();
            }
            if active_child.is_none() {
                let (child_tx, child_rx) = watch::channel(false);
                info!("starting on-demand pg_notify_listener while Redis is unavailable");
                let handle = spawn_child(child_rx);
                active_child = Some((child_tx, handle));
                if ever_saw_redis_healthy {
                    on_fallback_activated();
                }
            }
        } else {
            ever_saw_redis_healthy = true;
            healthy_streak = healthy_streak.saturating_add(1);
            if healthy_streak >= required_recovery {
                if let Some((child_tx, handle)) = active_child.take() {
                    info!("stopping on-demand pg_notify_listener after Redis recovered");
                    stop_child_pg_notify_listener(child_tx, handle, stop_timeout).await;
                }
            }
        }

        tokio::select! {
            res = shutdown.changed() => {
                if res.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            _ = ticker.tick() => {}
        }
    }

    if let Some((child_tx, handle)) = active_child.take() {
        stop_child_pg_notify_listener(child_tx, handle, stop_timeout).await;
    }
}

fn spawn_on_demand_pg_notify_listener(
    db_url: String,
    cache: Arc<GatewayCache>,
    shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let health_cache = Arc::clone(&cache);
        let spawn_cache = Arc::clone(&cache);
        let invalidate_cache = Arc::clone(&cache);
        run_on_demand_pg_notify_supervisor(
            PG_NOTIFY_SUPERVISOR_POLL_INTERVAL,
            PG_NOTIFY_REDIS_RECOVERY_TICKS,
            PG_NOTIFY_CHILD_STOP_TIMEOUT,
            shutdown,
            move || health_cache.has_redis(),
            move |child_rx| {
                spawn_pg_notify_listener(db_url.clone(), Arc::clone(&spawn_cache), child_rx)
            },
            move || {
                invalidate_cache.invalidate_all_after_reconnect("pg_notify_fallback_activated");
            },
        )
        .await;
    })
}

/// Whether this process may write scheduler state to PostgreSQL: the engine must not be in Standby and,
/// when a blue-green handover coordinator exists, it must be the Leader. Both must hold: the engine role
/// is what a Standby start / SIGUSR1 demotion sets, the handover role is what the flock decides.
fn is_active_leader(eng: &SchedulerEngine, coord: &Option<Arc<HandoverCoordinator>>) -> bool {
    eng.role() != Role::Standby
        && coord
            .as_ref()
            .is_none_or(|h| h.role() == GatewayRole::Leader)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cluster_link_state_takes_precedence_over_a_stored_direct_target() {
        use vm2_cluster::manager::{ClusterManager, ManagerConfig, NoHooks};

        let cluster = ClusterManager::new(
            vm2_cluster::repo::MemoryRepo::new(),
            ManagerConfig {
                socket_dir: PathBuf::new(),
                public_ip: String::new(),
            },
            Arc::new(NoHooks),
        );
        let vm = serde_json::json!({"id": "vm-1", "node_id": "remote"});
        let dialer = ClusterDirectDialer::new();
        let registered = HashSet::from(["remote".to_owned()]);
        let path = |cluster| {
            RustTopologyController::data_path_for(&vm, cluster, Some(&dialer), &registered)
        };
        assert_eq!(
            RustTopologyController::data_path_for(&vm, None, None, &registered),
            DataPath::Offline
        );
        assert_eq!(path(None), DataPath::Ssh);
        dialer.upsert_link(ClusterDirectLinkConfig {
            node_id: "remote".into(),
            address: "127.0.0.1".into(),
            port: 7790,
            token: "t".repeat(32),
            cert_sha256: "a".repeat(64),
        });
        assert_eq!(path(None), DataPath::Direct);
        assert_eq!(path(Some(cluster.as_ref())), DataPath::Offline);
    }

    #[test]
    fn gemini_host_list_failure_is_bounded_and_never_extends_freshness() {
        let mut inventory = GeminiHostInventory::default();
        let start = tokio::time::Instant::now();
        assert!(inventory.resolve(None, start).is_none());
        let list = br#"{"environments":[{"id":"slot-a"}],"payload_mode":"crag_subscription"}"#;
        inventory.resolve(parse_gemini_host_list(list).ok(), start);
        let before_expiry = start + GEMINI_HOST_LIST_MAX_AGE - Duration::from_millis(1);
        let cached = inventory.resolve(None, before_expiry).unwrap();
        assert_eq!(cached.environments[0]["id"], "slot-a");
        assert!(cached.payload_mode_subscription);
        let expiry = start + GEMINI_HOST_LIST_MAX_AGE;
        assert!(inventory.resolve(None, expiry).is_none());
        let later = expiry + Duration::from_secs(1);
        assert!(inventory.resolve(None, later).is_none());
        let recovered = inventory
            .resolve(parse_gemini_host_list(list).ok(), later)
            .unwrap();
        assert_eq!(recovered.environments.len(), 1);
    }

    #[test]
    fn gemini_host_list_distinguishes_invalid_and_authoritative_empty() {
        let mut inventory = GeminiHostInventory::default();
        let now = tokio::time::Instant::now();
        let list = br#"{"environments":[{"id":"slot-a"}]}"#;
        inventory.resolve(parse_gemini_host_list(list).ok(), now);
        for invalid in [
            "{",
            "{}",
            r#"{"environments":null}"#,
            r#"{"environments":[{}]}"#,
            r#"{"environments":[{"id":"slot-b"},{"id":"?"}]}"#,
        ] {
            let view = inventory
                .resolve(parse_gemini_host_list(invalid.as_bytes()).ok(), now)
                .unwrap();
            assert_eq!(view.environments[0]["id"], "slot-a");
        }
        let empty = parse_gemini_host_list(br#"{"environments":[]}"#);
        let cleared = inventory.resolve(empty.ok(), now).unwrap();
        assert!(cleared.environments.is_empty());
        let cached = inventory.resolve(None, now).unwrap();
        assert!(cached.environments.is_empty());
    }

    /// The write-behind's clock in these tests: after every sample time they use.
    const WRITER_NOW: u64 = 2_000_000_000_000;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    async fn wait_for_count(counter: &AtomicUsize, target: usize, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        while counter.load(Ordering::SeqCst) != target {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for counter {} -> {}",
                counter.load(Ordering::SeqCst),
                target
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[test]
    fn day_key_follows_reset_timezone_across_local_and_utc_midnight() {
        // 2026-12-17T16:00:00Z is 2026-12-18 00:00 in Asia/Shanghai.
        const LOCAL_MIDNIGHT: u64 = 1_797_523_200_000;
        const UTC_MIDNIGHT: u64 = LOCAL_MIDNIGHT + 8 * 3_600_000;
        let cases = [
            (LOCAL_MIDNIGHT - 1_000, "2026-12-17", "2026-12-17"),
            (LOCAL_MIDNIGHT, "2026-12-18", "2026-12-17"),
            // 02:00 local: Node already writes 2026-12-18; UTC is still the day before.
            (LOCAL_MIDNIGHT + 2 * 3_600_000, "2026-12-18", "2026-12-17"),
            (UTC_MIDNIGHT - 1_000, "2026-12-18", "2026-12-17"),
            (UTC_MIDNIGHT, "2026-12-18", "2026-12-18"),
        ];
        for (now, local, utc) in cases {
            assert_eq!(resolve_day_key_in_tz(now, "Asia/Shanghai"), local, "{now}");
            assert_eq!(
                resolve_day_key_in_tz(now, " Asia/Shanghai "),
                local,
                "{now}"
            );
            assert_eq!(resolve_day_key_in_tz(now, "UTC"), utc, "{now}");
            assert_eq!(resolve_day_key_in_tz(now, ""), utc, "{now}");
        }
    }

    #[test]
    fn pg_notify_policy_and_env_bool() {
        assert!(should_run_pg_notify_listener(false, false, false));
        assert!(should_run_pg_notify_listener(false, true, false));
        assert!(!should_run_pg_notify_listener(true, true, false));
        assert!(should_run_pg_notify_listener(true, false, false));
        assert!(should_run_pg_notify_listener(true, true, true));

        for truthy in ["1", "true", "TRUE", " yes ", "On"] {
            assert!(parse_env_bool(truthy), "expected truthy for {truthy:?}");
        }
        for falsy in ["", "0", "false", "no", "off", "2"] {
            assert!(!parse_env_bool(falsy), "expected falsy for {falsy:?}");
        }
    }

    #[tokio::test]
    async fn on_demand_pg_notify_stays_idle_when_redis_healthy_and_falls_back_on_outage() {
        let redis_ok = Arc::new(AtomicBool::new(true));
        let spawns = Arc::new(AtomicUsize::new(0));
        let active = Arc::new(AtomicUsize::new(0));
        let stops = Arc::new(AtomicUsize::new(0));
        let invalidations = Arc::new(AtomicUsize::new(0));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let r_flag = Arc::clone(&redis_ok);
        let sp = Arc::clone(&spawns);
        let ac = Arc::clone(&active);
        let st = Arc::clone(&stops);
        let inv = Arc::clone(&invalidations);

        let sup = tokio::spawn(run_on_demand_pg_notify_supervisor(
            Duration::from_millis(15),
            2,
            Duration::from_millis(200),
            shutdown_rx,
            move || r_flag.load(Ordering::SeqCst),
            move |mut child_rx| {
                sp.fetch_add(1, Ordering::SeqCst);
                ac.fetch_add(1, Ordering::SeqCst);
                let ac_done = Arc::clone(&ac);
                let st_done = Arc::clone(&st);
                tokio::spawn(async move {
                    while !*child_rx.borrow() {
                        if child_rx.changed().await.is_err() {
                            break;
                        }
                    }
                    ac_done.fetch_sub(1, Ordering::SeqCst);
                    st_done.fetch_add(1, Ordering::SeqCst);
                })
            },
            move || {
                inv.fetch_add(1, Ordering::SeqCst);
            },
        ));

        // Healthy Redis: zero idle PG listener connections spawned.
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(spawns.load(Ordering::SeqCst), 0);
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert_eq!(invalidations.load(Ordering::SeqCst), 0);

        // Redis outage / circuit open: activates fallback listener & flushes L1 once.
        redis_ok.store(false, Ordering::SeqCst);
        wait_for_count(&spawns, 1, Duration::from_secs(1)).await;
        wait_for_count(&active, 1, Duration::from_secs(1)).await;
        assert_eq!(invalidations.load(Ordering::SeqCst), 1);

        // Redis recovers for 2 consecutive ticks: tears down child listener cleanly.
        redis_ok.store(true, Ordering::SeqCst);
        wait_for_count(&stops, 1, Duration::from_secs(1)).await;
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert_eq!(spawns.load(Ordering::SeqCst), 1);

        // Second outage + outer shutdown tears down running child cleanly.
        redis_ok.store(false, Ordering::SeqCst);
        wait_for_count(&spawns, 2, Duration::from_secs(1)).await;
        wait_for_count(&invalidations, 2, Duration::from_secs(1)).await;
        let _ = shutdown_tx.send(true);
        sup.await.expect("supervisor task should exit cleanly");
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert_eq!(stops.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn on_demand_pg_notify_starts_immediately_when_redis_unavailable_at_boot() {
        let spawns = Arc::new(AtomicUsize::new(0));
        let active = Arc::new(AtomicUsize::new(0));
        let invalidations = Arc::new(AtomicUsize::new(0));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let sp = Arc::clone(&spawns);
        let ac = Arc::clone(&active);
        let inv = Arc::clone(&invalidations);

        let sup = tokio::spawn(run_on_demand_pg_notify_supervisor(
            Duration::from_millis(200),
            2,
            Duration::from_millis(200),
            shutdown_rx,
            || false,
            move |mut child_rx| {
                sp.fetch_add(1, Ordering::SeqCst);
                ac.fetch_add(1, Ordering::SeqCst);
                let ac_done = Arc::clone(&ac);
                tokio::spawn(async move {
                    while !*child_rx.borrow() {
                        if child_rx.changed().await.is_err() {
                            break;
                        }
                    }
                    ac_done.fetch_sub(1, Ordering::SeqCst);
                })
            },
            move || {
                inv.fetch_add(1, Ordering::SeqCst);
            },
        ));

        wait_for_count(&spawns, 1, Duration::from_millis(150)).await;
        assert_eq!(active.load(Ordering::SeqCst), 1);
        assert_eq!(invalidations.load(Ordering::SeqCst), 0);

        let _ = shutdown_tx.send(true);
        sup.await.expect("supervisor task should exit cleanly");
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }

    struct StubFleet {
        vms: Vec<Arc<gateway_store::VmRuntimeRecord>>,
        endpoints: Vec<Arc<gateway_store::ApiEndpointRecord>>,
    }

    impl FleetSnapshotStore for StubFleet {
        fn routing(&self) -> Arc<gateway_store::RoutingSnapshot> {
            Arc::new(gateway_store::RoutingSnapshot::default())
        }

        fn get_vm(&self, vm_id: &str) -> Option<Arc<gateway_store::VmRuntimeRecord>> {
            self.vms.iter().find(|v| v.vm_id.as_str() == vm_id).cloned()
        }

        fn list_vms(&self) -> Vec<Arc<gateway_store::VmRuntimeRecord>> {
            self.vms.clone()
        }

        fn get_api_endpoint(&self, id: &str) -> Option<Arc<gateway_store::ApiEndpointRecord>> {
            self.endpoints.iter().find(|e| e.id.as_str() == id).cloned()
        }

        fn list_api_endpoints(&self) -> Vec<Arc<gateway_store::ApiEndpointRecord>> {
            self.endpoints.clone()
        }

        fn read_token_cached(&self, _path: &Path) -> Result<Arc<str>, StoreError> {
            Err(StoreError::Config("unused in stub".to_string()))
        }
    }

    #[tokio::test]
    async fn db_topology_hydration_wires_telemetry_acquire_stats_and_control_plane_takeover() {
        use compact_str::CompactString;
        use gateway_store::{StoreDatabase, build_pg_pool};
        use scheduler_proto::{
            AcquireRequest, ApiKeyScope, BackendNodeConfig, BootstrapRequest, ConfigSnapshot,
            MainPoolKind, MemberRole, ModelFamily, NodeCapacityConfig, NodeKey, NodeType,
            PoolConfig, PoolId, PoolMemberConfig, Provider, ProviderScope, ReleaseOutcome,
            ReleaseRequest, SystemPromptMode, WeightTierMode,
        };

        assert!(should_wake_metadata_sync(&["sched:rev".to_string()]));
        assert!(should_wake_metadata_sync(&[
            "entity:api_endpoints:ep1".to_string()
        ]));
        assert!(should_wake_metadata_sync(
            &["entity:proxies:p1".to_string()]
        ));
        assert!(should_wake_metadata_sync(&[
            "entity:accounts:a1".to_string()
        ]));
        assert!(should_wake_metadata_sync(&["entity:vms:vm1".to_string()]));

        let engine = Arc::new(SchedulerEngine::new(
            scheduler_core::EngineOptions::default(),
        ));
        let vm_node_key = NodeKey::from("claude_vm:vm-wire-1");
        let fleet = StubFleet {
            vms: vec![Arc::new(gateway_store::VmRuntimeRecord {
                vm_id: CompactString::const_new("vm-wire-1"),
                node_key: vm_node_key.clone(),
                status: CompactString::const_new("running"),
                dataplane: CompactString::const_new("crag"),
                proxy_ready: true,
                schedulable: true,
                plan_tier: Some(CompactString::const_new("max")),
                ..Default::default()
            })],
            endpoints: Vec::new(),
        };

        let mut pg_schema_cleanup: Option<(String, String)> = None;
        let sched_store = if let Some(base_pg) = gateway_store::test_pg_url() {
            let schema = format!(
                "t_wire_topo_{}_{}",
                std::process::id(),
                uuid::Uuid::new_v4().simple()
            );
            let admin = build_pg_pool(&base_pg, 2).expect("admin pg pool");
            let c = admin.get().await.expect("connect admin pg");
            c.batch_execute(&format!(
                "CREATE SCHEMA \"{schema}\";
                 SET search_path TO \"{schema}\";
                 CREATE TABLE scheduler_pools (
                   id TEXT PRIMARY KEY, slug TEXT NOT NULL, name TEXT NOT NULL,
                   enabled INTEGER NOT NULL DEFAULT 1, exclusive_members INTEGER NOT NULL DEFAULT 0,
                   provider_scope TEXT NOT NULL DEFAULT 'mixed', plan_tags_json TEXT NOT NULL DEFAULT '[]',
                   pool_role TEXT NOT NULL DEFAULT 'standard', sort_order INTEGER NOT NULL DEFAULT 0,
                   fallback_pool_id TEXT, allow_cross_prompt_fallback INTEGER NOT NULL DEFAULT 0,
                   intra_tier_strategy TEXT NOT NULL DEFAULT 'balanced',
                   session_queue_max INTEGER NOT NULL DEFAULT 16, session_queue_timeout_ms INTEGER NOT NULL DEFAULT 60000,
                   queue_wait_ms INTEGER NOT NULL DEFAULT 15000, queue_max INTEGER NOT NULL DEFAULT 50,
                   machine_sticky_enabled INTEGER NOT NULL DEFAULT 1, machine_ttl_seconds INTEGER NOT NULL DEFAULT 604800,
                   session_sticky_enabled INTEGER NOT NULL DEFAULT 1, session_ttl_seconds INTEGER NOT NULL DEFAULT 86400,
                   session_busy_wait_ms INTEGER NOT NULL DEFAULT 0, session_overflow_policy TEXT NOT NULL DEFAULT 'spill_immediately',
                   system_prompt_mode TEXT NOT NULL DEFAULT 'inherit_global', system_prompt_preset TEXT NOT NULL DEFAULT 'official_full',
                   system_prompt_text TEXT NOT NULL DEFAULT '', client_system_policy TEXT NOT NULL DEFAULT 'prepend_pool',
                   jev_profile TEXT NOT NULL DEFAULT 'inherit_global', required_runtime_capabilities_json TEXT NOT NULL DEFAULT '[]'
                 );
                 CREATE TABLE scheduler_pool_members (
                   pool_id TEXT NOT NULL, node_type TEXT NOT NULL, node_id TEXT NOT NULL,
                   enabled INTEGER NOT NULL DEFAULT 1, member_role TEXT NOT NULL DEFAULT 'active',
                   weight_tier_override INTEGER, sub_weight_override INTEGER, member_order INTEGER NOT NULL DEFAULT 0
                 );
                 CREATE TABLE proxies (id TEXT PRIMARY KEY, enabled INTEGER DEFAULT 1, status TEXT, deleted_at TEXT);
                 INSERT INTO scheduler_pools (id, slug, name, provider_scope, system_prompt_mode)
                 VALUES ('pool_pg_direct', 'pool-pg-direct', 'PG Direct Pool', 'anthropic', 'inherit_global');
                 INSERT INTO scheduler_pool_members (pool_id, node_type, node_id, enabled, member_role, member_order)
                 VALUES ('pool_pg_direct', 'claude_vm', 'vm-wire-1', 1, 'active', 0);"
            ))
            .await
            .expect("seed wiring topology schema");
            drop(c);
            drop(admin);
            let sep = if base_pg.contains('?') { '&' } else { '?' };
            let url = format!("{base_pg}{sep}options=-csearch_path%3D{schema}");
            pg_schema_cleanup = Some((base_pg, schema));
            let pool = build_pg_pool(&url, 2).expect("isolated pg pool");
            SchedulerPersistenceStore::new(StoreDatabase::Postgres(pool))
        } else {
            let dead_pool = build_pg_pool(
                "postgresql://vm2api:pw@127.0.0.1:1/vm2api?sslmode=disable",
                2,
            )
            .expect("lazy dead pool");
            SchedulerPersistenceStore::new(StoreDatabase::Postgres(dead_pool))
        };

        let hydrated_from_db = refresh_topology_from_db(&sched_store, &fleet, &engine).await;
        if pg_schema_cleanup.is_some() {
            assert!(hydrated_from_db, "live PG topology must hydrate directly");
        } else {
            assert!(!hydrated_from_db);
            assert!(engine.hydrate_topology_from_db(ConfigSnapshot {
                config_version: 0,
                pools: vec![PoolConfig {
                    id: PoolId::from("pool_pg_direct"),
                    slug: CompactString::const_new("pool-pg-direct"),
                    name: CompactString::const_new("PG Direct Pool"),
                    provider_scope: ProviderScope::Anthropic,
                    main_pool: Some(MainPoolKind::Anthropic),
                    system_prompt_mode: SystemPromptMode::InheritGlobal,
                    members: vec![PoolMemberConfig {
                        node_key: vm_node_key.clone(),
                        node_type: NodeType::ClaudeVm,
                        node_id: CompactString::const_new("vm-wire-1"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 0,
                    }],
                    ..Default::default()
                }],
                nodes: vec![BackendNodeConfig {
                    node_key: vm_node_key.clone(),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm-wire-1"),
                    provider: Provider::Anthropic,
                    protocol: Some(CompactString::const_new("anthropic")),
                    owner_id: Some(CompactString::const_new("__platform__")),
                    plan_tier: Some(CompactString::const_new("max")),
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 5,
                    auto_weight_tier: None,
                    sub_weight: 10,
                    supported_models: Vec::new(),
                    capacity: NodeCapacityConfig::default(),
                    enabled: true,
                    temp_unschedulable_until_ms: None,
                    temp_unschedulable_reason: None,
                    quota_override: None,
                    model_allowlist: Vec::new(),
                    active_hours_window: None,
                    account_session_key: None,
                    has_spendable_credits: None,
                    codex_credits_expires_at_ms: None,
                    codex_credits_balance: None,
                    codex_trust_theta: None,
                    codex_plan_kappa: None,
                }],
                ..Default::default()
            }));
        }

        // sync_runtime_vm_telemetry sees is_control_plane_bootstrapped() == false and marks VM schedulable!
        assert!(!engine.is_control_plane_bootstrapped());
        assert_eq!(sync_runtime_vm_telemetry(&fleet, &engine), 1);

        let stats_before = GatewayStatsCollector {
            engine: Arc::clone(&engine),
            handover: Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
            store: None,
            worker_threads: 1,
            background_tasks: Arc::new(Vec::new()),
        };
        assert!(!stats_before.snapshot().control_plane_bootstrapped);

        let acq = engine
            .acquire(AcquireRequest {
                request_id: CompactString::const_new("req-wire-1"),
                attempt_no: 1,
                controller_epoch: CompactString::const_new("ep"),
                min_config_version: 0,
                origin_pool_id: PoolId::from("pool_pg_direct"),
                jev_downgrade_pool_id: None,
                api_key_scope: ApiKeyScope {
                    api_key_id: CompactString::const_new("ak_test"),
                    allowed_pool_ids: vec![PoolId::from("pool_pg_direct")],
                    ..Default::default()
                },
                model: CompactString::const_new("claude-sonnet-4-6"),
                model_family: ModelFamily::Claude,
                protocol: CompactString::const_new("anthropic"),
                machine_id: None,
                session_id: CompactString::const_new("sess-w1"),
                raw_session_id: None,
                legacy_session_id: None,
                session_id_source: None,
                parent_session_id: None,
                is_ephemeral_probe: false,
                no_queue: true,
                is_admin_diagnostic: false,
                pin_node_key: None,
                exclude_nodes: Vec::new(),
                keep_pin_on_model_gate: false,
                model_gated_node_keys: Vec::new(),
                skip_session_gate: false,
                session_affinity_first: true,
                continuing_node_keys: Vec::new(),
                quota_group: None,
                is_large_cold: false,
                estimated_uncached_tokens: None,
                is_fable_model: false,
                model_group: None,
                bypass_model_group_quota: false,
                ..Default::default()
            })
            .await
            .expect("acquire must succeed after DB hydration + telemetry sync");
        assert_eq!(acq.selected_node.node_key, vm_node_key);
        let _ = engine.release(ReleaseRequest {
            lease_id: acq.lease_id,
            outcome: ReleaseOutcome::Ok,
            http_status: None,
            error_class: None,
            error_signature: None,
            error_message: None,
            retry_after_sec: None,
            ttft_ms: None,
            tokens_used: None,
            quota_headers: None,
            cooldown_scope: None,
            exit_id: None,
            ..Default::default()
        });

        // Simulate a pushed bootstrap -> control_plane_bootstrapped = true and refresh_topology_from_db becomes no-op.
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-node"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot::default(),
            ..Default::default()
        });
        assert!(engine.is_control_plane_bootstrapped());
        assert!(stats_before.snapshot().control_plane_bootstrapped);
        assert!(
            !refresh_topology_from_db(&sched_store, &fleet, &engine).await,
            "refresh_topology_from_db must no-op after control-plane bootstrap"
        );

        drop(sched_store);
        if let Some((base_pg, schema)) = pg_schema_cleanup {
            if let Ok(admin) = build_pg_pool(&base_pg, 2) {
                if let Ok(c) = admin.get().await {
                    let _ = c
                        .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
                        .await;
                }
            }
        }
    }

    /// #4496: a WebSocket turn's stale handshake reading followed by its in-stream
    /// `codex.rate_limits` frames must leave the `codex_slot_runtime` row on the frame reading,
    /// keep window fields the partial frame lacks, and refresh `usage_updated_at`.
    #[test]
    fn codex_slot_runtime_row_takes_in_stream_frame_reading_over_stale_headers() {
        use gateway_upstream::codex_rate_limits::parse_codex_rate_limit_frame;
        use gateway_upstream::quota_headers::extract_codex_runtime_persist_event;
        use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};

        let t0 = 1_900_000_000_000u64;
        let mut stale = HeaderMap::new();
        for (k, v) in [
            ("x-codex-secondary-used-percent", "90"),
            ("x-codex-secondary-window-minutes", "300"),
            ("x-codex-primary-used-percent", "100"),
            ("x-codex-primary-window-minutes", "10080"),
        ] {
            stale.insert(HeaderName::from_static(k), HeaderValue::from_static(v));
        }
        let header_ev = extract_codex_runtime_persist_event(
            &scheduler_proto::CodexGrant::default(),
            "vm-ws",
            StatusCode::OK,
            &stale,
            None,
            t0,
        )
        .unwrap();
        // The tap reports the merged turn reading after each frame.
        let mut turn = parse_codex_rate_limit_frame(
            None,
            r#"{"type":"codex.rate_limits","rate_limits":{"primary":{"used_percent":41,"window_minutes":10080,"reset_at":1900600000},"secondary":{"used_percent":20,"window_minutes":300,"reset_at":1900018000}}}"#,
        )
        .unwrap();
        let frame_ev_1 = extract_codex_runtime_persist_event(
            &scheduler_proto::CodexGrant::default(),
            "vm-ws",
            StatusCode::OK,
            &turn.to_headers(),
            None,
            t0 + 100,
        )
        .unwrap();
        turn.merge(
            parse_codex_rate_limit_frame(
                None,
                r#"{"type":"codex.rate_limits","rate_limits":{"secondary":{"used_percent":22}}}"#,
            )
            .unwrap(),
        );
        let frame_ev_2 = extract_codex_runtime_persist_event(
            &scheduler_proto::CodexGrant::default(),
            "vm-ws",
            StatusCode::OK,
            &turn.to_headers(),
            None,
            t0 + 200,
        )
        .unwrap();

        // Same write-behind batch: events merge in arrival order before the row is written.
        let mut pending = header_ev;
        merge_codex_runtime_event(&mut pending, frame_ev_1);
        merge_codex_runtime_event(&mut pending, frame_ev_2);
        let existing = vm2_store::repos::codex_slot_runtime::CodexSlotRuntimeRecord {
            vm_id: "vm-ws".into(),
            used_5h_pct: Some(90.0),
            used_7d_pct: Some(100.0),
            refresh_error: Some("oauth_revoked".into()),
            refresh_error_at: Some("2026-12-18T07:23:41.000Z".into()),
            usage_updated_at: Some("2030-01-01T00:00:00.000Z".into()),
            extra: serde_json::json!({}),
            updated_at: "2030-01-01T00:00:00.000Z".into(),
            ..Default::default()
        };
        let (row, critical) =
            apply_codex_runtime_event_to_record(Some(existing), &pending, WRITER_NOW);
        assert!(
            critical,
            "clearing stale refresh_error must mark batch critical"
        );
        assert!(row.refresh_error.is_none());
        assert!(row.refresh_error_at.is_none());
        assert_eq!(row.used_5h_pct, Some(22.0));
        assert_eq!(row.used_7d_pct, Some(41.0));
        assert_eq!(
            row.reset_5h_at.as_deref(),
            Some(vm2_store::jscompat_local::iso_from_ms(1_900_018_000_000).as_str())
        );
        assert_eq!(
            row.reset_7d_at.as_deref(),
            Some(vm2_store::jscompat_local::iso_from_ms(1_900_600_000_000).as_str())
        );
        let observed = vm2_store::jscompat_local::iso_from_ms((t0 + 200) as i64);
        assert_eq!(row.usage_updated_at.as_deref(), Some(observed.as_str()));
        assert_eq!(
            row.extra["codex_secondary_used_percent"],
            serde_json::json!(22.0)
        );
        assert_eq!(
            row.extra["codex_secondary_window_minutes"],
            serde_json::json!(300)
        );
        assert_eq!(
            row.extra["codex_primary_used_percent"],
            serde_json::json!(41.0)
        );
        let window = |id: &str| {
            vm2_schedcfg::codex::codex_window_reading(&row.extra, id).and_then(|w| w.used_percent)
        };
        assert_eq!(window("5h"), Some(22.0));
        assert_eq!(window("7d"), Some(41.0));
    }

    #[test]
    fn codex_runtime_event_clears_refresh_error_only_on_newer_quota_or_credits_sample() {
        use gateway_upstream::quota_headers::extract_codex_runtime_persist_event;
        use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};

        let err_ms: u64 = 1_800_000_000_000;
        let err_iso = vm2_store::jscompat_local::iso_from_ms(err_ms as i64);
        let make_existing = || vm2_store::repos::codex_slot_runtime::CodexSlotRuntimeRecord {
            vm_id: "vm-revoked".into(),
            refresh_error: Some("oauth_revoked".into()),
            refresh_error_at: Some(err_iso.clone()),
            extra: serde_json::json!({}),
            updated_at: err_iso.clone(),
            ..Default::default()
        };

        // 1. Pure 429 (no quota/credits headers) even with a newer timestamp must NOT clear `oauth_revoked`.
        let mut h429 = HeaderMap::new();
        h429.insert(
            HeaderName::from_static("retry-after"),
            HeaderValue::from_static("60"),
        );
        let pure_429 = extract_codex_runtime_persist_event(
            &scheduler_proto::CodexGrant::default(),
            "vm-revoked",
            StatusCode::TOO_MANY_REQUESTS,
            &h429,
            None,
            err_ms + 5_000,
        )
        .expect("429 should produce a persist event");
        let (row_429, critical_429) =
            apply_codex_runtime_event_to_record(Some(make_existing()), &pure_429, WRITER_NOW);
        assert!(!critical_429);
        assert_eq!(row_429.refresh_error.as_deref(), Some("oauth_revoked"));
        assert_eq!(row_429.refresh_error_at.as_deref(), Some(err_iso.as_str()));

        // 2. Event carrying only `limited_until_ms` must NOT clear `oauth_revoked`.
        let limited_only = CodexRuntimePersistEvent {
            vm_id: CompactString::const_new("vm-revoked"),
            observed_at_ms: err_ms + 5_000,
            limited_until_ms: Some(err_ms + 65_000),
            critical: true,
            ..Default::default()
        };
        let (row_limited, critical_limited) =
            apply_codex_runtime_event_to_record(Some(make_existing()), &limited_only, WRITER_NOW);
        assert!(!critical_limited);
        assert_eq!(row_limited.refresh_error.as_deref(), Some("oauth_revoked"));
        assert_eq!(
            row_limited.refresh_error_at.as_deref(),
            Some(err_iso.as_str())
        );

        // 3. Valid quota sample observed BEFORE `refresh_error_at` (stale telemetry) must NOT clear it.
        let stale_quota = CodexRuntimePersistEvent {
            vm_id: CompactString::const_new("vm-revoked"),
            observed_at_ms: err_ms - 1_000,
            used_5h_pct: Some(18.0),
            ..Default::default()
        };
        let (row_stale, critical_stale) =
            apply_codex_runtime_event_to_record(Some(make_existing()), &stale_quota, WRITER_NOW);
        assert!(!critical_stale);
        assert_eq!(row_stale.refresh_error.as_deref(), Some("oauth_revoked"));
        assert_eq!(
            row_stale.refresh_error_at.as_deref(),
            Some(err_iso.as_str())
        );

        // 4. Valid quota sample observed AT the exact same ms as `refresh_error_at` must NOT clear it.
        let equal_quota = CodexRuntimePersistEvent {
            vm_id: CompactString::const_new("vm-revoked"),
            observed_at_ms: err_ms,
            used_5h_pct: Some(18.0),
            ..Default::default()
        };
        let (row_eq, critical_eq) =
            apply_codex_runtime_event_to_record(Some(make_existing()), &equal_quota, WRITER_NOW);
        assert!(!critical_eq);
        assert_eq!(row_eq.refresh_error.as_deref(), Some("oauth_revoked"));

        // 5. Valid quota sample observed strictly AFTER `refresh_error_at` MUST clear it and mark critical.
        let newer_quota = CodexRuntimePersistEvent {
            vm_id: CompactString::const_new("vm-revoked"),
            observed_at_ms: err_ms + 1,
            used_5h_pct: Some(18.0),
            ..Default::default()
        };
        let (row_newer, critical_newer) =
            apply_codex_runtime_event_to_record(Some(make_existing()), &newer_quota, WRITER_NOW);
        assert!(critical_newer);
        assert!(row_newer.refresh_error.is_none());
        assert!(row_newer.refresh_error_at.is_none());

        // 6. Valid credits-only sample observed strictly AFTER `refresh_error_at` MUST clear it too.
        let newer_credits = CodexRuntimePersistEvent {
            vm_id: CompactString::const_new("vm-revoked"),
            observed_at_ms: err_ms + 2_000,
            credits: Some(gateway_upstream::CodexCreditsHeaders {
                has_credits: true,
                unlimited: false,
                balance: Some("10.00".to_owned()),
                fetched_at_ms: err_ms + 2_000,
            }),
            ..Default::default()
        };
        let (row_credits, critical_credits) =
            apply_codex_runtime_event_to_record(Some(make_existing()), &newer_credits, WRITER_NOW);
        assert!(critical_credits);
        assert!(row_credits.refresh_error.is_none());
        assert!(row_credits.refresh_error_at.is_none());
    }

    #[test]
    fn persistence_is_leader_only_on_both_the_engine_and_the_handover_role() {
        let engine = SchedulerEngine::new(scheduler_core::EngineOptions::default());
        let coord = |role| {
            Some(Arc::new(HandoverCoordinator::with_options(
                role,
                None,
                std::env::temp_dir(),
                false,
                100,
            )))
        };
        // Neither side is Standby: may persist; a missing coordinator (no blue-green) is fine.
        assert!(is_active_leader(&engine, &None));
        assert!(is_active_leader(&engine, &coord(GatewayRole::Leader)));
        // Only the handover side says no: a Standby or Draining gateway must not persist.
        assert!(!is_active_leader(&engine, &coord(GatewayRole::Standby)));
        assert!(!is_active_leader(&engine, &coord(GatewayRole::Draining)));
        // Only the engine side says no: Standby engine must not persist even when the handover says Leader
        // or there is no coordinator at all.
        engine.set_role(Role::Standby);
        assert!(!is_active_leader(&engine, &None));
        assert!(!is_active_leader(&engine, &coord(GatewayRole::Leader)));
    }

    #[test]
    fn codex_runtime_write_behind_coalesces_preserves_identity_and_throttles_topology() {
        let now_ms = 1_700_000_000_000u64;
        let mut ev1 = CodexRuntimePersistEvent {
            vm_id: CompactString::const_new("vm-c1"),
            grant: Default::default(),
            carried: [false; 5],
            passive_gens: [0; 5],
            observed_at_ms: now_ms,
            extra_patch: {
                let mut m = Map::new();
                m.insert("codex_primary_used_percent".into(), serde_json::json!(65.0));
                m
            },
            used_5h_pct: Some(65.0),
            used_7d_pct: Some(20.0),
            reset_5h_at_ms: Some(now_ms + 3_600_000),
            reset_7d_at_ms: None,
            credits: None,
            limited_until_ms: None,
            critical: false,
        };
        let ev2 = CodexRuntimePersistEvent {
            vm_id: CompactString::const_new("vm-c1"),
            grant: Default::default(),
            carried: [false; 5],
            passive_gens: [0; 5],
            observed_at_ms: now_ms + 500,
            extra_patch: {
                let mut m = Map::new();
                m.insert(
                    "codex_secondary_used_percent".into(),
                    serde_json::json!(100.0),
                );
                m
            },
            used_5h_pct: None,
            used_7d_pct: Some(100.0),
            reset_5h_at_ms: None,
            reset_7d_at_ms: Some(now_ms + 86_400_000),
            credits: Some(gateway_upstream::CodexCreditsHeaders {
                has_credits: true,
                unlimited: false,
                balance: Some("14.00".to_owned()),
                fetched_at_ms: now_ms + 500,
            }),
            limited_until_ms: Some(now_ms + 600_000),
            critical: true,
        };
        merge_codex_runtime_event(&mut ev1, ev2);
        assert_eq!(ev1.observed_at_ms, now_ms + 500);
        assert_eq!(ev1.used_5h_pct, Some(65.0));
        assert_eq!(ev1.used_7d_pct, Some(100.0));
        assert_eq!(ev1.limited_until_ms, Some(now_ms + 600_000));
        assert!(ev1.critical);
        assert!(ev1.extra_patch.contains_key("codex_primary_used_percent"));
        assert!(ev1.extra_patch.contains_key("codex_secondary_used_percent"));

        let existing = vm2_store::repos::codex_slot_runtime::CodexSlotRuntimeRecord {
            vm_id: "vm-c1".into(),
            chatgpt_account_id: Some("acct_keep_me".into()),
            email: Some("owner@example.com".into()),
            plan_type: Some("plus".into()),
            chatgpt_plan_type: Some("plus".into()),
            subscription_active_until: Some("2027-01-01T00:00:00.000Z".into()),
            extra: serde_json::json!({ "existing_key": "keep" }),
            credits: Some(serde_json::json!({ "has_credits": false, "unlimited": false })),
            window_history: Some(serde_json::json!([{ "pct": 10 }])),
            updated_at: "2020-01-01T00:00:00.000Z".into(),
            ..Default::default()
        };
        let (merged, credits_changed) =
            apply_codex_runtime_event_to_record(Some(existing), &ev1, WRITER_NOW);
        assert!(credits_changed);
        assert_eq!(merged.chatgpt_account_id.as_deref(), Some("acct_keep_me"));
        assert_eq!(merged.email.as_deref(), Some("owner@example.com"));
        assert_eq!(merged.plan_type.as_deref(), Some("plus"));
        assert!(merged.window_history.is_some());
        assert_eq!(
            merged.extra.get("existing_key"),
            Some(&serde_json::json!("keep"))
        );
        assert_eq!(merged.used_5h_pct, Some(65.0));
        assert_eq!(merged.used_7d_pct, Some(100.0));
        assert_eq!(merged.limited_until_ms, Some((now_ms + 600_000) as i64));
        assert_eq!(
            merged.credits.as_ref().and_then(|c| c.get("balance")),
            Some(&serde_json::json!("14.00"))
        );

        let t0 = tokio::time::Instant::now();
        assert!(should_trigger_codex_runtime_topology_resync(
            None, t0, false
        ));
        assert!(!should_trigger_codex_runtime_topology_resync(
            Some(t0),
            t0 + Duration::from_secs(2),
            false
        ));
        assert!(should_trigger_codex_runtime_topology_resync(
            Some(t0),
            t0 + Duration::from_secs(5),
            false
        ));
        assert!(should_trigger_codex_runtime_topology_resync(
            Some(t0),
            t0 + Duration::from_secs(1),
            true
        ));
    }

    #[tokio::test]
    async fn codex_per_slot_refresher_singleflight_coalesces_concurrent_401_and_detects_revocation()
    {
        use axum::{Router, routing::post};
        use std::sync::atomic::AtomicUsize;

        let tmp_dir = std::env::temp_dir().join(format!(
            "vm2api-per-slot-refresher-{}",
            std::process::id() ^ 0x33cc
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let initial = vec![serde_json::json!({
            "access_token": "old_access_token",
            "refresh_token": "old_refresh_token",
        })];
        write_codex_accounts(&tmp_dir, "vm-sf", &initial).unwrap();
        for id in ["vm-sf", "vm-revoked"] {
            std::fs::create_dir_all(tmp_dir.join("vms")).unwrap();
            std::fs::write(
                tmp_dir.join("vms").join(format!("{id}.json")),
                serde_json::json!({"id":id,"platform":"openai","codex":{"_token_version":1}})
                    .to_string(),
            )
            .unwrap();
        }

        let oauth_hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&oauth_hits);
        let app = Router::new()
            .route(
                "/oauth/token",
                post(move || {
                    let hits = Arc::clone(&hits_srv);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(60)).await;
                        axum::Json(serde_json::json!({
                            "access_token": "new_access_token_v2",
                            "refresh_token": "new_refresh_token_v2",
                            "expires_in": 3600
                        }))
                    }
                }),
            )
            .route(
                "/oauth/revoked",
                post(|| async {
                    (
                        axum::http::StatusCode::UNAUTHORIZED,
                        axum::Json(serde_json::json!({
                            "error": "invalid_grant",
                            "error_description": "refresh_token_reused"
                        })),
                    )
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        struct EmptyFleet;
        impl FleetSnapshotStore for EmptyFleet {
            fn routing(&self) -> Arc<gateway_store::RoutingSnapshot> {
                Arc::new(gateway_store::RoutingSnapshot::default())
            }
            fn get_vm(&self, _vm_id: &str) -> Option<Arc<gateway_store::VmRuntimeRecord>> {
                None
            }
            fn list_vms(&self) -> Vec<Arc<gateway_store::VmRuntimeRecord>> {
                Vec::new()
            }
            fn get_api_endpoint(&self, _id: &str) -> Option<Arc<gateway_store::ApiEndpointRecord>> {
                None
            }
            fn list_api_endpoints(&self) -> Vec<Arc<gateway_store::ApiEndpointRecord>> {
                Vec::new()
            }
            fn read_token_cached(&self, _path: &Path) -> Result<Arc<str>, StoreError> {
                Err(StoreError::NotFound("none".into()))
            }
        }

        let refresher = Arc::new(
            CodexPerSlotRefresher::new(tmp_dir.clone(), Arc::new(EmptyFleet), None)
                .with_token_url(format!("http://{addr}/oauth/token")),
        );

        // A missing runtime snapshot must not turn a node's local exit into a direct POST.
        write_codex_accounts(&tmp_dir, "vm-node", &initial).unwrap();
        std::fs::write(
            tmp_dir.join("vms/vm-node.json"),
            serde_json::json!({
                "id": "vm-node", "platform": "openai", "node_id": "offline",
                "proxy": {"id": "px-local-offline"}
            })
            .to_string(),
        )
        .unwrap();
        assert!(matches!(
            refresher.refresh_per_slot("vm-node").await,
            CodexAccessRefreshOutcome::Skipped { reason } if reason == "node_egress_unavailable"
        ));
        assert_eq!(oauth_hits.load(Ordering::SeqCst), 0);

        let (r1, r2, r3, r4) = tokio::join!(
            refresher.refresh_per_slot("vm-sf"),
            refresher.refresh_per_slot("vm-sf"),
            refresher.refresh_per_slot("vm-sf"),
            refresher.refresh_per_slot("vm-sf"),
        );
        assert_eq!(r1, CodexAccessRefreshOutcome::Rotated);
        assert_eq!(r2, CodexAccessRefreshOutcome::Rotated);
        assert_eq!(r3, CodexAccessRefreshOutcome::Rotated);
        assert_eq!(r4, CodexAccessRefreshOutcome::Rotated);
        assert_eq!(
            oauth_hits.load(Ordering::SeqCst),
            1,
            "concurrent 401 refreshes for same vm_id must coalesce into a single OAuth token POST"
        );

        let persisted = read_codex_accounts(&tmp_dir, "vm-sf");
        assert_eq!(
            persisted[0].get("access_token").and_then(Value::as_str),
            Some("new_access_token_v2")
        );
        assert_eq!(
            persisted[0].get("refresh_token").and_then(Value::as_str),
            Some("new_refresh_token_v2")
        );

        // Revoked / reused refresh token -> GrantDead
        write_codex_accounts(&tmp_dir, "vm-revoked", &initial).unwrap();
        let revoked_refresher =
            CodexPerSlotRefresher::new(tmp_dir.clone(), Arc::new(EmptyFleet), None)
                .with_token_url(format!("http://{addr}/oauth/revoked"));
        let dead = revoked_refresher.refresh_per_slot("vm-revoked").await;
        assert!(
            matches!(dead,CodexAccessRefreshOutcome::GrantDead{reason, ..} if reason=="refresh_token_reused")
        );

        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn gemini_host_list_timeout_clamping_and_default() {
        assert_eq!(
            parse_gemini_host_list_timeout_ms(None),
            Duration::from_secs(10)
        );
        assert_eq!(
            parse_gemini_host_list_timeout_ms(Some("not-a-number")),
            Duration::from_secs(10)
        );
        assert_eq!(
            parse_gemini_host_list_timeout_ms(Some("100")),
            Duration::from_millis(500)
        );
        assert_eq!(
            parse_gemini_host_list_timeout_ms(Some("999999")),
            Duration::from_secs(15)
        );
        assert_eq!(
            parse_gemini_host_list_timeout_ms(Some(" 7500 ")),
            Duration::from_millis(7500)
        );
    }

    #[test]
    fn gemini_backoff_only_shortens_after_inventory_disappears() {
        let mut cache = GeminiHostCache::default();
        let now = tokio::time::Instant::now();
        let list = GeminiHostListView {
            environments: vec![make_test_gemini_env("one")],
            payload_mode_subscription: false,
            oauth_runtime_issue: false,
        };
        cache.apply_fetch(GeminiHostListFetch::Loaded(list), 0, now);
        let failed = || GeminiHostListFetch::TransientError("timeout");
        for delay in [5_000, 10_000, 20_000, 40_000, 60_000] {
            let (view, _, retry) =
                cache.apply_fetch(failed(), 59_000, now + Duration::from_secs(59));
            assert!(view.is_some());
            assert_eq!(retry, Some((59_000 + delay, delay)));
        }

        // An ordinary wake can expire the list in the middle of a long backoff.
        cache.inventory.last.as_mut().unwrap().0 = now - GEMINI_HOST_LIST_MAX_AGE;
        let start = current_epoch_ms();
        cache.next_retry_at_ms = start + 20_000;
        assert!(cache.cached_view().is_none());
        assert!((start + 5_000..=current_epoch_ms() + 5_000).contains(&cache.next_retry_at_ms));
        cache.next_retry_at_ms = start + 1_000;
        assert!(cache.cached_view().is_none());
        assert_eq!(cache.next_retry_at_ms, start + 1_000);
        for at in [65_000, 70_000] {
            assert_eq!(
                cache.apply_fetch(failed(), at, now).2,
                Some((at + 5_000, 5_000))
            );
        }
    }

    #[test]
    fn gemini_host_cache_retains_envs_reprojects_pg_metadata_and_backs_off() {
        let routing = serde_json::json!({});
        let make_env = |id: &str, proxy_id: &str| {
            serde_json::json!({
                "id": id,
                "name": format!("Gemini {id}"),
                "email": format!("{id}@example.com"),
                "proxy_id": proxy_id,
                "enabled": true,
                "healthy": true,
                "schedulable": true,
                "models": ["gemini-2.5-pro"]
            })
        };
        let proxy_ok = json_proxy_rows_to_js_objects(&[serde_json::json!({
            "id": "px-1",
            "enabled": true,
            "status": "ok",
            "url": "socks5://127.0.0.1:1080"
        })]);
        let proxy_dead = json_proxy_rows_to_js_objects(&[serde_json::json!({
            "id": "px-1",
            "enabled": true,
            "status": "dead",
            "url": "socks5://127.0.0.1:1080"
        })]);

        let mut cache = GeminiHostCache::default();
        let t0 = tokio::time::Instant::now();

        // 1. Cold-start TransientError projects empty safely and schedules bounded retry.
        let (view0, stage0, retry0) =
            cache.apply_fetch(GeminiHostListFetch::TransientError("timeout"), 1_000, t0);
        assert!(view0.is_none());
        assert_eq!(stage0, Some("timeout"));
        assert_eq!(retry0, Some((6_000, 5_000)));
        assert!(!cache.should_fetch(5_999, t0, GeminiFetchPolicy::Normal));
        assert!(cache.should_fetch(6_000, t0, GeminiFetchPolicy::Normal));
        let envs0 = project_gemini_envs_from_host(
            view0.as_deref(),
            &routing,
            None,
            &Map::new(),
            &proxy_ok,
            false,
        );
        assert!(envs0.is_empty());

        // 2. Loaded(2 envs) updates cache and clears retry/backoff.
        let loaded_view = GeminiHostListView {
            environments: vec![make_env("g-1", "px-1"), make_env("g-2", "px-1")],
            payload_mode_subscription: false,
            oauth_runtime_issue: false,
        };
        let (view1, stage1, retry1) =
            cache.apply_fetch(GeminiHostListFetch::Loaded(loaded_view.clone()), 6_000, t0);
        assert_eq!(view1.as_ref().map(|v| v.environments.len()), Some(2));
        assert_eq!(stage1, None);
        assert_eq!(retry1, None);
        assert!(cache.should_fetch(6_001, t0, GeminiFetchPolicy::Normal));
        assert!(!cache.should_fetch(6_001, t0, GeminiFetchPolicy::ReuseIfFresh));
        assert!(!cache.should_fetch(6_001, t0, GeminiFetchPolicy::Promotion));

        // 3. TransientError after Loaded retains BOTH environments AND re-projects against updated
        //    PG metadata (manual schedulable=false, owner change, proxy dead), with bounded backoff.
        let (view2, stage2, retry2) =
            cache.apply_fetch(GeminiHostListFetch::TransientError("timeout"), 10_000, t0);
        assert_eq!(view2.as_ref().map(|v| v.environments.len()), Some(2));
        assert_eq!(stage2, Some("timeout"));
        assert_eq!(retry2, Some((15_000, 5_000)));
        assert!(!cache.should_fetch(12_000, t0, GeminiFetchPolicy::Normal));
        // Second consecutive error doubles backoff to 10s (bounded up to 60s).
        let (view2b, stage2b, retry2b) = cache.apply_fetch(
            GeminiHostListFetch::TransientError("http_status"),
            15_000,
            t0,
        );
        assert_eq!(view2b.as_ref().map(|v| v.environments.len()), Some(2));
        assert_eq!(stage2b, Some("http_status"));
        assert_eq!(retry2b, Some((25_000, 10_000)));

        let mut prefs = Map::new();
        prefs.insert("g-1".into(), serde_json::json!({ "schedulable": false }));
        let owners = vec![
            ("g-1".to_owned(), "owner-a".to_owned()),
            ("g-2".to_owned(), "owner-b".to_owned()),
        ];
        let projected = project_gemini_envs_from_host(
            view2b.as_deref(),
            &routing,
            Some(&owners),
            &prefs,
            &proxy_dead,
            false,
        );
        assert_eq!(
            projected.len(),
            2,
            "transient error must NOT wipe retained Gemini environments"
        );
        let g1 = projected
            .iter()
            .find(|e| e.get("id").and_then(Value::as_str) == Some("g-1"))
            .unwrap();
        let g2 = projected
            .iter()
            .find(|e| e.get("id").and_then(Value::as_str) == Some("g-2"))
            .unwrap();
        assert_eq!(
            g1.get("owner_user_id").and_then(Value::as_str),
            Some("owner-a")
        );
        assert_eq!(g1.get("schedulable").and_then(Value::as_bool), Some(false));
        assert_eq!(
            g2.get("owner_user_id").and_then(Value::as_str),
            Some("owner-b")
        );
        assert_eq!(g2.get("proxy_ready").and_then(Value::as_bool), Some(false));

        // 4. Legitimate Loaded(empty) replaces cached view authoritatively and clears backoff.
        let (view3, stage3, retry3) = cache.apply_fetch(
            GeminiHostListFetch::Loaded(GeminiHostListView {
                environments: Vec::new(),
                payload_mode_subscription: false,
                oauth_runtime_issue: false,
            }),
            25_000,
            t0,
        );
        assert_eq!(view3.as_ref().map(|v| v.environments.len()), Some(0));
        assert_eq!(stage3, None);
        assert_eq!(retry3, None);

        // 5. Re-load 2 envs, then SocketAbsent clears cache completely to None/empty.
        let _ = cache.apply_fetch(GeminiHostListFetch::Loaded(loaded_view), 30_000, t0);
        assert_eq!(cache.cached_view().map(|v| v.environments.len()), Some(2));
        let (view4, stage4, retry4) =
            cache.apply_fetch(GeminiHostListFetch::SocketAbsent, 32_000, t0);
        assert!(view4.is_none());
        assert_eq!(stage4, None);
        assert_eq!(retry4, None);
        assert!(cache.cached_view().is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fetch_gemini_host_list_uds_large_payload_and_error_classification() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;

        let tmp = std::env::temp_dir().join(format!(
            "kin-gemini-list-uds-{}-{}",
            std::process::id(),
            current_epoch_ms()
        ));
        std::fs::create_dir_all(&tmp).unwrap();

        // 1. Nonexistent socket path -> SocketAbsent (not TransientError).
        let missing = tmp.join("missing.sock");
        assert_eq!(
            fetch_gemini_host_list_from(&missing, Duration::from_millis(500)).await,
            GeminiHostListFetch::SocketAbsent
        );

        // 2. Unlistening (stale/closed) socket file -> TransientError("connect"), NOT SocketAbsent!
        let stale = tmp.join("stale.sock");
        {
            let _l = UnixListener::bind(&stale).unwrap();
        }
        assert_eq!(
            fetch_gemini_host_list_from(&stale, Duration::from_millis(500)).await,
            GeminiHostListFetch::TransientError("connect")
        );

        // Helper to spawn a one-shot Unix HTTP server responding with `raw_response` after `delay`.
        async fn serve_once(sock: PathBuf, delay: Duration, raw_response: Vec<u8>) {
            let _ = std::fs::remove_file(&sock);
            let listener = UnixListener::bind(&sock).unwrap();
            tokio::spawn(async move {
                if let Ok((mut stream, _)) = listener.accept().await {
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    let _ = stream.write_all(&raw_response).await;
                    let _ = stream.shutdown().await;
                }
            });
        }

        // 3. Valid HTTP 200 JSON with realistic 125-env payload -> Loaded(125 envs).
        let ok_sock = tmp.join("ok125.sock");
        let envs_125: Vec<Value> = (0..125)
            .map(|i| {
                serde_json::json!({
                    "id": format!("gem-{i:03}"),
                    "name": format!("Gemini Env {i:03}"),
                    "email": format!("gem-{i:03}@example.com"),
                    "proxy_id": format!("px-{:02}", i % 10),
                    "enabled": true,
                    "healthy": true,
                    "schedulable": true,
                    "models": ["gemini-2.5-pro", "gemini-2.5-flash"]
                })
            })
            .collect();
        let body_ok = serde_json::to_vec(&serde_json::json!({
            "ok": true,
            "payload_mode": "crag_subscription",
            "oauth_runtime_issue": false,
            "environments": envs_125
        }))
        .unwrap();
        let mut resp_ok = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body_ok.len()
        )
        .into_bytes();
        resp_ok.extend_from_slice(&body_ok);
        serve_once(ok_sock.clone(), Duration::ZERO, resp_ok).await;
        match fetch_gemini_host_list_from(&ok_sock, Duration::from_secs(2)).await {
            GeminiHostListFetch::Loaded(view) => {
                assert_eq!(view.environments.len(), 125);
                assert!(view.payload_mode_subscription);
                assert!(!view.oauth_runtime_issue);
            }
            other => panic!("expected Loaded(125 envs), got {other:?}"),
        }

        // 4. Slow response beyond timeout -> TransientError("timeout").
        let slow_sock = tmp.join("slow.sock");
        serve_once(
            slow_sock.clone(),
            Duration::from_millis(600),
            b"HTTP/1.1 200 OK\r\nContent-Length: 19\r\nConnection: close\r\n\r\n{\"environments\":[]}".to_vec(),
        )
        .await;
        assert_eq!(
            fetch_gemini_host_list_from(&slow_sock, Duration::from_millis(120)).await,
            GeminiHostListFetch::TransientError("timeout")
        );

        // 5. Non-200 HTTP (including 206 Partial Content and 503) -> TransientError("http_status").
        let err206_sock = tmp.join("err206.sock");
        serve_once(
            err206_sock.clone(),
            Duration::ZERO,
            b"HTTP/1.1 206 Partial Content\r\nContent-Length: 19\r\nConnection: close\r\n\r\n{\"environments\":[]}"
                .to_vec(),
        )
        .await;
        assert_eq!(
            fetch_gemini_host_list_from(&err206_sock, Duration::from_secs(2)).await,
            GeminiHostListFetch::TransientError("http_status")
        );

        let err503_sock = tmp.join("err503.sock");
        serve_once(
            err503_sock.clone(),
            Duration::ZERO,
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy"
                .to_vec(),
        )
        .await;
        assert_eq!(
            fetch_gemini_host_list_from(&err503_sock, Duration::from_secs(2)).await,
            GeminiHostListFetch::TransientError("http_status")
        );

        // 6. Malformed JSON -> TransientError("json_parse").
        let badjson_sock = tmp.join("badjson.sock");
        serve_once(
            badjson_sock.clone(),
            Duration::ZERO,
            b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n{corrupt!!"
                .to_vec(),
        )
        .await;
        assert_eq!(
            fetch_gemini_host_list_from(&badjson_sock, Duration::from_secs(2)).await,
            GeminiHostListFetch::TransientError("json_parse")
        );

        // 7. HTTP 200 with missing `environments` array -> TransientError("invalid_payload")
        //    (NEVER silently treated as authoritative empty!).
        let noenvs_sock = tmp.join("noenvs.sock");
        let body_noenvs = br#"{"ok":true}"#;
        let resp_noenvs = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body_noenvs.len(),
            std::str::from_utf8(body_noenvs).unwrap()
        )
        .into_bytes();
        serve_once(noenvs_sock.clone(), Duration::ZERO, resp_noenvs).await;
        assert_eq!(
            fetch_gemini_host_list_from(&noenvs_sock, Duration::from_secs(2)).await,
            GeminiHostListFetch::TransientError("invalid_payload")
        );

        // 8. HTTP 200 with `ok: false` -> TransientError("host_error").
        let hosterr_sock = tmp.join("hosterr.sock");
        let body_hosterr = br#"{"ok":false,"environments":[]}"#;
        let resp_hosterr = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body_hosterr.len(),
            std::str::from_utf8(body_hosterr).unwrap()
        )
        .into_bytes();
        serve_once(hosterr_sock.clone(), Duration::ZERO, resp_hosterr).await;
        assert_eq!(
            fetch_gemini_host_list_from(&hosterr_sock, Duration::from_secs(2)).await,
            GeminiHostListFetch::TransientError("host_error")
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    struct MockTopologyState {
        hydration_error: Option<&'static str>,
        hydrated_versions: Vec<u64>,
        routing_raw: Value,
        owners_res: Result<Vec<(String, String)>, String>,
        prefs_res: Result<Option<Value>, String>,
        pools_res: Result<Vec<Value>, String>,
        proxies_res: Result<Vec<Value>, String>,
        daily_used_res: Result<HashMap<String, u32>, String>,
        cluster_nodes_res: Result<HashSet<String>, String>,
        gemini_fetch: GeminiHostListFetch,
        gemini_delay: Duration,
        gemini_fetch_count: usize,
        last_gemini_timeout: Option<Duration>,
        scope_accounts: HashMap<String, Arc<Value>>,
        gemini_host_profiles: HashMap<String, Arc<gateway_store::GeminiEnvHostProfile>>,
    }

    impl MockTopologyState {
        fn healthy_with(
            envs: Vec<Value>,
            owners: Vec<(String, String)>,
            prefs: Option<Value>,
        ) -> Self {
            Self {
                hydration_error: None,
                hydrated_versions: Vec::new(),
                routing_raw: Value::Object(Map::new()),
                owners_res: Ok(owners),
                prefs_res: Ok(prefs),
                pools_res: Ok(Vec::new()),
                proxies_res: Ok(vec![serde_json::json!({
                    "id": "px-1",
                    "enabled": true,
                    "status": "ok",
                    "url": "socks5://127.0.0.1:1080"
                })]),
                daily_used_res: Ok(HashMap::new()),
                cluster_nodes_res: Ok(HashSet::new()),
                gemini_fetch: GeminiHostListFetch::Loaded(GeminiHostListView {
                    environments: envs,
                    payload_mode_subscription: false,
                    oauth_runtime_issue: false,
                }),
                gemini_delay: Duration::ZERO,
                gemini_fetch_count: 0,
                last_gemini_timeout: None,
                scope_accounts: HashMap::new(),
                gemini_host_profiles: HashMap::new(),
            }
        }
    }

    struct MockTopologyPort {
        state: Mutex<MockTopologyState>,
    }

    #[async_trait::async_trait]
    impl TopologyDataPort for MockTopologyPort {
        async fn hydrate_startup(&self, engine: &SchedulerEngine) -> Result<(), String> {
            assert!(!engine.health().bootstrapped);
            assert!(engine.live_snapshot().nodes.is_empty());
            let mut state = self.state.lock();
            state
                .hydrated_versions
                .push(engine.config_snapshot().config_version());
            if let Some(error) = state.hydration_error {
                return Err(error.into());
            }
            // A healthy host inventory alone no longer grants admission. Seed the
            // successful model tests that these topology fixtures assume.
            for key in engine.config_snapshot().raw.gemini_turn_bindings.keys() {
                let result = engine.observe_health(scheduler_proto::HealthObserveRequest {
                    node_key: key.clone(),
                    source: "model_test".into(),
                    http_status: Some(200),
                    raw_json: Some(serde_json::json!({"model":"gemini-2.5-pro"})),
                    ..Default::default()
                });
                assert!(result.ok && result.accepted > 0);
            }
            Ok(())
        }

        fn set_scope_accounts(&self, accounts: HashMap<String, Arc<Value>>) {
            self.state.lock().scope_accounts = accounts;
        }

        fn set_gemini_host_profiles(
            &self,
            profiles: HashMap<String, Arc<gateway_store::GeminiEnvHostProfile>>,
        ) {
            self.state.lock().gemini_host_profiles = profiles;
        }

        fn routing_snapshot(&self) -> Arc<gateway_store::RoutingSnapshot> {
            let raw = self.state.lock().routing_raw.clone();
            Arc::new(gateway_store::RoutingSnapshot {
                version: 1,
                loaded_at_ms: 0,
                raw,
            })
        }

        async fn load_pg(&self, _day_key: &str) -> PgTopologyReads {
            let st = self.state.lock();
            PgTopologyReads {
                openai_degraded_res: Ok(Some(HashMap::new())),
                pools_res: st.pools_res.clone(),
                accounts_res: Ok(Vec::new()),
                endpoints_res: Ok(Vec::new()),
                codex_rt_res: Ok(HashMap::new()),
                gemini_owners_res: st.owners_res.clone(),
                proxies_res: st.proxies_res.clone(),
                risk_res: Ok(None),
                proxy_cfg_res: Ok(None),
                gemini_prefs_res: st.prefs_res.clone(),
                cred_health_setting_res: Ok(None),
                daily_used_res: st.daily_used_res.clone(),
                cluster_nodes_res: st.cluster_nodes_res.clone(),
            }
        }

        async fn fetch_gemini(
            &self,
            timeout: Duration,
            _body: &mut Vec<u8>,
        ) -> GeminiHostListFetch {
            let (delay, out) = {
                let mut st = self.state.lock();
                st.gemini_fetch_count += 1;
                st.last_gemini_timeout = Some(timeout);
                let out = match &st.gemini_fetch {
                    GeminiHostListFetch::Loaded(v) => GeminiHostListFetch::Loaded(v.clone()),
                    GeminiHostListFetch::SocketAbsent => GeminiHostListFetch::SocketAbsent,
                    GeminiHostListFetch::TransientError(s) => {
                        GeminiHostListFetch::TransientError(s)
                    }
                };
                (st.gemini_delay, out)
            };
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            out
        }
    }

    fn make_test_gemini_env(id: &str) -> Value {
        serde_json::json!({
            "id": id,
            "name": format!("Gemini {id}"),
            "email": format!("{id}@example.com"),
            "proxy_id": "px-1",
            "auth_state": "authorized",
            "models_discovered": true,
            "enabled": true,
            "healthy": true,
            "schedulable": true,
            "models": ["gemini-2.5-pro"]
        })
    }

    fn make_test_controller(
        tmp: &Path,
        port: Arc<MockTopologyPort>,
        config_retry_min_ms: u64,
    ) -> (RustTopologyController, Arc<SchedulerEngine>) {
        let engine = Arc::new(SchedulerEngine::new(
            scheduler_core::EngineOptions::default(),
        ));
        let ctrl = RustTopologyController::with_data_port(
            tmp.to_path_buf(),
            tmp.join("data"),
            Arc::clone(&engine),
            port,
            Some(Arc::new(ClusterDirectDialer::new())),
            None,
            config_retry_min_ms,
        );
        (ctrl, engine)
    }

    #[tokio::test]
    async fn gemini_host_list_publishes_host_profiles_and_preserves_on_retry() {
        let tmp = std::env::temp_dir().join(format!(
            "kin-topo-ghp-{}-{}",
            std::process::id(),
            current_epoch_ms()
        ));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();

        let mut env_bwrap = make_test_gemini_env("g-bwrap");
        env_bwrap["computer_profile"] = serde_json::json!({ "platform": "windows" });
        let mut env_mac = make_test_gemini_env("g-mac");
        env_mac["slot_os_family"] = serde_json::json!("darwin");
        env_mac["slot_guest_home"] = serde_json::json!("/Users/mactech");
        let mut env_win = make_test_gemini_env("g-win");
        env_win["host_os"] = serde_json::json!("windows");
        env_win["fingerprint"] = serde_json::json!({ "username": "wintech" });

        let port = Arc::new(MockTopologyPort {
            state: Mutex::new(MockTopologyState::healthy_with(
                vec![env_bwrap, env_mac, env_win],
                Vec::new(),
                None,
            )),
        });
        let (ctrl, _engine) = make_test_controller(&tmp, Arc::clone(&port), 20);
        assert!(ctrl.sync_topology("startup").await);

        {
            let profiles = &port.state.lock().gemini_host_profiles;
            assert_eq!(
                profiles["gemini_env:g-bwrap"].slot_os_family.as_deref(),
                Some("linux")
            );
            assert_eq!(
                profiles["gemini_env:g-bwrap"].slot_guest_home.as_deref(),
                Some("/home/agy")
            );
            assert_eq!(
                profiles["gemini_env:g-mac"].slot_os_family.as_deref(),
                Some("darwin")
            );
            assert_eq!(
                profiles["gemini_env:g-mac"].slot_guest_home.as_deref(),
                Some("/Users/mactech")
            );
            assert_eq!(
                profiles["gemini_env:g-win"].slot_os_family.as_deref(),
                Some("win32")
            );
            assert_eq!(
                profiles["gemini_env:g-win"].slot_guest_home.as_deref(),
                Some(r"C:\Users\wintech")
            );
        }

        // Transient host failure MUST preserve previously published profiles.
        port.state.lock().gemini_fetch = GeminiHostListFetch::TransientError("timeout");
        assert!(ctrl.sync_topology("retry").await);
        {
            let profiles = &port.state.lock().gemini_host_profiles;
            assert_eq!(
                profiles["gemini_env:g-mac"].slot_guest_home.as_deref(),
                Some("/Users/mactech")
            );
            assert_eq!(
                profiles["gemini_env:g-win"].slot_guest_home.as_deref(),
                Some(r"C:\Users\wintech")
            );
        }

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn p1_1_pg_owners_and_prefs_failure_fails_closed_preserving_live_snapshot() {
        let tmp = std::env::temp_dir().join(format!(
            "kin-topo-p11-{}-{}",
            std::process::id(),
            current_epoch_ms()
        ));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();

        let port = Arc::new(MockTopologyPort {
            state: Mutex::new(MockTopologyState::healthy_with(
                vec![
                    make_test_gemini_env("g-tenant"),
                    make_test_gemini_env("g-disabled"),
                ],
                vec![
                    ("g-tenant".into(), "tenant-a".into()),
                    ("g-disabled".into(), "tenant-a".into()),
                ],
                Some(serde_json::json!({
                    "g-disabled": { "schedulable": false }
                })),
            )),
        });
        let (ctrl, engine) = make_test_controller(&tmp, Arc::clone(&port), 20);

        // Initial healthy sync establishes tenant-a ownership and schedulable=false on g-disabled.
        assert!(ctrl.sync_topology("startup").await);
        let account = port.state.lock().scope_accounts["gemini_env:g-tenant"].clone();
        assert_eq!(account["id"], "g-tenant");
        let prof = port.state.lock().gemini_host_profiles["gemini_env:g-tenant"].clone();
        assert_eq!(prof.slot_os_family.as_deref(), Some("linux"));
        assert_eq!(prof.slot_guest_home.as_deref(), Some("/home/agy"));
        let snap1 = engine.config_snapshot();
        let ver1 = snap1.config_version();
        let owner_of_node = |snap: &scheduler_core::snapshot::IndexedSnapshot, key: &str| {
            snap.raw
                .nodes
                .iter()
                .find(|n| n.node_key.as_str() == key)
                .and_then(|n| n.owner_id.as_deref().map(str::to_owned))
        };
        let sched_of_node = |eng: &SchedulerEngine, key: &str| {
            eng.live_snapshot()
                .nodes
                .into_iter()
                .find(|n| n.node_key.as_str() == key)
                .map(|n| n.schedulable)
        };
        assert_eq!(
            owner_of_node(&snap1, "gemini_env:g-tenant").as_deref(),
            Some("tenant-a")
        );
        assert_eq!(sched_of_node(&engine, "gemini_env:g-tenant"), Some(true));
        assert_eq!(sched_of_node(&engine, "gemini_env:g-disabled"), Some(false));

        // Case A: Cached GeminiHostListView reused during `/list` transient error + PG `owners`
        // returns Err -> MUST fail closed (NEVER materialize `__platform__`!), schedule config_dirty!
        {
            let mut st = port.state.lock();
            st.gemini_fetch = GeminiHostListFetch::TransientError("timeout");
            st.owners_res = Err("pg owners timeout".into());
        }
        assert!(!ctrl.sync_topology("metadata_wake").await);
        assert!(ctrl.inner.config_retry.lock().dirty);
        let snap_after_owner_err = engine.config_snapshot();
        assert!(Arc::ptr_eq(
            &account,
            &port.state.lock().scope_accounts["gemini_env:g-tenant"]
        ));
        assert_eq!(snap_after_owner_err.config_version(), ver1);
        assert_eq!(
            owner_of_node(&snap_after_owner_err, "gemini_env:g-tenant").as_deref(),
            Some("tenant-a"),
            "P1-1: owners query failure must NEVER re-own cached tenant env to __platform__"
        );
        // PG recovered first: withdraw the old grant until the host confirms the transfer.
        {
            let mut st = port.state.lock();
            st.owners_res = Ok(vec![
                ("g-tenant".into(), "tenant-b".into()),
                ("g-disabled".into(), "tenant-a".into()),
            ]);
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        ctrl.tick().await;
        assert!(!ctrl.inner.config_retry.lock().dirty);
        let snap2 = engine.config_snapshot();
        assert!(snap2.config_version() > ver1);
        assert!(snap2.get_node("gemini_env:g-tenant").is_none());

        // Case B: PG `gemini_slot_prefs` returns Err while cached Gemini view is reused ->
        // MUST fail closed (NEVER silently re-enable `g-disabled`!), schedule config_dirty!
        let ver2 = snap2.config_version();
        {
            let mut st = port.state.lock();
            st.prefs_res = Err("pg prefs timeout".into());
        }
        ctrl.tick().await;
        assert!(ctrl.inner.config_retry.lock().dirty);
        assert_eq!(engine.config_snapshot().config_version(), ver2);
        assert_eq!(
            sched_of_node(&engine, "gemini_env:g-disabled"),
            Some(false),
            "P1-1: prefs query failure must NEVER silently re-enable schedulable:false env"
        );
        // Prefs recovers -> retry succeeds cleanly.
        {
            let mut st = port.state.lock();
            st.prefs_res = Ok(Some(serde_json::json!({
                "g-disabled": { "schedulable": false }
            })));
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        ctrl.tick().await;
        assert!(!ctrl.inner.config_retry.lock().dirty);
        assert_eq!(sched_of_node(&engine, "gemini_env:g-disabled"), Some(false));

        // Case C: Cold start with PG `owners` Err -> fails closed (no mis-owned Gemini nodes).
        let cold_port = Arc::new(MockTopologyPort {
            state: Mutex::new(MockTopologyState {
                owners_res: Err("pg cold down".into()),
                ..MockTopologyState::healthy_with(
                    vec![make_test_gemini_env("g-cold")],
                    vec![],
                    None,
                )
            }),
        });
        let (cold_ctrl, cold_eng) = make_test_controller(&tmp, Arc::clone(&cold_port), 20);
        assert!(!cold_ctrl.sync_topology("startup").await);
        assert!(cold_port.state.lock().hydrated_versions.is_empty());
        assert!(cold_ctrl.inner.config_retry.lock().dirty);
        assert!(
            cold_eng.config_snapshot().raw.nodes.is_empty(),
            "P1-1: cold-start PG failure must not publish mis-owned Gemini nodes"
        );
        cold_port.state.lock().owners_res = Ok(vec![("g-cold".into(), "tenant-cold".into())]);
        tokio::time::sleep(Duration::from_millis(30)).await;
        cold_ctrl.tick().await;
        assert!(!cold_ctrl.inner.config_retry.lock().dirty);
        let version = cold_eng.config_snapshot().config_version();
        assert!(version > 0);
        assert_eq!(cold_port.state.lock().hydrated_versions, [version]);
        assert!(cold_ctrl.sync_topology("resync_wake").await);
        assert_eq!(cold_port.state.lock().hydrated_versions, [version]);
        assert_eq!(
            owner_of_node(&cold_eng.config_snapshot(), "gemini_env:g-cold").as_deref(),
            Some("tenant-cold")
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn gemini_request(owner: &str) -> scheduler_proto::AcquireRequest {
        use scheduler_proto::{AcquireRequest, ApiKeyScope, ModelFamily};
        AcquireRequest {
            request_id: uuid::Uuid::new_v4().to_string().into(),
            attempt_no: 1,
            controller_epoch: "ep".into(),
            origin_pool_id: "__virtual_gemini__".into(),
            api_key_scope: ApiKeyScope {
                api_key_id: "test".into(),
                owner_id: Some(owner.into()),
                allowed_pool_ids: vec!["__virtual_gemini__".into()],
                ..Default::default()
            },
            model: "gemini-2.5-pro".into(),
            model_family: ModelFamily::Gemini,
            protocol: "google".into(),
            session_id: uuid::Uuid::new_v4().to_string().into(),
            max_wait_ms: Some(100),
            no_queue: true,
            ..Default::default()
        }
    }

    // Each assertion probes an independent authorization decision. Do not let
    // earlier successful probes occupy the same account across config changes.
    async fn assert_gemini_grant(engine: &SchedulerEngine, req: scheduler_proto::AcquireRequest) {
        let grant = engine.acquire(req).await.expect("expected Gemini grant");
        assert!(
            engine
                .release(scheduler_proto::ReleaseRequest {
                    lease_id: grant.lease_id,
                    outcome: scheduler_proto::ReleaseOutcome::Ok,
                    ..Default::default()
                })
                .released
        );
    }

    #[tokio::test]
    async fn failed_startup_hydration_blocks_acquire_until_penalties_and_locks_load() {
        use scheduler_proto::ScheduleError;
        let tmp = std::env::temp_dir().join(format!("topology-hydrate-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();
        let port = Arc::new(MockTopologyPort {
            state: Mutex::new(MockTopologyState::healthy_with(
                vec![make_test_gemini_env("first")],
                vec![],
                None,
            )),
        });
        let (ctrl, engine) = make_test_controller(&tmp, port.clone(), 20);
        let request = gemini_request("__platform__");
        for table in ["scheduler_node_penalties", "credential_health_states"] {
            port.state.lock().hydration_error = Some(table);
            assert!(!ctrl.sync_topology("startup").await);
            assert!(ctrl.inner.config_retry.lock().dirty);
            assert!(!engine.health().bootstrapped);
            assert!(engine.live_snapshot().nodes.is_empty());
            assert!(matches!(
                engine.acquire(request.clone()).await,
                Err(ScheduleError::NotBootstrapped)
            ));
        }
        port.state.lock().hydration_error = None;
        ctrl.inner.config_retry.lock().retry_at_ms = 0;
        ctrl.tick().await;
        assert!(engine.health().bootstrapped);
        assert!(engine.acquire(request).await.is_ok());
        assert_eq!(port.state.lock().hydrated_versions.len(), 3);
        std::fs::remove_dir_all(tmp).unwrap();
    }

    async fn raced_metadata_sync(ctrl: &RustTopologyController, port: &MockTopologyPort) -> bool {
        // Poll the sync up to the suspended /list before delivering the next mutation.
        port.state.lock().gemini_delay = Duration::from_millis(1);
        let before = port.state.lock().gemini_fetch_count;
        let (published, ()) = tokio::join!(biased;
            ctrl.sync_topology("metadata_wake"),
            async {
                assert_eq!(port.state.lock().gemini_fetch_count, before + 1);
                ctrl.inner.gemini_host.lock().refresh = GeminiRefresh::Requested;
            }
        );
        published
    }

    #[tokio::test(start_paused = true)]
    async fn post_mutation_wakes_cannot_starve_inventory_revocation() {
        let tmp = std::env::temp_dir().join(format!("topology-race-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();
        let port = Arc::new(MockTopologyPort {
            state: Mutex::new(MockTopologyState::healthy_with(
                vec![make_test_gemini_env("gone")],
                vec![("gone".into(), "tenant".into())],
                None,
            )),
        });
        let (ctrl, engine) = make_test_controller(&tmp, port.clone(), 20);
        assert!(ctrl.sync_topology("startup").await);
        let key = "gemini_env:gone";
        assert!(engine.config_snapshot().get_node(key).is_some());

        for fetch in [
            GeminiHostListFetch::SocketAbsent,
            GeminiHostListFetch::TransientError("timeout"),
        ] {
            port.state.lock().gemini_fetch = fetch;
            let version = engine.config_snapshot().config_version();
            assert!(!raced_metadata_sync(&ctrl, &port).await);
            assert!(ctrl.inner.config_retry.lock().dirty);
            assert!(
                raced_metadata_sync(&ctrl, &port).await,
                "a second wake must publish revocations"
            );
            let snap = engine.config_snapshot();
            assert!(snap.config_version() > version);
            assert!(snap.raw.gemini_inventory_unavailable);
            assert!(snap.get_node(key).is_none());
            assert!(!port.state.lock().scope_accounts.contains_key(key));
            assert!(!ctrl.inner.config_retry.lock().dirty);
            assert_eq!(
                ctrl.inner.gemini_host.lock().refresh,
                GeminiRefresh::Requested
            );
        }
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn post_mutation_wakes_publish_without_granting_an_unconfirmed_environment() {
        let tmp = std::env::temp_dir().join(format!("topology-owner-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();
        let port = Arc::new(MockTopologyPort {
            state: Mutex::new(MockTopologyState::healthy_with(
                vec![make_test_gemini_env("known")],
                vec![("known".into(), "tenant".into())],
                None,
            )),
        });
        let (ctrl, engine) = make_test_controller(&tmp, port.clone(), 20);
        assert!(ctrl.sync_topology("startup").await);
        let version = engine.config_snapshot().config_version();
        // The host already lists the new environment but the owner write missed this PG read.
        port.state.lock().gemini_fetch = GeminiHostListFetch::Loaded(GeminiHostListView {
            environments: vec![make_test_gemini_env("known"), make_test_gemini_env("new")],
            payload_mode_subscription: false,
            oauth_runtime_issue: false,
        });
        assert!(!raced_metadata_sync(&ctrl, &port).await);
        assert!(raced_metadata_sync(&ctrl, &port).await);
        let snap = engine.config_snapshot();
        assert!(snap.config_version() > version);
        assert!(snap.get_node("gemini_env:known").is_some());
        assert!(snap.get_node("gemini_env:new").is_none());
        assert_gemini_grant(&engine, gemini_request("tenant")).await;
        assert!(
            !port
                .state
                .lock()
                .scope_accounts
                .contains_key("gemini_env:new")
        );
        port.state.lock().owners_res = Ok(vec![
            ("known".into(), "tenant".into()),
            ("new".into(), "other".into()),
        ]);
        assert!(ctrl.sync_topology("metadata_wake").await);
        let snap = engine.config_snapshot();
        assert_eq!(
            snap.get_node("gemini_env:new").unwrap().owner_id.as_deref(),
            Some("other")
        );
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[tokio::test]
    async fn forced_list_timeout_revokes_access_on_disable_and_tenant_transfer() {
        let tmp = std::env::temp_dir().join(format!("topology-revoke-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();
        let port = Arc::new(MockTopologyPort {
            state: Mutex::new(MockTopologyState::healthy_with(
                vec![make_test_gemini_env("move"), make_test_gemini_env("off")],
                vec![
                    ("move".into(), "old".into()),
                    ("off".into(), "other".into()),
                ],
                None,
            )),
        });
        let (ctrl, engine) = make_test_controller(&tmp, port.clone(), 20);
        assert!(ctrl.sync_topology("startup").await);
        assert!(engine.acquire(gemini_request("old")).await.is_ok());
        assert!(engine.acquire(gemini_request("other")).await.is_ok());
        {
            let mut state = port.state.lock();
            state.owners_res = Ok(vec![
                ("move".into(), "new".into()),
                ("off".into(), "other".into()),
            ]);
            state.prefs_res = Ok(Some(serde_json::json!({"off":{"schedulable":false}})));
            state.gemini_fetch = GeminiHostListFetch::TransientError("timeout");
        }
        assert!(ctrl.sync_topology("resync_wake").await);
        assert!(engine.acquire(gemini_request("old")).await.is_err());
        assert!(engine.acquire(gemini_request("other")).await.is_err());
        assert!(engine.acquire(gemini_request("new")).await.is_err());
        assert!(
            !port
                .state
                .lock()
                .scope_accounts
                .contains_key("gemini_env:move")
        );
        assert!(
            engine
                .live_snapshot()
                .nodes
                .iter()
                .any(|n| n.node_key == "gemini_env:off" && !n.schedulable)
        );
        ctrl.inner
            .gemini_host
            .lock()
            .inventory
            .last
            .as_mut()
            .unwrap()
            .0 -= GEMINI_HOST_LIST_MAX_AGE;
        ctrl.tick().await;
        assert!(engine.config_snapshot().raw.nodes.is_empty());
        assert!(engine.config_snapshot().raw.gemini_inventory_unavailable);
        assert!(engine.acquire(gemini_request("new")).await.is_err());
        port.state.lock().gemini_fetch = GeminiHostListFetch::Loaded(GeminiHostListView {
            environments: vec![make_test_gemini_env("move"), make_test_gemini_env("off")],
            payload_mode_subscription: false,
            oauth_runtime_issue: false,
        });
        ctrl.inner.gemini_host.lock().next_retry_at_ms = 1;
        ctrl.tick().await;
        assert!(!engine.config_snapshot().raw.gemini_inventory_unavailable);
        assert!(engine.acquire(gemini_request("old")).await.is_err());
        assert!(engine.acquire(gemini_request("new")).await.is_ok());
        assert!(engine.acquire(gemini_request("other")).await.is_err());
        port.state.lock().gemini_fetch = GeminiHostListFetch::SocketAbsent;
        for _ in 0..2 {
            ctrl.tick().await;
            assert!(engine.config_snapshot().raw.nodes.is_empty());
            assert!(engine.config_snapshot().raw.gemini_inventory_unavailable);
        }
        port.state.lock().gemini_fetch = GeminiHostListFetch::Loaded(GeminiHostListView {
            environments: vec![],
            payload_mode_subscription: false,
            oauth_runtime_issue: false,
        });
        ctrl.tick().await;
        assert!(!engine.config_snapshot().raw.gemini_inventory_unavailable);
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[tokio::test]
    async fn stale_inventory_intersects_pools_and_retry_alone_revokes_members() {
        let tmp = std::env::temp_dir().join(format!("topology-pools-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();
        let mut shared = make_test_gemini_env("shared");
        shared["max_concurrency"] = Value::from(1);
        let port = Arc::new(MockTopologyPort {
            state: Mutex::new(MockTopologyState::healthy_with(
                vec![shared.clone()],
                vec![("shared".into(), "tenant".into())],
                None,
            )),
        });
        let pool = |id: &str| {
            serde_json::json!({
                "id": id, "enabled": true, "provider_scope": "google",
                "members": [{"node_type":"gemini_env", "node_id":"shared", "enabled":true}]
            })
        };
        let request = |id: &str| {
            let mut req = gemini_request("tenant");
            req.origin_pool_id = id.into();
            req.api_key_scope.allowed_pool_ids = vec![id.into()];
            req
        };
        let mut disabled = pool("disabled");
        disabled["enabled"] = Value::Bool(false);
        port.state.lock().pools_res = Ok(vec![pool("keep"), pool("old"), pool("drop"), disabled]);
        let (ctrl, engine) = make_test_controller(&tmp, port.clone(), 20);
        assert!(ctrl.sync_topology("startup").await);
        assert_gemini_grant(&engine, request("old")).await;
        {
            let mut state = port.state.lock();
            state.pools_res = Ok(vec![
                pool("keep"),
                pool("old"),
                pool("drop"),
                pool("disabled"),
                pool("new"),
            ]);
            state.gemini_fetch = GeminiHostListFetch::TransientError("timeout");
        }
        assert!(ctrl.sync_topology("resync_wake").await);
        assert!(engine.acquire(request("new")).await.is_err());
        assert!(engine.acquire(request("disabled")).await.is_err());
        assert_gemini_grant(&engine, request("keep")).await;
        let mut old = pool("old");
        old["members"] = serde_json::json!([]);
        port.state.lock().pools_res = Ok(vec![
            pool("keep"),
            old.clone(),
            pool("drop"),
            pool("disabled"),
            pool("new"),
        ]);
        assert!(!ctrl.inner.config_retry.lock().dirty);
        ctrl.inner.gemini_host.lock().next_retry_at_ms = 1;
        ctrl.tick().await;
        assert!(engine.acquire(request("old")).await.is_err());
        assert!(engine.acquire(request("new")).await.is_err());
        assert!(
            engine
                .config_snapshot()
                .get_pool("old")
                .unwrap()
                .members
                .is_empty()
        );
        assert_eq!(
            engine
                .config_snapshot()
                .get_pool("drop")
                .unwrap()
                .members
                .len(),
            1
        );
        // A whole pool disappearing is also a revocation, even during backoff.
        port.state.lock().pools_res = Ok(vec![pool("keep"), old, pool("disabled"), pool("new")]);
        ctrl.tick().await;
        assert!(engine.config_snapshot().get_pool("drop").is_none());
        assert!(engine.acquire(request("drop")).await.is_err());
        port.state.lock().pools_res = Ok(vec![
            pool("keep"),
            pool("old"),
            pool("disabled"),
            pool("new"),
        ]);
        ctrl.tick().await;
        assert!(engine.acquire(request("old")).await.is_err());
        assert_eq!(port.state.lock().gemini_fetch_count, 3);
        port.state.lock().gemini_fetch = GeminiHostListFetch::Loaded(GeminiHostListView {
            environments: vec![shared],
            payload_mode_subscription: false,
            oauth_runtime_issue: false,
        });
        ctrl.inner.gemini_host.lock().next_retry_at_ms = 1;
        ctrl.tick().await;
        assert_eq!(port.state.lock().gemini_fetch_count, 4);
        assert!(ctrl.inner.gemini_host.lock().pending_retry().is_none());
        assert!(
            engine
                .config_snapshot()
                .pools_for_node("gemini_env:shared")
                .iter()
                .any(|pool| pool == "new")
        );
        assert_gemini_grant(&engine, request("new")).await;
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[tokio::test]
    async fn stale_inventory_keeps_node_model_gate_after_peer_removal() {
        let tmp = std::env::temp_dir().join(format!("topology-models-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();
        let mut flash = make_test_gemini_env("flash");
        flash["models"] = serde_json::json!(["gemini-2.5-flash"]);
        let mut both = make_test_gemini_env("pro");
        both["models"] = serde_json::json!(["gemini-2.5-pro", "gemini-2.5-flash"]);
        let port = Arc::new(MockTopologyPort {
            state: Mutex::new(MockTopologyState::healthy_with(
                vec![both, flash.clone()],
                vec![("pro".into(), "a".into()), ("flash".into(), "b".into())],
                None,
            )),
        });
        let (ctrl, engine) = make_test_controller(&tmp, port.clone(), 20);
        let flash_request = |owner: &str| {
            let mut request = gemini_request(owner);
            request.model = "gemini-2.5-flash".into();
            request
        };
        assert!(ctrl.sync_topology("startup").await);
        assert_gemini_grant(&engine, flash_request("a")).await;
        // With the same membership a normal tick can narrow the live allowlist
        // without rebuilding the original (wildcard) config.
        port.state.lock().gemini_fetch = GeminiHostListFetch::Loaded(GeminiHostListView {
            environments: vec![make_test_gemini_env("pro"), flash],
            payload_mode_subscription: false,
            oauth_runtime_issue: false,
        });
        ctrl.tick().await;
        assert!(engine.acquire(flash_request("a")).await.is_err());
        assert_gemini_grant(&engine, flash_request("b")).await;
        {
            let mut state = port.state.lock();
            state.owners_res = Ok(vec![
                ("pro".into(), "a".into()),
                ("flash".into(), "c".into()),
            ]);
            state.gemini_fetch = GeminiHostListFetch::TransientError("timeout");
        }
        assert!(ctrl.sync_topology("resync_wake").await);
        assert!(
            engine
                .config_snapshot()
                .get_node("gemini_env:flash")
                .is_none()
        );
        assert!(engine.acquire(flash_request("a")).await.is_err());
        assert_gemini_grant(&engine, gemini_request("a")).await;
        ctrl.inner.pushed.lock().reset();
        ctrl.tick().await;
        assert!(engine.acquire(flash_request("a")).await.is_err());
        assert!(
            !engine
                .config_snapshot()
                .get_node("gemini_env:pro")
                .unwrap()
                .model_allowlist
                .is_empty()
        );
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[tokio::test]
    async fn stale_inventory_intersects_pool_models_on_wake_and_retry() {
        const PRO: &str = "gemini-2.5-pro";
        const FLASH: &str = "gemini-2.5-flash";
        let tmp =
            std::env::temp_dir().join(format!("topology-pool-models-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();
        let mut env = make_test_gemini_env("both");
        env["models"] = serde_json::json!([PRO, FLASH]);
        let port = Arc::new(MockTopologyPort {
            state: Mutex::new(MockTopologyState::healthy_with(
                vec![env.clone()],
                vec![("both".into(), "tenant".into())],
                None,
            )),
        });
        let set_models = |models: &[&str]| {
            port.state.lock().pools_res = Ok(vec![serde_json::json!({
                "id": "pool", "provider_scope": "google", "allowed_models": models,
                "members": [{"node_type":"gemini_env", "node_id":"both"}]
            })]);
        };
        let request = |model: &str| {
            let mut req = gemini_request("tenant");
            req.origin_pool_id = "pool".into();
            req.api_key_scope.allowed_pool_ids = vec!["pool".into()];
            req.model = model.into();
            req
        };
        set_models(&[PRO]);
        let (ctrl, engine) = make_test_controller(&tmp, port.clone(), 20);
        assert!(ctrl.sync_topology("startup").await);
        assert!(engine.acquire(request(FLASH)).await.is_err());
        port.state.lock().gemini_fetch = GeminiHostListFetch::TransientError("timeout");
        assert!(ctrl.sync_topology("resync_wake").await);
        for models in [&[PRO, FLASH][..], &[], &["*"]] {
            set_models(models);
            assert!(ctrl.sync_topology("metadata_wake").await);
            assert!(engine.acquire(request(FLASH)).await.is_err());
        }
        assert_gemini_grant(&engine, request(PRO)).await;
        set_models(&[PRO, FLASH]);
        port.state.lock().gemini_fetch = GeminiHostListFetch::Loaded(GeminiHostListView {
            environments: vec![env],
            payload_mode_subscription: false,
            oauth_runtime_issue: false,
        });
        ctrl.inner.gemini_host.lock().next_retry_at_ms = 1;
        ctrl.tick().await;
        assert_gemini_grant(&engine, request(FLASH)).await;

        port.state.lock().gemini_fetch = GeminiHostListFetch::TransientError("timeout");
        assert!(ctrl.sync_topology("resync_wake").await);
        set_models(&[PRO]);
        ctrl.inner.gemini_host.lock().next_retry_at_ms = 1;
        ctrl.tick().await;
        assert!(engine.acquire(request(FLASH)).await.is_err());
        assert_gemini_grant(&engine, request(PRO)).await;
        // Disjoint restrictions must not serialize as the empty (unrestricted) list.
        set_models(&[FLASH]);
        ctrl.tick().await;
        assert!(engine.acquire(request(PRO)).await.is_err());
        assert!(engine.acquire(request(FLASH)).await.is_err());
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[tokio::test]
    async fn first_telemetry_decode_error_blocks_admission_and_oversized_limit_preserves_manual_off()
     {
        let tmp = std::env::temp_dir().join(format!("topology-decode-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();
        std::fs::create_dir_all(tmp.join("data/run")).unwrap();
        let load = tmp.join("data/run/handover-load.json");
        let oversized = u64::from(u32::MAX) + 1;
        std::fs::write(
            &load,
            serde_json::json!({"at":current_epoch_ms(),"load":{"vms":{"off":oversized}}})
                .to_string(),
        )
        .unwrap();
        let mut env = make_test_gemini_env("off");
        env["runtime_max_concurrency"] = Value::from(oversized);
        let port = Arc::new(MockTopologyPort {
            state: Mutex::new(MockTopologyState::healthy_with(
                vec![env],
                vec![],
                Some(serde_json::json!({"off":{"schedulable":false}})),
            )),
        });
        let (ctrl, engine) = make_test_controller(&tmp, port, 20);
        assert!(!ctrl.sync_topology("startup").await);
        assert!(ctrl.inner.config_retry.lock().dirty);
        assert!(matches!(
            engine.acquire(gemini_request("__platform__")).await,
            Err(scheduler_proto::ScheduleError::NotBootstrapped)
        ));
        std::fs::remove_file(load).unwrap();
        assert!(ctrl.sync_topology("config_sync_retry").await);
        let live = engine.live_snapshot();
        assert!(!live.nodes[0].schedulable);
        assert_eq!(
            live.nodes[0].unschedulable_reason.as_deref(),
            Some("manual_off")
        );
        let pushed = ctrl.inner.pushed.lock().by_key["gemini_env:off"].clone();
        let update: NodeTelemetryUpdate = serde_json::from_str(&pushed).unwrap();
        assert_eq!(update.runtime_max_concurrency, Some(Some(u32::MAX)));
        std::fs::remove_dir_all(tmp).unwrap();
    }

    /// The kernel limit follows the Google host: gone with an older host, kept while the
    /// list cannot be read.
    #[tokio::test]
    async fn extra_seats_follow_the_kernel_limit_the_google_host_reports() {
        use scheduler_proto::ipc::StickyOverflowLimit as Limit;
        let tmp = std::env::temp_dir().join(format!("topology-limit-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();
        let listed = |limit: Option<u32>| {
            let mut env = make_test_gemini_env("g");
            env["max_concurrency"] = Value::from(1);
            if let Some(limit) = limit {
                env["runtime_max_concurrency"] = Value::from(limit);
            }
            GeminiHostListFetch::Loaded(GeminiHostListView {
                environments: vec![env],
                payload_mode_subscription: false,
                oauth_runtime_issue: false,
            })
        };
        let port = Arc::new(MockTopologyPort {
            state: Mutex::new(MockTopologyState::healthy_with(
                vec![],
                vec![("g".into(), "tenant".into())],
                None,
            )),
        });
        port.state.lock().gemini_fetch = listed(None);
        let (ctrl, engine) = make_test_controller(&tmp, port.clone(), 20);
        assert!(ctrl.sync_topology("startup").await);
        let seats = || {
            let live = engine.live_snapshot();
            let node = &live.nodes[0];
            (
                node.effective_max_concurrency,
                node.sticky_overflow_usable,
                node.sticky_overflow_limit,
            )
        };
        let old_host = (1, 0, Some(Limit::KernelNotReloaded));
        assert_eq!(seats(), old_host);
        for (fetch, want) in [
            (listed(Some(2)), (1, 1, None)),
            (GeminiHostListFetch::TransientError("timeout"), (1, 1, None)),
            (listed(Some(2)), (1, 1, None)),
            (listed(None), old_host),
            (GeminiHostListFetch::TransientError("timeout"), old_host),
            (listed(Some(2)), (1, 1, None)),
        ] {
            port.state.lock().gemini_fetch = fetch;
            assert!(ctrl.sync_topology("resync_wake").await);
            assert_eq!(seats(), want);
        }
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[tokio::test]
    async fn forced_list_timeout_removes_deleted_environment_without_reopening_disabled_slot() {
        let tmp = std::env::temp_dir().join(format!("topology-timeout-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();
        let port = Arc::new(MockTopologyPort {
            state: Mutex::new(MockTopologyState::healthy_with(
                vec![
                    make_test_gemini_env("gone"),
                    make_test_gemini_env("disabled"),
                ],
                vec![
                    ("gone".into(), "tenant".into()),
                    ("disabled".into(), "tenant".into()),
                ],
                Some(serde_json::json!({"disabled":{"schedulable":false}})),
            )),
        });
        let (ctrl, engine) = make_test_controller(&tmp, port.clone(), 20);
        assert!(ctrl.sync_topology("startup").await);
        {
            let mut state = port.state.lock();
            state.owners_res = Ok(vec![("disabled".into(), "tenant".into())]);
            state.prefs_res = Ok(None);
            state.gemini_fetch = GeminiHostListFetch::TransientError("timeout");
        }
        assert!(ctrl.sync_topology("resync_wake").await);
        assert!(ctrl.sync_topology("metadata_wake").await);
        ctrl.inner.config_retry.lock().retry_at_ms = 0;
        ctrl.tick().await;
        assert_eq!(port.state.lock().gemini_fetch_count, 2);
        assert!(
            engine
                .config_snapshot()
                .get_node("gemini_env:gone")
                .is_none()
        );
        assert!(
            !port
                .state
                .lock()
                .scope_accounts
                .contains_key("gemini_env:gone")
        );
        assert!(
            engine
                .acquire(gemini_request("__platform__"))
                .await
                .is_err()
        );
        assert!(
            engine
                .live_snapshot()
                .nodes
                .iter()
                .any(|n| n.node_key == "gemini_env:disabled" && !n.schedulable)
        );
        let mut disabled = make_test_gemini_env("disabled");
        disabled["enabled"] = Value::Bool(false);
        port.state.lock().gemini_fetch = GeminiHostListFetch::Loaded(GeminiHostListView {
            environments: vec![disabled],
            payload_mode_subscription: false,
            oauth_runtime_issue: false,
        });
        ctrl.inner.gemini_host.lock().next_retry_at_ms = 1;
        ctrl.tick().await;
        assert!(!ctrl.inner.config_retry.lock().dirty);
        assert!(
            !port
                .state
                .lock()
                .scope_accounts
                .contains_key("gemini_env:gone")
        );
        assert!(
            !engine
                .config_snapshot()
                .raw
                .nodes
                .iter()
                .any(|n| n.node_id == "gone" || (n.node_id == "disabled" && n.enabled))
        );
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[tokio::test]
    async fn explicit_resync_reloads_deleted_environment_during_host_backoff() {
        let tmp = std::env::temp_dir().join(format!("topology-wake-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();
        let port = Arc::new(MockTopologyPort {
            state: Mutex::new(MockTopologyState::healthy_with(
                vec![make_test_gemini_env("gone")],
                vec![("gone".into(), "tenant".into())],
                None,
            )),
        });
        let (ctrl, engine) = make_test_controller(&tmp, port.clone(), 20);
        assert!(ctrl.sync_topology("startup").await);
        assert!(
            port.state
                .lock()
                .scope_accounts
                .contains_key("gemini_env:gone")
        );
        port.state.lock().gemini_fetch = GeminiHostListFetch::TransientError("timeout");
        ctrl.tick().await;
        assert!(ctrl.inner.gemini_host.lock().pending_retry().is_some());
        {
            let mut state = port.state.lock();
            state.owners_res = Ok(Vec::new());
            state.gemini_fetch = GeminiHostListFetch::Loaded(GeminiHostListView {
                environments: Vec::new(),
                payload_mode_subscription: false,
                oauth_runtime_issue: false,
            });
        }
        assert!(ctrl.sync_topology("resync_wake").await);
        assert!(ctrl.inner.gemini_host.lock().pending_retry().is_none());
        assert!(
            !port
                .state
                .lock()
                .scope_accounts
                .contains_key("gemini_env:gone")
        );
        assert!(
            !engine
                .config_snapshot()
                .raw
                .nodes
                .iter()
                .any(|n| n.node_key.as_str() == "gemini_env:gone")
        );
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[tokio::test]
    async fn p1_2_config_dirty_retry_not_starved_by_gemini_backoff_and_respects_backoff() {
        let tmp = std::env::temp_dir().join(format!(
            "kin-topo-p12-{}-{}",
            std::process::id(),
            current_epoch_ms()
        ));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();

        let port = Arc::new(MockTopologyPort {
            state: Mutex::new(MockTopologyState::healthy_with(
                vec![make_test_gemini_env("g-1")],
                vec![("g-1".into(), "owner-1".into())],
                None,
            )),
        });
        let (ctrl, engine) = make_test_controller(&tmp, Arc::clone(&port), 20);

        // 1. Healthy startup sync (gemini_fetch_count = 1).
        assert!(ctrl.sync_topology("startup").await);
        assert_eq!(port.state.lock().gemini_fetch_count, 1);
        let ver1 = engine.config_snapshot().config_version();

        // 2. Both PG (pools/owners) AND Gemini fail -> sets independent `config_retry.dirty = true`
        //    (retry in 20ms) AND Gemini backoff (`5_000ms` in the future).
        {
            let mut st = port.state.lock();
            st.pools_res = Err("pg blip".into());
            st.gemini_fetch = GeminiHostListFetch::TransientError("connect");
        }
        assert!(!ctrl.sync_topology("metadata_wake").await);
        assert_eq!(port.state.lock().gemini_fetch_count, 2);
        assert!(ctrl.inner.config_retry.lock().dirty);
        assert!(ctrl.inner.gemini_host.lock().pending_retry().is_some());

        // 3. PG recovers with updated owner (zero `drift.rs` node-list drift) while Gemini STILL
        //    fails. After 30ms `config_retry` is due while Gemini 5s backoff is NOT due!
        {
            let mut st = port.state.lock();
            st.pools_res = Ok(Vec::new());
            st.owners_res = Ok(vec![("g-1".into(), "owner-2".into())]);
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        ctrl.tick().await;

        // Config rebuild MUST have run & revoked the old grant WITHOUT any external wake, AND
        // WITHOUT issuing an early Gemini `/list` probe during Gemini's 5s backoff!
        assert!(
            !ctrl.inner.config_retry.lock().dirty,
            "P1-2: config_dirty must be cleared after scheduled config retry succeeds"
        );
        let snap2 = engine.config_snapshot();
        assert!(
            snap2.config_version() > ver1,
            "P1-2: scheduled config retry must rebuild & apply ConfigSnapshot even while Gemini fails"
        );
        assert!(snap2.get_node("gemini_env:g-1").is_none());
        assert!(engine.acquire(gemini_request("owner-2")).await.is_err());
        assert_eq!(
            port.state.lock().gemini_fetch_count,
            2,
            "P1-2: config retry must respect active Gemini host backoff and NOT force an early /list"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn p2_1_slow_tick_then_promotion_and_drift_reuse_fresh_view_within_budget() {
        let tmp = std::env::temp_dir().join(format!(
            "kin-topo-p21-{}-{}",
            std::process::id(),
            current_epoch_ms()
        ));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();

        let port = Arc::new(MockTopologyPort {
            state: Mutex::new(MockTopologyState::healthy_with(
                vec![make_test_gemini_env("g-1")],
                vec![("g-1".into(), "owner-1".into())],
                None,
            )),
        });
        let (ctrl, engine) = make_test_controller(&tmp, Arc::clone(&port), 20);

        // Initial startup sync (fetch #1).
        assert!(ctrl.sync_topology("startup").await);
        assert_eq!(port.state.lock().gemini_fetch_count, 1);

        // Slow-success tick discovers a second Gemini env (`g-2`) triggering a drift rebuild
        // inside the same `tick()`. Drift rebuild MUST reuse the fresh view (fetch #2 total, NOT #3!).
        {
            let mut st = port.state.lock();
            st.gemini_delay = Duration::from_millis(80);
            st.gemini_fetch = GeminiHostListFetch::Loaded(GeminiHostListView {
                environments: vec![make_test_gemini_env("g-1"), make_test_gemini_env("g-2")],
                payload_mode_subscription: false,
                oauth_runtime_issue: false,
            });
            st.owners_res = Ok(vec![
                ("g-1".into(), "owner-1".into()),
                ("g-2".into(), "owner-1".into()),
            ]);
        }
        ctrl.tick().await;
        assert_eq!(
            engine.config_snapshot().raw.nodes.len(),
            2,
            "drift rebuild must apply newly discovered g-2"
        );
        assert_eq!(
            port.state.lock().gemini_fetch_count,
            2,
            "P2-1: drift rebuild immediately after tick gather must reuse fresh view (no 2nd /list)"
        );

        // Immediate `SIGUSR2` promotion sync right after the slow-success tick MUST also reuse
        // the fresh host view without issuing another `/list` probe!
        assert!(
            ctrl.sync_topology_with_policy("sigusr2_pre_hydrate", GeminiFetchPolicy::Promotion)
                .await
        );
        assert_eq!(
            port.state.lock().gemini_fetch_count,
            2,
            "P2-1: promotion right after slow-success tick must reuse fresh view without a 2nd /list"
        );

        // When cache is stale (expired freshness window), Promotion fetches with timeout capped
        // to `PROMOTION_GEMINI_HOST_LIST_TIMEOUT` (<= 5s).
        ctrl.inner.gemini_host.lock().last_loaded_at = None;
        assert!(
            ctrl.sync_topology_with_policy("sigusr2_pre_hydrate", GeminiFetchPolicy::Promotion)
                .await
        );
        assert_eq!(port.state.lock().gemini_fetch_count, 3);
        let promo_timeout = port
            .state
            .lock()
            .last_gemini_timeout
            .expect("promotion must pass explicit timeout");
        assert!(
            promo_timeout <= PROMOTION_GEMINI_HOST_LIST_TIMEOUT,
            "P2-1: promotion timeout {promo_timeout:?} must be <= {PROMOTION_GEMINI_HOST_LIST_TIMEOUT:?}"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn proxy_readiness_follows_the_slot_across_pool_changes() {
        let tmp = std::env::temp_dir().join(format!("topology-exit-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();
        std::fs::write(
            tmp.join("vms/vm-test.json"),
            serde_json::json!({
                "id":"vm-test", "platform":"codex", "status":"running", "codex":{},
                "proxy":{"id":"px-local", "host":"local", "scheme":"local"}
            })
            .to_string(),
        )
        .unwrap();
        let port = Arc::new(MockTopologyPort {
            state: Mutex::new(MockTopologyState::healthy_with(vec![], vec![], None)),
        });
        let (ctrl, _) = make_test_controller(&tmp, Arc::clone(&port), 20);
        let local = serde_json::json!({"id":"px-local", "enabled":1, "status":"ok"});
        let mut ready = Vec::new();
        for rows in [
            vec![local.clone()],
            vec![serde_json::json!({"id":"px-local", "enabled":0, "status":"dead"})],
            vec![serde_json::json!({"id":"px-other", "enabled":1, "bound_vm_id":"vm-test"})],
            vec![],
            vec![local],
        ] {
            port.state.lock().proxies_res = Ok(rows);
            assert!(ctrl.sync_topology("resync_wake").await);
            let pushed = ctrl.inner.pushed.lock().by_key["codex_vm:vm-test"].clone();
            let update: NodeTelemetryUpdate = serde_json::from_str(&pushed).unwrap();
            ready.push(update.proxy_ready.unwrap());
        }
        std::fs::remove_dir_all(tmp).unwrap();
        assert_eq!(ready, [true, false, false, false, true]);
    }

    #[tokio::test]
    async fn round15_daily_used_err_preserves_baseline_and_recovers() {
        let tmp = std::env::temp_dir().join(format!(
            "kin-topo-r15-daily-{}-{}",
            std::process::id(),
            current_epoch_ms()
        ));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();
        std::fs::write(
            tmp.join("vms").join("vm-daily.json"),
            serde_json::to_vec(&serde_json::json!({
                "id": "vm-daily",
                "name": "vm-daily",
                "platform": "codex",
                "status": "running",
                "enabled": true,
                "proxy_cli_enabled": true,
                "proxy": { "id": "px-1", "url": "socks5://127.0.0.1:1080", "enabled": true },
                "codex": {}
            }))
            .unwrap(),
        )
        .unwrap();

        let mut initial_daily = HashMap::new();
        initial_daily.insert("codex_vm:vm-daily".to_owned(), 2u32);
        let mut st = MockTopologyState::healthy_with(Vec::new(), Vec::new(), None);
        // Codex: Claude's daily count is owned by the Rust dataplane, so only the Codex
        // telemetry carries the PG reading.
        st.routing_raw = serde_json::json!({
            "quota": { "daily_session_gate": { "enabled": true, "reset_timezone": "UTC" } },
            "codex": { "quota": { "daily_session_limit": 2 } }
        });
        st.daily_used_res = Ok(initial_daily);
        let port = Arc::new(MockTopologyPort {
            state: Mutex::new(st),
        });
        let (ctrl, engine) = make_test_controller(&tmp, Arc::clone(&port), 20);

        let is_daily_blocked = |eng: &SchedulerEngine| {
            eng.live_snapshot()
                .nodes
                .into_iter()
                .find(|n| n.node_key.as_str() == "codex_vm:vm-daily")
                .map(|n| {
                    n.restrict_reasons
                        .contains(&scheduler_proto::RestrictReason::NewSessionsBlocked)
                })
        };

        // 1. Initial sync establishes daily_sessions_used = 2 (at tier limit 2 -> NewSessionsBlocked).
        assert!(ctrl.sync_topology("startup").await);
        let ver1 = engine.config_snapshot().config_version();
        assert_eq!(
            is_daily_blocked(&engine),
            Some(true),
            "baseline daily_sessions_used=2 at limit=2 must restrict new sessions"
        );

        // 2. `daily_used_res` fails on both direct sync and periodic tick -> MUST fail closed:
        //    NEVER synthesize `daily_sessions_used = Some(0)` over the live telemetry baseline,
        //    preserve config version, and schedule independent config retry!
        port.state.lock().daily_used_res = Err("pg daily_used timeout".into());
        assert!(!ctrl.sync_topology("resync_wake").await);
        assert!(ctrl.inner.config_retry.lock().dirty);
        assert_eq!(engine.config_snapshot().config_version(), ver1);
        assert_eq!(
            is_daily_blocked(&engine),
            Some(true),
            "daily_used_res Err must NOT overwrite telemetry_baseline with 0"
        );

        // Clear dirty briefly to also prove `tick()` fails closed on `daily_used_res` Err.
        ctrl.inner.config_retry.lock().clear();
        ctrl.tick().await;
        assert!(ctrl.inner.config_retry.lock().dirty);
        assert_eq!(engine.config_snapshot().config_version(), ver1);
        assert_eq!(
            is_daily_blocked(&engine),
            Some(true),
            "tick() on daily_used_res Err must preserve existing daily baseline"
        );

        // 3. Recovery with updated usage (`1 < limit 2`) clears dirty via config retry and applies cleanly.
        let mut recovered_daily = HashMap::new();
        recovered_daily.insert("codex_vm:vm-daily".to_owned(), 1u32);
        port.state.lock().daily_used_res = Ok(recovered_daily);
        tokio::time::sleep(Duration::from_millis(30)).await;
        ctrl.tick().await;
        assert!(!ctrl.inner.config_retry.lock().dirty);
        assert!(engine.config_snapshot().config_version() > ver1);
        assert_eq!(
            is_daily_blocked(&engine),
            Some(false),
            "recovery after daily_used_res Err must apply updated daily usage"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn round15_cluster_node_ids_err_preserves_offline_and_recovers() {
        let tmp = std::env::temp_dir().join(format!(
            "kin-topo-r15-cluster-{}-{}",
            std::process::id(),
            current_epoch_ms()
        ));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();
        std::fs::write(
            tmp.join("vms").join("vm-remote.json"),
            serde_json::to_vec(&serde_json::json!({
                "id": "vm-remote",
                "name": "vm-remote",
                "platform": "claude",
                "status": "running",
                "enabled": true,
                "node_id": "node-remote-1",
                "proxy_cli_enabled": true,
                "proxy": { "id": "px-1", "url": "socks5://127.0.0.1:1080", "enabled": true },
                "claude": { "account_uuid": "acct-remote-1" }
            }))
            .unwrap(),
        )
        .unwrap();

        let mut st = MockTopologyState::healthy_with(Vec::new(), Vec::new(), None);
        // `node-remote-1` is not registered in PG `cluster_nodes` -> offline when no ClusterManager attached.
        st.cluster_nodes_res = Ok(HashSet::new());
        let port = Arc::new(MockTopologyPort {
            state: Mutex::new(st),
        });
        let (ctrl, engine) = make_test_controller(&tmp, Arc::clone(&port), 20);

        let remote_gate = |eng: &SchedulerEngine| {
            eng.live_snapshot()
                .nodes
                .into_iter()
                .find(|n| n.node_key.as_str() == "claude_vm:vm-remote")
                .map(|n| (n.schedulable, n.unschedulable_reason.map(|s| s.to_string())))
        };

        // 1. Initial sync marks remote slot on unregistered cluster node as `node_offline`.
        assert!(ctrl.sync_topology("startup").await);
        let ver1 = engine.config_snapshot().config_version();
        assert_eq!(
            remote_gate(&engine),
            Some((false, Some("node_offline".to_owned()))),
            "remote slot on unregistered cluster node must start unschedulable (node_offline)"
        );

        // 2. `cluster_nodes_res` fails on both direct sync and tick -> MUST fail closed:
        //    NEVER clear offline cluster status to reachable/online, and schedule config retry!
        port.state.lock().cluster_nodes_res = Err("pg cluster_nodes timeout".into());
        assert!(!ctrl.sync_topology("resync_wake").await);
        assert!(ctrl.inner.config_retry.lock().dirty);
        assert_eq!(engine.config_snapshot().config_version(), ver1);
        assert_eq!(
            remote_gate(&engine),
            Some((false, Some("node_offline".to_owned()))),
            "cluster_nodes_res Err must NOT clear offline remote node status"
        );

        ctrl.inner.config_retry.lock().clear();
        ctrl.tick().await;
        assert!(ctrl.inner.config_retry.lock().dirty);
        assert_eq!(engine.config_snapshot().config_version(), ver1);
        assert_eq!(
            remote_gate(&engine),
            Some((false, Some("node_offline".to_owned()))),
            "tick() on cluster_nodes_res Err must preserve offline remote node status"
        );

        // 3. Recovery with `node-remote-1` registered clears dirty via config retry and applies cleanly.
        let mut registered = HashSet::new();
        registered.insert("node-remote-1".to_owned());
        port.state.lock().cluster_nodes_res = Ok(registered);
        tokio::time::sleep(Duration::from_millis(30)).await;
        ctrl.tick().await;
        assert!(!ctrl.inner.config_retry.lock().dirty);
        assert!(engine.config_snapshot().config_version() > ver1);
        assert_eq!(
            remote_gate(&engine),
            Some((true, None)),
            "recovery after cluster_nodes_res Err must apply registered remote node status"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn in_flight_topology_preserves_newer_plugin_restriction_and_recovery() {
        let mut state = PushedTelemetryState::default();
        for (degraded, restricted) in [(true, false), (true, true), (false, false)] {
            state
                .degraded_changes
                .insert("codex_vm:a".into(), (degraded, restricted));
            state.reset();
            let stale = serde_json::json!({
                "node_key": "codex_vm:a", "openai_degraded_restricted": !restricted
            });
            let selected = state.select(vec![stale], 1, false);
            assert_eq!(selected[0]["openai_degraded"], degraded);
            assert_eq!(selected[0]["openai_degraded_restricted"], restricted);
        }
    }

    #[tokio::test]
    async fn real_pg18_topology_load_pg_all_12_queries_succeed_and_sync() {
        let Some(base_url) = gateway_store::test_pg_url() else {
            eprintln!(
                "skipping real_pg18_topology_load_pg_all_12_queries_succeed_and_sync: VM2API_TEST_PG_URL unset"
            );
            return;
        };

        let schema = format!("topo_pg18_{}_{}", std::process::id(), current_epoch_ms());
        let tmp = std::env::temp_dir().join(format!("kin-topo-pg18-{schema}"));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();
        std::fs::write(tmp.join("routing.json"), b"{}").unwrap();
        std::fs::write(
            tmp.join("vms").join("vm-pg18.json"),
            serde_json::to_vec(&serde_json::json!({
                "id": "vm-pg18",
                "name": "vm-pg18",
                "platform": "claude",
                "status": "running",
                "enabled": true,
                "node_id": "node-pg18-1",
                "proxy_cli_enabled": true,
                "proxy": { "id": "px-pg18-1", "url": "socks5://127.0.0.1:1080", "enabled": true },
                "claude": { "account_uuid": "acct-pg18-1" }
            }))
            .unwrap(),
        )
        .unwrap();

        std::fs::write(tmp.join("vms/vm-codex-pg18.json"),
            br#"{"id":"vm-codex-pg18","platform":"openai","status":"running","codex":{},"policy":{"priority":10}}"#).unwrap();
        let admin = gateway_store::build_pg_pool(&base_url, 2).expect("build admin pg pool");
        admin
            .get()
            .await
            .expect("connect admin pg")
            .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
            .await
            .expect("create isolated schema");

        let sep = if base_url.contains('?') { '&' } else { '?' };
        let url = format!("{base_url}{sep}options=-csearch_path%3D{schema}");

        let body_res: Result<(), String> = async {
            let store_cfg = gateway_store::StoreConfig {
                db_driver: DbBackend::Postgres,
                database_url: Some(url.clone()),
                pg_pool_max: 4,
                project_root: tmp.clone(),
                routing_file: tmp.join("routing.json"),
                ..gateway_store::StoreConfig::default()
            };
            let opts = vm2_store::migrations::MigrateOptions {
                source: vm2_store::migrations::MigrationSource::Embedded,
                lock_scope: vm2_store::migrations::LockScope::Schema,
                ..Default::default()
            };
            let applied = vm2_store::migrations::apply_migrations(&store_cfg, &opts)
                .await
                .map_err(|e| format!("apply_migrations failed: {e}"))?;
            // Check names, since other branches used the same version for different DDL.
            let embedded: Vec<String> = vm2_store::migrations::embedded_migrations()
                .map_err(|e| format!("embedded migrations: {e}"))?
                .into_iter()
                .map(|m| m.name)
                .collect();
            let missing: Vec<&String> = embedded
                .iter()
                .filter(|n| !applied.iter().any(|a| a.contains(n.trim_end_matches(".sql"))))
                .collect();
            if !missing.is_empty()
                || !embedded.iter().any(|n| n == "042_api_keys_image_policy.sql")
                || !embedded.iter().any(|n| n == "058_proxies_retired_for.sql")
            {
                return Err(format!(
                    "expected all embedded migrations applied, missing {missing:?} (applied {applied:?})"
                ));
            }
            eprintln!(
                "[pg18] applied {} migrations: {} .. {}",
                applied.len(),
                applied.first().map(String::as_str).unwrap_or(""),
                applied.last().map(String::as_str).unwrap_or("")
            );

            // Seed real rows into EVERY table queried by `StoreTopologyDataPort::load_pg`.
            let seed_pool = gateway_store::build_pg_pool(&url, 2)
                .map_err(|e| format!("seed pool failed: {e}"))?;
            let c = seed_pool
                .get()
                .await
                .map_err(|e| format!("seed client failed: {e}"))?;
            // 042 (`api_keys.key_mode` / `image_billing`) and 058 (`proxies.retired_for`) landed.
            let cols: i64 = c
                .query_one(
                    "SELECT COUNT(*) FROM information_schema.columns \
                     WHERE table_schema = current_schema() AND ( \
                       (table_name = 'api_keys' AND column_name IN ('key_mode', 'image_billing')) \
                       OR (table_name = 'proxies' AND column_name = 'retired_for'))",
                    &[],
                )
                .await
                .map_err(|e| format!("042/058 column probe failed: {e}"))?
                .get(0);
            if cols != 3 {
                return Err(format!("expected 042+058 columns (3), found {cols}"));
            }
            c.batch_execute(
                r#"
                INSERT INTO scheduler_pools (id, slug, name, enabled, created_at, updated_at)
                VALUES ('pool-pg18-1', 'pool-pg18', 'PG18 Pool', 1, '2026-12-19T00:00:00Z', '2026-12-19T00:00:00Z');
                INSERT INTO scheduler_pool_members (pool_id, node_type, node_id, enabled, created_at, updated_at)
                VALUES ('pool-pg18-1', 'claude_vm', 'vm-pg18', 1, '2026-12-19T00:00:00Z', '2026-12-19T00:00:00Z');

                INSERT INTO accounts (id, vm_id, email, name, platform, status, updated_at)
                VALUES ('acct-pg18-1', 'vm-pg18', 'pg18@example.com', 'PG18 Acc', 'claude', 'active', '2026-12-19T00:00:00Z');
                INSERT INTO account_runtime (account_id, vm_id, status, updated_at)
                VALUES ('acct-pg18-1', 'vm-pg18', 'active', '2026-12-19T00:00:00Z');

                INSERT INTO api_endpoints (id, name, base_url, created_at, updated_at)
                VALUES ('ep-pg18-1', 'PG18 Endpoint', 'https://api.example.com', '2026-12-19T00:00:00Z', '2026-12-19T00:00:00Z');
                INSERT INTO api_endpoints (id, name, base_url, max_concurrency, created_at, updated_at)
                VALUES ('ep-pg18-cap', 'PG18 Capped', 'https://api.example.com', 7, '2026-12-19T00:00:00Z', '2026-12-19T00:00:00Z');
                INSERT INTO api_endpoint_keys (id, endpoint_id, api_key, created_at)
                VALUES ('epk-pg18-1', 'ep-pg18-1', 'sk-test-placeholder', '2026-12-19T00:00:00Z');
                INSERT INTO api_endpoint_models (id, endpoint_id, sort, upstream_name, alias)
                VALUES ('epm-pg18-1', 'ep-pg18-1', 1, 'claude-sonnet-4-5', 'claude-sonnet-4-5');

                INSERT INTO codex_slot_runtime (vm_id, email, plan_type, used_5h_pct, updated_at)
                VALUES ('vm-codex-pg18', 'codex@example.com', 'pro', 12.5, '2026-12-19T00:00:00Z');

                INSERT INTO gemini_environment_owners (env_id, owner_user_id, created_at)
                VALUES ('gem-pg18-1', 'owner-pg18-1', '2026-12-19T00:00:00Z');

                INSERT INTO proxies (id, protocol, host, port, status, enabled, name, created_at)
                VALUES ('px-pg18-1', 'socks5', '127.0.0.1', 1080, 'ok', 1, 'PG18 Proxy', '2026-12-19T00:00:00Z');

                INSERT INTO settings (key, value, updated_at) VALUES
                  ('risk_audit_policy', '{"enabled":true}', '2026-12-19T00:00:00Z'),
                  ('proxy_pool_config', '{"ipv6_enabled":false}', '2026-12-19T00:00:00Z'),
                  ('gemini_slot_prefs', '{"gem-pg18-1":{"schedulable":false}}', '2026-12-19T00:00:00Z'),
                  ('credential_health_policy', '{"mode":"shadow"}', '2026-12-19T00:00:00Z');

                INSERT INTO vm_daily_session_creations (platform, account_key, day_key, session_id, vm_id, created_at) VALUES
                  ('anthropic', 'acct-pg18-1', '2026-12-19', 'sess-a-1', 'vm-pg18', 1766102400000),
                  ('anthropic', 'acct-pg18-1', '2026-12-19', 'sess-a-2', 'vm-pg18', 1766102401000),
                  ('openai', 'codex-acct-1', '2026-12-19', 'sess-o-1', 'vm-codex-pg18', 1766102402000);

                INSERT INTO cluster_nodes (id, label, host, port, username, auth_type, host_key_alg, host_key_sha256, created_at, updated_at)
                VALUES ('node-pg18-1', 'PG18 Node', '10.0.0.10', 22, 'root', 'key', 'ssh-ed25519', 'SHA256:test', '2026-12-19T00:00:00Z', '2026-12-19T00:00:00Z');
                "#,
            )
            .await
            .map_err(|e| format!("seed SQL failed: {e}"))?;
            drop(c);
            seed_pool.close();

            let gw = Arc::new(
                GatewayStore::open(&store_cfg)
                    .await
                    .map_err(|e| format!("GatewayStore::open failed: {e}"))?,
            );
            let port = Arc::new(StoreTopologyDataPort {
                store: Arc::clone(&gw),
            });

            // 1. Assert ALL 12 PG queries succeed (`Ok`) against real PG18 schema `001..039`.
            let reads = port.load_pg("2026-12-19").await;
            let validated = reads
                .try_into_validated()
                .map_err(|(q, err)| format!("PG query `{q}` failed on real PG18: {err}"))?;
            if validated.openai_degraded != Some(HashMap::new()) {
                return Err("expected an authoritative empty plugin restriction set".into());
            }
            if validated.db_pools.len() != 1 {
                return Err(format!("expected 1 db_pool, got {}", validated.db_pools.len()));
            }
            if validated.account_snaps.len() != 1 {
                return Err(format!(
                    "expected 1 account_snap, got {}",
                    validated.account_snaps.len()
                ));
            }
            if validated.api_endpoints.len() != 2 {
                return Err(format!(
                    "expected 2 api_endpoints, got {}",
                    validated.api_endpoints.len()
                ));
            }
            if !validated.codex_runtime.contains_key("vm-codex-pg18") {
                return Err("missing codex_runtime for vm-codex-pg18".into());
            }
            if validated.gemini_owners != vec![("gem-pg18-1".to_owned(), "owner-pg18-1".to_owned())]
            {
                return Err(format!("unexpected gemini_owners: {:?}", validated.gemini_owners));
            }
            if validated.proxies.len() != 1 {
                return Err(format!("expected 1 proxy, got {}", validated.proxies.len()));
            }
            if validated.risk_audit_policy.is_none()
                || validated.proxy_cfg.is_none()
                || validated.gemini_prefs.is_none()
                || validated.cred_health_setting.is_none()
            {
                return Err("one or more of the 4 settings queries returned None".into());
            }
            if validated.daily_sessions_used.get("acct-pg18-1") != Some(&2)
                || validated.daily_sessions_used.get("codex-acct-1") != Some(&1)
            {
                return Err(format!(
                    "unexpected daily_sessions_used: {:?}",
                    validated.daily_sessions_used
                ));
            }
            if !validated.cluster_node_ids.contains("node-pg18-1") {
                return Err(format!(
                    "missing node-pg18-1 in cluster_node_ids: {:?}",
                    validated.cluster_node_ids
                ));
            }

            // 2. Run a full `RustTopologyController::sync_topology("startup")` over real `StoreTopologyDataPort`
            //    and confirm it publishes an authoritative `ConfigSnapshot` containing `claude_vm:vm-pg18`!
            let engine = Arc::new(SchedulerEngine::new(
                scheduler_core::EngineOptions::default(),
            ));
            let ctrl = RustTopologyController::with_data_port(
                tmp.clone(),
                tmp.join("data"),
                    Arc::clone(&engine),
                port,
                Some(Arc::new(ClusterDirectDialer::new())),
                None,
                20,
            );
            if !ctrl.sync_topology("startup").await {
                return Err("RustTopologyController::sync_topology(startup) returned false on real PG18".into());
            }
            let snap = engine.config_snapshot();
            if !snap
                .raw
                .nodes
                .iter()
                .any(|n| n.node_key.as_str() == "claude_vm:vm-pg18")
            {
                return Err(format!(
                    "expected claude_vm:vm-pg18 in synced snapshot, got {:?}",
                    snap.raw
                        .nodes
                        .iter()
                        .map(|n| n.node_key.as_str())
                        .collect::<Vec<_>>()
                ));
            }
            // A channel's configured cap bounds both requests and sessions, and a saved change
            // reaches the running engine on the resync that a save wakes.
            let endpoint_caps = |id: &str| {
                let snap = engine.config_snapshot();
                snap.get_node(&format!("api_endpoint:{id}"))
                    .map(|n| (n.capacity.max_concurrency, n.capacity.max_sessions))
            };
            let before = (endpoint_caps("ep-pg18-cap"), endpoint_caps("ep-pg18-1"));
            if before != (Some((7, 7)), Some((20, 20))) {
                return Err(format!("unexpected channel capacities: {before:?}"));
            }
            admin.get().await.map_err(|e| e.to_string())?
                .batch_execute(&format!("UPDATE \"{schema}\".api_endpoints SET max_concurrency = 9 WHERE id = 'ep-pg18-cap'"))
                .await.map_err(|e| e.to_string())?;
            if !ctrl.sync_topology("resync_wake").await || endpoint_caps("ep-pg18-cap") != Some((9, 9)) {
                return Err(format!("channel cap not applied live: {:?}", endpoint_caps("ep-pg18-cap")));
            }
            // The VM page must publish a committed recovery before the next topology read.
            let store = vm2_store::Store::from_gateway(&gw);
            let record = vm2_store::repos::plugins::PluginSlotStateRecord {
                plugin_id: vm2_monitors::openai_degraded::PLUGIN_ID.into(),
                vm_id: "vm-codex-pg18".into(),
                restricted: true,
                status: "degraded".into(),
                ..Default::default()
            };
            engine.update_telemetry(TelemetryBatchRequest {
                source: TelemetrySource::Full,
                nodes: vec![NodeTelemetryUpdate {
                    node_key: "codex_vm:vm-codex-pg18".into(),
                    quota_reset_7d_at_ms: Some(Some(engine.now_ms() + 36 * 3_600_000)),
                    ..Default::default()
                }],
            });
            let tier = || engine.live_snapshot().nodes.into_iter()
                .find(|n| n.node_key == "codex_vm:vm-codex-pg18")
                .map(|n| (n.weight_tier, n.openai_degraded));
            if tier() != Some((6, Some(false))) {
                return Err(format!("expected automatic weekly tier before degradation: {:?}", tier()));
            }
            for restricted in [false, true] {
                let state = vm2_store::repos::plugins::PluginSlotStateRecord { restricted, ..record.clone() };
                store.plugins().upsert_slot_state(&state).await.map_err(|e| e.to_string())?
                    .publish(store.cache().as_ref());
                let loaded = gw.scheduler_store.load_topology_openai_degraded().await.map_err(|e| e.to_string())?;
                if loaded.as_ref().and_then(|m| m.get(&record.vm_id)) != Some(&restricted)
                    || !ctrl.sync_topology("resync_wake").await || tier() != Some((1, Some(true))) {
                    return Err("plugin verdict lost during topology reload".into());
                }
            }
            let published = Arc::new(OnceLock::new());
            let seen = Arc::clone(&published);
            let update: crate::cp_wire::plugins::DegradedUpdate = Arc::new(move |rec| {
                seen.set((rec.vm_id.clone(), vm2_monitors::openai_degraded::needs_recovery(rec))).unwrap();
            });
            crate::cp_wire::p6r::recover_degraded_slot(&store, &record.vm_id, &update)
                .await.map_err(|e| e.to_string())?;
            let recovered_row = store
                .plugins()
                .get_slot_state(vm2_monitors::openai_degraded::PLUGIN_ID, &record.vm_id)
                .await
                .map_err(|e| e.to_string())?;
            if published.get() != Some(&("vm-codex-pg18".into(), false))
                || !ctrl.sync_topology("resync_wake").await || tier() != Some((6, Some(false)))
                || gw.scheduler_store.load_topology_openai_degraded().await
                    .map_err(|e| e.to_string())? != Some(HashMap::new())
                || !recovered_row.as_ref().is_some_and(|r| {
                    r.status == "normal"
                        && !r.restricted
                        && r.consecutive_degraded == 0
                        && r.detection_source.as_deref() == Some("manual_recover")
                })
            {
                return Err(format!(
                    "VM cooldown clear must commit normal state and push recovery immediately: {recovered_row:?}"
                ));
            }

            // A pre-045 database cannot authorize recovery of previously restricted slots.
            admin.get().await.map_err(|e| e.to_string())?
                .batch_execute(&format!("ALTER TABLE \"{schema}\".plugin_slot_states DROP COLUMN restricted"))
                .await.map_err(|e| e.to_string())?;
            if gw.scheduler_store.load_topology_openai_degraded().await
                .map_err(|e| e.to_string())?.is_some()
            {
                return Err("missing restricted column must omit the telemetry field".into());
            }
            drop(ctrl);
            drop(gw);
            Ok(())
        }
        .await;

        // Always clean up isolated temporary schema and temp dir before asserting (`LEFTOVER_SCHEMAS=0`).
        if let Ok(c) = admin.get().await {
            let _ = c
                .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
                .await;
        }
        admin.close();
        let _ = std::fs::remove_dir_all(&tmp);

        body_res.expect("real PG18 12-query topology load & sync must succeed");
    }

    #[test]
    fn codex_runtime_merge_preserves_newer_event_when_older_arrives_later() {
        let t0 = 1_900_000_000_000u64;
        let t_old = t0;
        let t_new = t0 + 5_000;

        let mut target = CodexRuntimePersistEvent {
            vm_id: CompactString::const_new("vm-order"),
            grant: Default::default(),
            carried: [false; 5],
            passive_gens: [0; 5],
            observed_at_ms: t_new,
            extra_patch: {
                let mut m = Map::new();
                m.insert("codex_primary_used_percent".into(), serde_json::json!(88.0));
                m.insert(
                    "codex_usage_updated_at".into(),
                    serde_json::json!(vm2_store::jscompat_local::iso_from_ms(t_new as i64)),
                );
                m.insert(
                    "codex_limited_until".into(),
                    serde_json::json!(vm2_store::jscompat_local::iso_from_ms(
                        (t_new + 60_000) as i64
                    )),
                );
                m
            },
            used_5h_pct: Some(88.0),
            used_7d_pct: None,
            reset_5h_at_ms: Some(t_new + 18_000_000),
            reset_7d_at_ms: None,
            credits: None,
            limited_until_ms: Some(t_new + 60_000),
            critical: false,
        };
        let older_incoming = CodexRuntimePersistEvent {
            vm_id: CompactString::const_new("vm-order"),
            grant: Default::default(),
            carried: [false; 5],
            passive_gens: [0; 5],
            observed_at_ms: t_old,
            extra_patch: {
                let mut m = Map::new();
                m.insert("codex_primary_used_percent".into(), serde_json::json!(12.0));
                m.insert(
                    "codex_secondary_used_percent".into(),
                    serde_json::json!(33.0),
                );
                m.insert(
                    "codex_usage_updated_at".into(),
                    serde_json::json!(vm2_store::jscompat_local::iso_from_ms(t_old as i64)),
                );
                m.insert(
                    "codex_limited_until".into(),
                    serde_json::json!(vm2_store::jscompat_local::iso_from_ms(
                        (t_old + 600_000) as i64
                    )),
                );
                m
            },
            used_5h_pct: Some(12.0),
            used_7d_pct: Some(33.0),
            reset_5h_at_ms: Some(t_old + 18_000_000),
            reset_7d_at_ms: Some(t_old + 604_800_000),
            credits: None,
            limited_until_ms: Some(t_old + 600_000),
            critical: true,
        };

        merge_codex_runtime_event(&mut target, older_incoming);
        assert_eq!(target.observed_at_ms, t_new);
        assert_eq!(target.used_5h_pct, Some(88.0));
        assert_eq!(target.used_7d_pct, Some(33.0));
        assert_eq!(
            target.extra_patch.get("codex_primary_used_percent"),
            Some(&serde_json::json!(88.0))
        );
        assert_eq!(
            target.extra_patch.get("codex_secondary_used_percent"),
            Some(&serde_json::json!(33.0))
        );
        assert_eq!(
            target.extra_patch.get("codex_usage_updated_at"),
            Some(&serde_json::json!(vm2_store::jscompat_local::iso_from_ms(
                t_new as i64
            )))
        );
        // `limited_until_ms` and `codex_limited_until` keep the monotonic max.
        assert_eq!(target.limited_until_ms, Some(t_old + 600_000));
        assert_eq!(
            target.extra_patch.get("codex_limited_until"),
            Some(&serde_json::json!(vm2_store::jscompat_local::iso_from_ms(
                (t_old + 600_000) as i64
            )))
        );
        assert!(target.critical);
    }

    #[test]
    fn codex_runtime_apply_guards_against_stale_drain_without_dropping_429_or_newer_windows() {
        use gateway_upstream::quota_headers::extract_codex_runtime_persist_event;
        use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};

        let t_refresh = 1_900_000_100_000u64;
        let t_stale = t_refresh - 10_000;
        let t_mid_window = t_refresh + 5_000;
        let t_429 = t_refresh + 10_000;
        let refresh_iso = vm2_store::jscompat_local::iso_from_ms(t_refresh as i64);

        let committed_refresh = vm2_store::repos::codex_slot_runtime::CodexSlotRuntimeRecord {
            vm_id: "vm-guard".into(),
            used_5h_pct: Some(40.0),
            used_7d_pct: Some(15.0),
            credits: Some(serde_json::json!({
                "has_credits": false,
                "unlimited": false,
                "fetched_at": t_refresh,
            })),
            extra: serde_json::json!({
                "codex_primary_used_percent": 40.0,
                "codex_primary_window_minutes": 300,
                "codex_secondary_used_percent": 15.0,
                "codex_secondary_window_minutes": 10080,
                "codex_usage_updated_at": refresh_iso,
            }),
            usage_updated_at: Some(refresh_iso.clone()),
            updated_at: refresh_iso.clone(),
            ..Default::default()
        };

        // 1. Delayed write-behind event from before the explicit refresh must not overwrite
        //    committed window fields, credits, or limited_until.
        let mut stale_headers = HeaderMap::new();
        for (k, v) in [
            ("x-codex-primary-used-percent", "95"),
            ("x-codex-primary-window-minutes", "300"),
            ("x-codex-credits-has-credits", "true"),
            ("retry-after", "60"),
        ] {
            stale_headers.insert(HeaderName::from_static(k), HeaderValue::from_static(v));
        }
        let stale_ev = extract_codex_runtime_persist_event(
            &scheduler_proto::CodexGrant::default(),
            "vm-guard",
            StatusCode::TOO_MANY_REQUESTS,
            &stale_headers,
            None,
            t_stale,
        )
        .unwrap();
        let (after_stale, critical_stale) = apply_codex_runtime_event_to_record(
            Some(committed_refresh.clone()),
            &stale_ev,
            WRITER_NOW,
        );
        assert!(!critical_stale);
        assert_eq!(after_stale.used_5h_pct, Some(40.0));
        assert_eq!(
            after_stale.extra["codex_primary_used_percent"],
            serde_json::json!(40.0)
        );
        assert_eq!(
            after_stale.credits.as_ref().unwrap()["has_credits"],
            serde_json::json!(false)
        );
        assert!(after_stale.limited_until_ms.is_none());
        assert_eq!(
            after_stale.usage_updated_at.as_deref(),
            Some(refresh_iso.as_str())
        );

        // 2. A newer `codex_limited_until`-only 429 must apply `limited_until_ms` +
        //    `codex_limited_until` while leaving the committed window reading intact (#4635).
        let only_429 = extract_codex_runtime_persist_event(
            &scheduler_proto::CodexGrant::default(),
            "vm-guard",
            StatusCode::TOO_MANY_REQUESTS,
            &HeaderMap::new(),
            Some(r#"{"error":{"type":"usage_limit_reached"}}"#),
            t_429,
        )
        .unwrap();
        let (after_429, _) =
            apply_codex_runtime_event_to_record(Some(after_stale), &only_429, WRITER_NOW);
        assert_eq!(after_429.used_5h_pct, Some(40.0));
        assert!(after_429.limited_until_ms.is_some());
        assert!(after_429.extra.get("codex_limited_until").is_some());
        assert_eq!(
            after_429.extra["codex_usage_updated_at"],
            serde_json::json!(refresh_iso)
        );
        let t_429_iso = vm2_store::jscompat_local::iso_from_ms(t_429 as i64);
        assert_eq!(
            after_429.usage_updated_at.as_deref(),
            Some(t_429_iso.as_str())
        );

        // 3. A window reading sampled AFTER the explicit refresh (`t_mid_window > t_refresh`)
        //    but BEFORE the `codex_limited_until`-only 429 (`t_mid_window < t_429`) must NOT be
        //    dropped just because the 429 advanced `usage_updated_at` (#4635 semantics).
        let mut mid_headers = HeaderMap::new();
        for (k, v) in [
            ("x-codex-primary-used-percent", "77"),
            ("x-codex-primary-window-minutes", "300"),
        ] {
            mid_headers.insert(HeaderName::from_static(k), HeaderValue::from_static(v));
        }
        let mid_window_ev = extract_codex_runtime_persist_event(
            &scheduler_proto::CodexGrant::default(),
            "vm-guard",
            StatusCode::OK,
            &mid_headers,
            None,
            t_mid_window,
        )
        .unwrap();
        let (after_mid_window, _) =
            apply_codex_runtime_event_to_record(Some(after_429), &mid_window_ev, WRITER_NOW);
        assert_eq!(after_mid_window.used_5h_pct, Some(77.0));
        assert_eq!(
            after_mid_window.extra["codex_primary_used_percent"],
            serde_json::json!(77.0)
        );
        assert!(after_mid_window.limited_until_ms.is_some());
        assert_eq!(
            after_mid_window.usage_updated_at.as_deref(),
            Some(t_429_iso.as_str()),
            "usage_updated_at must not move backwards"
        );

        // 4. Merged `(stale window at t_stale + newer 429 at t_429)` against `committed_refresh`:
        //    stale window must be rejected while the newer 429 cooldown still applies.
        let mut stale_win_headers = HeaderMap::new();
        stale_win_headers.insert(
            HeaderName::from_static("x-codex-primary-used-percent"),
            HeaderValue::from_static("5"),
        );
        stale_win_headers.insert(
            HeaderName::from_static("x-codex-primary-window-minutes"),
            HeaderValue::from_static("300"),
        );
        let mut merged_ev = extract_codex_runtime_persist_event(
            &scheduler_proto::CodexGrant::default(),
            "vm-guard",
            StatusCode::OK,
            &stale_win_headers,
            None,
            t_stale,
        )
        .unwrap();
        merge_codex_runtime_event(&mut merged_ev, only_429);
        let (after_merged, _) =
            apply_codex_runtime_event_to_record(Some(committed_refresh), &merged_ev, WRITER_NOW);
        assert_eq!(after_merged.used_5h_pct, Some(40.0));
        assert_eq!(
            after_merged.extra["codex_primary_used_percent"],
            serde_json::json!(40.0)
        );
        assert!(after_merged.limited_until_ms.is_some());
        assert!(after_merged.extra.get("codex_limited_until").is_some());
    }

    #[test]
    fn seed_newly_configured_codex_slots_handles_new_unchanged_and_account_switched_slots() {
        use scheduler_core::Clock;
        use scheduler_proto::{
            ConfigSyncRequest, NodeKey, NodeTelemetryUpdate, NodeType, TelemetryBatchRequest,
            TelemetrySource,
        };

        let clock = Arc::new(scheduler_core::ManualClock::new(1_900_000_000_000));
        let engine = SchedulerEngine::with_clock(
            scheduler_core::EngineOptions::default(),
            Arc::clone(&clock) as Arc<dyn Clock>,
        );
        engine.set_dataplane_owned_node_types(&[NodeType::CodexVm]);

        let now = clock.now_ms();
        let make_vm = |id: &str, acct: &str, sampled_ms: u64, used_5h: f64| {
            let now_s = (sampled_ms / 1000) as i64;
            let (mut extra, usage) = crate::cp_routes::vm_codex::build_extra_and_usage(
                &serde_json::json!({
                    "primary_window": {
                        "used_percent": used_5h,
                        "limit_window_seconds": 18000,
                        "reset_after_seconds": 3600,
                        "reset_at": now_s + 3600,
                    },
                    "secondary_window": {
                        "used_percent": 10.0,
                        "limit_window_seconds": 604800,
                        "reset_after_seconds": 86400,
                        "reset_at": now_s + 86400,
                    },
                }),
                sampled_ms as i64,
            );
            let account = vm2_schedcfg::codex::resolve_codex_account_session_key(
                &serde_json::json!({"codex":{"chatgpt_account_id":acct}}),
            );
            extra.insert(
                vm2_schedcfg::codex_quota_record::ACCOUNT_KEY.into(),
                Value::String(account),
            );
            serde_json::json!({
                "id": id,
                "platform": "openai",
                "status": "running",
                "schedulable": true,
                "codex": {
                    "chatgpt_account_id": acct,
                    "extra": extra,
                    "usage": usage,
                },
            })
        };
        let build_snap = |ver: u64,
                          raw: &HashMap<String, Value>,
                          codex_runtime: &HashMap<String, Value>,
                          now_ms: u64| {
            let routing = serde_json::json!({});
            let raw_vec: Vec<Value> = raw.values().cloned().collect();
            let input = vm2_schedcfg::TopologyInput {
                vms: vm2_schedcfg::list_vms(&raw_vec, &routing, now_ms as f64),
                codex_runtime: codex_runtime.clone(),
                routing,
                config_version: ver,
                now_ms: now_ms as f64,
                ..Default::default()
            };
            vm2_schedcfg::build_config_snapshot(&input)
                .config_snapshot()
                .expect("built topology decodes")
        };
        let live_5h = |id: &str| {
            let key = format!("codex_vm:{id}");
            engine
                .live_snapshot()
                .nodes
                .into_iter()
                .find(|n| n.node_key.as_str() == key)
                .unwrap()
                .quota_util_5h_pct
        };

        // 1. Initial sync adds `vm-1` (account A) -> newly configured slot is seeded.
        let mut raw = HashMap::new();
        raw.insert("vm-1".into(), make_vm("vm-1", "acct-a", now - 60_000, 75.0));
        let mut runtime = HashMap::new();
        let prev0 = engine.config_snapshot();
        engine.sync_config(ConfigSyncRequest {
            config_version: 1,
            config_snapshot: build_snap(1, &raw, &runtime, now),
        });
        let cur1 = engine.config_snapshot();
        assert_eq!(
            seed_newly_configured_codex_slots(
                &engine,
                &prev0,
                &cur1,
                &raw,
                &runtime,
                crate::codex_cooldown_revalidation::RuntimeRows::Loaded,
                now as i64
            ),
            1
        );
        assert!((live_5h("vm-1") - 75.0).abs() < 0.01);

        // Live data-plane traffic raises `vm-1` to 91%.
        clock.advance_ms(1_000);
        let now2 = clock.now_ms();
        engine.update_telemetry_from_at(
            TelemetrySource::DataPlane,
            TelemetryBatchRequest {
                source: TelemetrySource::DataPlane,
                nodes: vec![NodeTelemetryUpdate {
                    node_key: NodeKey::from("codex_vm:vm-1"),
                    quota_util_5h_pct: Some(91.0),
                    ..Default::default()
                }],
            },
            now2,
            &cur1.codex_grant("codex_vm:vm-1").unwrap(),
        );
        assert!((live_5h("vm-1") - 91.0).abs() < 0.01);

        // 2. Routine resync with unchanged `account_session_key` skips `vm-1`; late import `vm-2`
        //    (even with a newer `codex_limited_until`-only runtime row) IS seeded from vm.json.
        raw.insert(
            "vm-2".into(),
            make_vm("vm-2", "acct-c", now2 - 60_000, 88.0),
        );
        runtime.insert(
            "vm-2".into(),
            serde_json::json!({
                "vm_id": "vm-2",
                "usage_updated_at": vm2_store::jscompat_local::iso_from_ms((now2 - 5_000) as i64),
                "extra": {
                    "codex_limited_until": vm2_store::jscompat_local::iso_from_ms((now2 + 60_000) as i64),
                },
            }),
        );
        let prev1 = engine.config_snapshot();
        engine.sync_config(ConfigSyncRequest {
            config_version: 2,
            config_snapshot: build_snap(2, &raw, &runtime, now2),
        });
        let cur2 = engine.config_snapshot();
        assert_eq!(
            seed_newly_configured_codex_slots(
                &engine,
                &prev1,
                &cur2,
                &raw,
                &runtime,
                crate::codex_cooldown_revalidation::RuntimeRows::Loaded,
                now2 as i64
            ),
            1
        );
        assert!((live_5h("vm-1") - 91.0).abs() < 0.01);
        assert!((live_5h("vm-2") - 88.0).abs() < 0.01);

        // 3. Account switch on `vm-1` (`acct-a` -> `acct-b`, changing `account_session_key` via
        //    #4635's `codex_summary_overlay`) re-seeds `vm-1` with the new account's reading.
        clock.advance_ms(1_000);
        let now3 = clock.now_ms();
        raw.insert(
            "vm-1".into(),
            make_vm("vm-1", "acct-b", now3 - 10_000, 25.0),
        );
        let prev2 = engine.config_snapshot();
        engine.sync_config(ConfigSyncRequest {
            config_version: 3,
            config_snapshot: build_snap(3, &raw, &runtime, now3),
        });
        let cur3 = engine.config_snapshot();
        assert_ne!(
            prev2.get_node("codex_vm:vm-1").unwrap().account_session_key,
            cur3.get_node("codex_vm:vm-1").unwrap().account_session_key
        );
        assert_eq!(
            seed_newly_configured_codex_slots(
                &engine,
                &prev2,
                &cur3,
                &raw,
                &runtime,
                crate::codex_cooldown_revalidation::RuntimeRows::Loaded,
                now3 as i64
            ),
            1
        );
        assert!((live_5h("vm-1") - 25.0).abs() < 0.01);
        assert!((live_5h("vm-2") - 88.0).abs() < 0.01);
    }

    #[tokio::test]
    async fn standby_warm_waits_for_the_first_gemini_inventory() {
        let tmp = std::env::temp_dir().join(format!("topology-warm-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();
        let mut state = MockTopologyState::healthy_with(
            Vec::new(),
            vec![("g-1".into(), "owner-1".into())],
            None,
        );
        state.gemini_fetch = GeminiHostListFetch::TransientError("timeout");
        let port = Arc::new(MockTopologyPort {
            state: Mutex::new(state),
        });
        let (ctrl, engine) = make_test_controller(&tmp, Arc::clone(&port), 20);
        assert!(ctrl.sync_topology("startup").await);
        assert!(!wait_gemini_inventory(&engine, Duration::from_millis(20)).await);

        let waiter = tokio::spawn({
            let engine = Arc::clone(&engine);
            async move { wait_gemini_inventory(&engine, Duration::from_secs(10)).await }
        });
        port.state.lock().gemini_fetch = GeminiHostListFetch::Loaded(GeminiHostListView {
            environments: vec![make_test_gemini_env("g-1")],
            payload_mode_subscription: false,
            oauth_runtime_issue: false,
        });
        ctrl.inner.gemini_host.lock().next_retry_at_ms = 1;
        ctrl.tick().await;
        assert!(waiter.await.unwrap());
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn proxy_latency_map_assigns_sentinel_to_failed_and_unknown_proxies() {
        use serde_json::json;
        let raw_vms = vec![
            json!({ "id": "vm-ok", "proxy_id": "px-ok" }),
            json!({ "id": "vm-fail", "proxy_id": "px-fail" }),
            json!({ "id": "vm-dead", "proxy_id": "px-dead" }),
            json!({ "id": "vm-disabled", "proxy_id": "px-disabled" }),
            json!({ "id": "vm-unknown", "proxy_id": "px-unknown" }),
        ];
        let proxies = vec![
            json!({ "id": "px-ok", "enabled": 1, "status": "ok", "latency_ms": 25 }),
            json!({ "id": "px-fail", "enabled": 1, "status": "fail", "latency_ms": null }),
            json!({ "id": "px-dead", "enabled": 1, "status": "dead", "latency_ms": 18 }),
            json!({ "id": "px-disabled", "enabled": false, "status": "ok", "latency_ms": 12 }),
            json!({ "id": "px-unknown", "enabled": 1, "status": "unknown", "latency_ms": null }),
        ];
        let out = build_proxy_latency_ms_by_vm(&raw_vms, &proxies);
        assert_eq!(out.get("vm-ok").copied(), Some(25));
        assert_eq!(out.get("vm-fail").copied(), Some(60_000));
        assert_eq!(out.get("vm-dead").copied(), Some(60_000));
        assert_eq!(out.get("vm-disabled").copied(), Some(60_000));
        assert_eq!(out.get("vm-unknown").copied(), Some(350));
    }
}
