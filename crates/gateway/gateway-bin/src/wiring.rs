use crate::cache_bridge::StoreCacheInvalidationSink;
use crate::config::{DataplaneMode, DataplanePlatforms, GatewayConfig, TopologyOwner};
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
use scheduler_daemon::router::CacheInvalidationSink;
use scheduler_proto::{
    ConfigSyncRequest, NodeTelemetryUpdate, Role, TelemetryBatchRequest, TelemetrySource,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashMap;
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

/// Lightweight O(1) operational observability payload served at `GET /internal/v1/gateway/stats`.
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
    pub background_tasks: Vec<&'static str>,
}

/// Lock-free / O(1) stats collector shared by the HTTP gateway and embedded scheduler UDS.
#[derive(Clone)]
pub struct GatewayStatsCollector {
    pub engine: Arc<SchedulerEngine>,
    pub handover: Arc<HandoverCoordinator>,
    pub store: Option<Arc<GatewayStore>>,
    pub dataplane_mode: DataplaneMode,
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
            dataplane_mode: self.dataplane_mode.as_str(),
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

/// JSON response payload served by `POST /internal/v1/spec/reload` on both the HTTP gateway
/// and the embedded scheduler UDS socket.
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
/// and prescreen classification instead of `NoopJevClassifier`.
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
/// Once `SchedulerEngine` is bootstrapped by hosted Node (`engine.is_control_plane_bootstrapped()`),
/// hosted Node's `SchedulerRuntime` (`claudeNodeGate`, `proxyBlockedReason`, `account-quota.json`)
/// owns live `schedulable=true` and `plan_tier` evaluation: disk sync only enforces explicit
/// hard-down states (`!vm.schedulable`, stopped/error/dead/disabled/creating, or explicit
/// `proxy_ready=false`) and never resurrects a Node-gated unschedulable VM or clobbers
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

/// Hydrate or refresh [`SchedulerEngine`] topology directly from PG18 (`scheduler_pools`,
/// `scheduler_pool_members`, `proxies`) + [`FleetSnapshotStore`] before hosted Node pushes
/// `/internal/v1/bootstrap`. Returns `false` immediately once `is_control_plane_bootstrapped()`.
pub async fn refresh_topology_from_db(
    store: &SchedulerPersistenceStore,
    fleet: &dyn FleetSnapshotStore,
    engine: &SchedulerEngine,
) -> bool {
    if engine.is_control_plane_bootstrapped() {
        return false;
    }
    match store.load_topology_snapshot(fleet).await {
        Ok(Some(snapshot)) => {
            let applied = engine.hydrate_topology_from_db(snapshot);
            if applied {
                debug!("hydrated scheduler topology snapshot directly from PG18");
            }
            applied
        }
        Ok(None) => false,
        Err(e) => {
            debug!(error = %e, "refresh_topology_from_db failed");
            false
        }
    }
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
// Authoritative Rust scheduler topology owner (`KIN_SCHEDULER_TOPOLOGY_OWNER=rust`)
// ---------------------------------------------------------------------------

const RUST_TOPOLOGY_TICK_INTERVAL: Duration = Duration::from_secs(2);
const TELEMETRY_FULL_HEARTBEAT_MS: u64 = 45_000;
const AUTO_TIER_CHECK_INTERVAL_MS: u64 = 30_000;
const CONFIG_SYNC_RETRY_MIN_MS: u64 = 10_000;
const CONFIG_SYNC_RETRY_MAX_MS: u64 = 60_000;
const HANDOVER_LOAD_MAX_AGE_MS: u64 = 15_000;
#[cfg(unix)]
const DEFAULT_GEMINI_HOST_SOCKET: &str = "/run/vm2api-gemini/control.sock";
#[cfg(unix)]
const GEMINI_HOST_LIST_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(unix)]
const GEMINI_HOST_LIST_MAX_BYTES: usize = 8 * 1024 * 1024;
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
}

impl PushedTelemetryState {
    fn reset(&mut self) {
        self.by_key.clear();
        self.last_full_at = 0;
    }

    fn select(&mut self, batch: Vec<Value>, now_ms: u64, diff: bool) -> Vec<Value> {
        if batch.is_empty() {
            self.by_key.clear();
            return batch;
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

struct GeminiHostListView {
    environments: Vec<Value>,
    payload_mode_subscription: bool,
    oauth_runtime_issue: bool,
}

#[cfg(any(unix, test))]
fn parse_gemini_host_list(body: &[u8]) -> Option<GeminiHostListView> {
    let mut parsed: Value = serde_json::from_slice(body).ok()?;
    let Value::Array(environments) = parsed.get_mut("environments")?.take() else {
        return None;
    };
    for env in &environments {
        if !vm2_gemini_admin::panel::valid_id(env.get("id")?.as_str()?) {
            return None;
        }
    }
    Some(GeminiHostListView {
        environments,
        payload_mode_subscription: parsed.get("payload_mode").and_then(Value::as_str)
            == Some("crag_subscription"),
        oauth_runtime_issue: parsed.get("oauth_runtime_issue") == Some(&Value::Bool(true)),
    })
}

#[derive(Default)]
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
    daily_gate_enabled: bool,
    codex_daily_gate_enabled: bool,
    pg_ok: bool,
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

#[cfg(unix)]
async fn fetch_gemini_host_list() -> Option<GeminiHostListView> {
    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper_util::rt::TokioIo;

    let socket_path = std::env::var("KIN_GEMINI_HOST_SOCKET")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_GEMINI_HOST_SOCKET.to_owned());
    if !Path::new(&socket_path).exists() {
        return None;
    }

    let stream = tokio::time::timeout(
        GEMINI_HOST_LIST_TIMEOUT,
        tokio::net::UnixStream::connect(&socket_path),
    )
    .await
    .ok()?
    .ok()?;
    let (mut sender, conn) = tokio::time::timeout(
        GEMINI_HOST_LIST_TIMEOUT,
        hyper::client::conn::http1::handshake(TokioIo::new(stream)),
    )
    .await
    .ok()?
    .ok()?;
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let req = http::Request::builder()
        .method("POST")
        .uri("/list")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from_static(b"{}")))
        .ok()?;
    let resp = tokio::time::timeout(GEMINI_HOST_LIST_TIMEOUT, sender.send_request(req))
        .await
        .ok()?
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }

    let mut body_bytes = Vec::new();
    let mut body = resp.into_body();
    while let Some(frame_res) = tokio::time::timeout(GEMINI_HOST_LIST_TIMEOUT, body.frame())
        .await
        .ok()?
    {
        let frame = frame_res.ok()?;
        if let Some(chunk) = frame.data_ref() {
            if body_bytes.len().saturating_add(chunk.len()) > GEMINI_HOST_LIST_MAX_BYTES {
                return None;
            }
            body_bytes.extend_from_slice(chunk);
        }
    }

    parse_gemini_host_list(&body_bytes)
}

#[cfg(not(unix))]
async fn fetch_gemini_host_list() -> Option<GeminiHostListView> {
    None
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
    dataplane_platforms: DataplanePlatforms,
    slot_env: SlotEnv,
    manifest_fs: ManifestFsHandle,
    engine: Arc<SchedulerEngine>,
    store: Arc<GatewayStore>,
    hosted_node_dialer: Option<Arc<ClusterDirectDialer>>,
    google_ai_plan_store: Option<Arc<GoogleAiPlanStore>>,
    live_sources: OnceLock<Arc<LiveSources>>,
    version: AtomicU64,
    last: Mutex<Option<LastTopologyBuild>>,
    gemini_inventory: Mutex<GeminiHostInventory>,
    auto_tier_checked_at: AtomicU64,
    retry: Mutex<Option<(u64, u64)>>,
    pushed: Mutex<PushedTelemetryState>,
    sync_lock: tokio::sync::Mutex<()>,
}

impl RustTopologyController {
    #[allow(clippy::too_many_arguments)]
    fn new(
        project_root: PathBuf,
        data_dir: PathBuf,
        dataplane_platforms: DataplanePlatforms,
        engine: Arc<SchedulerEngine>,
        store: Arc<GatewayStore>,
        hosted_node_dialer: Option<Arc<ClusterDirectDialer>>,
        google_ai_plan_store: Option<Arc<GoogleAiPlanStore>>,
    ) -> Self {
        let slot_env = SlotEnv::from_process();
        let run_root = slot_env.trimmed("KIN_SLOT_RUN_ROOT");
        let initial_ver = engine.config_snapshot().config_version();
        Self {
            inner: Arc::new(RustTopologyInner {
                project_root,
                data_dir,
                run_root,
                dataplane_platforms,
                slot_env,
                manifest_fs: ManifestFsHandle(Arc::new(StdManifestFs)),
                engine,
                store,
                hosted_node_dialer,
                google_ai_plan_store,
                live_sources: OnceLock::new(),
                version: AtomicU64::new(initial_ver),
                last: Mutex::new(None),
                gemini_inventory: Mutex::new(GeminiHostInventory::default()),
                auto_tier_checked_at: AtomicU64::new(0),
                retry: Mutex::new(None),
                pushed: Mutex::new(PushedTelemetryState::default()),
                sync_lock: tokio::sync::Mutex::new(()),
            }),
        }
    }

    fn attach_live_sources(&self, live: Arc<LiveSources>) {
        let _ = self.inner.live_sources.set(live);
        self.inner.pushed.lock().reset();
    }

    async fn gather(&self, config_version: u64) -> GatheredTopology {
        let now_u64 = current_epoch_ms();
        let now_f64 = now_u64 as f64;
        let routing_snap = self.inner.store.runtime_view.routing();
        let routing_version = routing_snap.version;
        let mut routing = routing_snap.raw.clone();

        let project_root = self.inner.project_root.clone();
        let data_dir = self.inner.data_dir.clone();
        let run_root = self.inner.run_root.clone();
        let disk_fut = tokio::task::spawn_blocking(move || {
            scan_disk_topology(&project_root, &data_dir, &run_root, now_u64)
        });

        let sched_store = &self.inner.store.scheduler_store;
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

        let (
            disk_res,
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
            openai_degraded_restricted_res,
            gemini_host_opt,
        ) = tokio::join!(
            disk_fut,
            sched_store.load_topology_db_pools(),
            sched_store.load_topology_account_snapshots(),
            sched_store.load_topology_api_endpoints(),
            sched_store.load_topology_codex_runtime(),
            sched_store.load_topology_gemini_owners(),
            sched_store.load_topology_proxies(),
            sched_store.load_setting_json("risk_audit_policy"),
            sched_store.load_setting_json("proxy_pool_config"),
            sched_store.load_setting_json("gemini_slot_prefs"),
            sched_store.load_setting_json("credential_health_policy"),
            sched_store.load_topology_daily_sessions_used(&day_key),
            sched_store.load_topology_openai_degraded_restricted(),
            fetch_gemini_host_list(),
        );

        let disk = disk_res.unwrap_or(DiskTopologyScan {
            raw_vms: Vec::new(),
            raw_by_id: HashMap::new(),
            records_fingerprint: 0,
            worker_files: HashMap::new(),
            slot_account_uuids: HashMap::new(),
            external_in_flight: Map::new(),
        });

        let pg_ok = pools_res.is_ok();
        let db_pools = match pools_res {
            Ok(v) => v,
            Err(e) => {
                debug!(error = %e, "rust topology: load_topology_db_pools failed");
                Vec::new()
            }
        };
        let account_snaps = accounts_res.unwrap_or_default();
        let mut accounts = Vec::with_capacity(account_snaps.len());
        let mut by_account = Vec::with_capacity(account_snaps.len());
        for (key, acc, state) in account_snaps {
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
        let api_endpoints = endpoints_res.unwrap_or_default();
        use crate::codex_cooldown_revalidation::RuntimeRows;
        let (codex_runtime, codex_runtime_read) = match codex_rt_res {
            Ok(rows) => (rows, RuntimeRows::Loaded),
            Err(_) => (HashMap::new(), RuntimeRows::Failed),
        };
        let gemini_owners = gemini_owners_res.ok();
        let proxy_vals = proxies_res.unwrap_or_default();
        let proxy_rows = json_proxy_rows_to_js_objects(&proxy_vals);
        let risk_audit_policy = risk_res.ok().flatten();
        let ipv6_enabled = proxy_cfg_res
            .ok()
            .flatten()
            .and_then(|v| v.get("ipv6_enabled").and_then(Value::as_bool))
            .unwrap_or(false);
        let gemini_prefs: Map<String, Value> = gemini_prefs_res
            .ok()
            .flatten()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        if !routing
            .get("credential_health")
            .is_some_and(Value::is_object)
        {
            if let Some(setting @ Value::Object(_)) = cred_health_setting_res.ok().flatten() {
                if let Value::Object(ref mut m) = routing {
                    m.insert("credential_health".into(), setting);
                }
            }
        }
        let daily_sessions_used = daily_used_res.unwrap_or_default();

        // Collect engine live 7d resets for auto-tier fallback (in-process, zero IPC).
        let live_snap = self.inner.engine.live_snapshot();
        let mut live_reset_7d_ms = HashMap::new();
        for node in &live_snap.nodes {
            if let Some(ms) = node.quota_reset_7d_at_ms.filter(|&ms| ms > 0) {
                live_reset_7d_ms.insert(node.node_key.to_string(), ms as f64);
            }
        }

        // Both drift detection and full sync use this path. Re-project the raw inventory
        // against current preferences, proxy health and ownership even on a failed read.
        let gemini_host_opt = self
            .inner
            .gemini_inventory
            .lock()
            .resolve(gemini_host_opt, tokio::time::Instant::now());
        let gemini_envs = if let Some(host) = gemini_host_opt {
            let gemini_routing =
                vm2_core::routing::normalize::normalize_gemini_routing(routing.get("gemini"));
            let empty_pool = Value::Object(Map::new());
            let pool_policy = gemini_routing.get("pool").unwrap_or(&empty_pool);
            let owner_slice = gemini_owners.as_deref().unwrap_or(&[]);
            let owner_of = |id: &str| -> Option<String> {
                owner_slice
                    .iter()
                    .rev()
                    .find(|(env_id, _)| env_id == id)
                    .map(|(_, o)| o.clone())
            };
            let prefs_fn = |id: &str| -> Value {
                match gemini_prefs.get(id) {
                    Some(Value::Object(raw)) => {
                        let mut resolved = raw.clone();
                        if !resolved.contains_key("unschedulable_reason") {
                            if let Some(reason) = raw
                                .get("unschedulable")
                                .and_then(|u| u.get("reason"))
                                .cloned()
                            {
                                resolved.insert("unschedulable_reason".into(), reason);
                            }
                        }
                        Value::Object(resolved)
                    }
                    _ => Value::Null,
                }
            };
            let proxy_check = |pid: &str, _owner: Option<&str>| -> bool {
                is_proxy_usable_for_gemini(pid, &proxy_rows, ipv6_enabled)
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
        } else {
            Vec::new()
        };

        let vms = vm2_schedcfg::list_vms(&disk.raw_vms, &routing, now_f64);
        let daily_gate = Some(gate_cfg);

        let input = TopologyInput {
            vms,
            codex_runtime,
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
            openai_degraded_restricted_vm_ids: openai_degraded_restricted_res.ok(),
            config_version,
            now_ms: now_f64,
        };

        GatheredTopology {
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
            daily_gate_enabled,
            codex_daily_gate_enabled,
            pg_ok,
            codex_runtime_read,
        }
    }

    fn mark_dirty(&self, now_ms: u64) {
        let mut r = self.inner.retry.lock();
        let delay = match *r {
            Some((_, d)) => (d * 2).min(CONFIG_SYNC_RETRY_MAX_MS),
            None => CONFIG_SYNC_RETRY_MIN_MS,
        };
        *r = Some((now_ms.saturating_add(delay), delay));
    }

    fn data_path_for(
        vm: &Value,
        cluster: Option<&vm2_cluster::manager::ClusterManager>,
        hosted_node_dialer: Option<&ClusterDirectDialer>,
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
        // Only the legacy Node control plane owns relays outside this process. During
        // Rust startup wait for attach_live_sources before admitting remote slots.
        let Some(dialer) = hosted_node_dialer else {
            return DataPath::Offline;
        };
        if dialer.get_link(node_id).is_some() {
            DataPath::Direct
        } else {
            DataPath::Ssh
        }
    }

    fn push_telemetry(&self, gathered: &GatheredTopology, diff: bool) -> usize {
        let now_u64 = gathered.input.now_ms as u64;
        if diff && self.inner.dataplane_platforms.codex {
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
            omit_dynamic_quota: self.inner.dataplane_platforms.anthropic,
            // Rust Gemini data plane does not yet natively poll/report CRAGGemini `/health`
            // `runtime_max_concurrency`, `kernel_busy`, and `model_group_quotas`.
            omit_gemini_dynamic: false,
            pool: Some(pool_cfg),
        };
        let proxy_view = (!gathered.proxy_rows.is_empty()).then_some(ProxyView {
            rows: &gathered.proxy_rows,
            ipv6_enabled: gathered.ipv6_enabled,
        });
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
                                self.inner.hosted_node_dialer.as_deref(),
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
            SlotLive {
                gate,
                host_memory_critical,
                crag_admitted: None,
                external_in_flight: ext,
                kernel_health,
                daily_sessions_used,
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
            proxy_pool: proxy_view.as_ref(),
            ctx: &live_ctx,
            omit_codex_dynamic: self.inner.dataplane_platforms.codex,
            slot_live: &slot_live,
            gemini_external: &gemini_external,
        };
        let batch = vm2_schedcfg::telemetry::build_telemetry_batch(&gathered.input, &batch_live);
        let to_push = self.inner.pushed.lock().select(batch, now_u64, diff);
        let nodes: Vec<NodeTelemetryUpdate> = to_push
            .into_iter()
            .filter_map(|u| match serde_json::from_value(u) {
                Ok(upd) => Some(upd),
                Err(e) => {
                    warn!(error = %e, "rust topology: failed to decode NodeTelemetryUpdate");
                    None
                }
            })
            .collect();
        if nodes.is_empty() {
            return 0;
        }
        self.inner
            .engine
            .update_telemetry_from(
                TelemetrySource::ControlPlane,
                TelemetryBatchRequest {
                    source: TelemetrySource::ControlPlane,
                    nodes,
                },
            )
            .updated
    }

    async fn sync_topology(&self, reason: &str) -> bool {
        let _guard = self.inner.sync_lock.lock().await;
        self.sync_topology_locked(reason).await
    }

    async fn sync_topology_locked(&self, reason: &str) -> bool {
        let previous = self.inner.engine.config_snapshot();
        let cur_engine_ver = previous.config_version();
        let next_ver = self
            .inner
            .version
            .load(Ordering::Acquire)
            .max(cur_engine_ver)
            .saturating_add(1);
        let gathered = self.gather(next_ver).await;
        let now_u64 = gathered.input.now_ms as u64;
        if !gathered.pg_ok && gathered.input.db_pools.is_empty() && gathered.input.vms.is_empty() {
            warn!(
                reason,
                "rust topology: PG unavailable during sync; scheduling retry"
            );
            self.mark_dirty(now_u64);
            return false;
        }
        let out = vm2_schedcfg::build_config_snapshot(&gathered.input);
        let snap = match out.config_snapshot() {
            Ok(s) => s,
            Err(e) => {
                warn!(error = %e, reason, "rust topology: ConfigSnapshot decode failed");
                self.mark_dirty(now_u64);
                let _ = self.push_telemetry(&gathered, false);
                return false;
            }
        };
        let node_count = snap.nodes.len();
        let pool_count = snap.pools.len();
        let res = self.inner.engine.sync_config(ConfigSyncRequest {
            config_version: next_ver,
            config_snapshot: snap,
        });
        if res.ok && res.applied {
            // Quota is omitted from regular telemetry. Seed only newly configured or
            // account-switched Codex slots so a failed initial sync, a later import,
            // or an account switch recovers persisted quota readings.
            if self.inner.dataplane_platforms.codex {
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
            *self.inner.retry.lock() = None;
            self.inner.pushed.lock().reset();
            self.inner
                .auto_tier_checked_at
                .store(now_u64, Ordering::Release);
            *self.inner.last.lock() = Some(LastTopologyBuild {
                out,
                records_fingerprint: gathered.records_fingerprint,
                routing_version: gathered.routing_version,
            });
            if let Some(ref gs) = self.inner.google_ai_plan_store {
                gs.sync_standalone_envs_to_scheduler(&self.inner.engine);
            }
            let updated = self.push_telemetry(&gathered, false);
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
            self.mark_dirty(now_u64);
            let _ = self.push_telemetry(&gathered, false);
            false
        }
    }

    async fn tick(&self) {
        let _guard = self.inner.sync_lock.lock().await;
        let now_u64 = current_epoch_ms();
        let retry_due = self.inner.retry.lock().is_some_and(|(at, _)| now_u64 >= at);
        if retry_due {
            let _ = self.sync_topology_locked("config_sync_retry").await;
            return;
        }
        let last = self.inner.last.lock().clone();
        let Some(last) = last else {
            if self.inner.retry.lock().is_some() {
                return;
            }
            let _ = self.sync_topology_locked("initial").await;
            return;
        };
        let last_ver = last
            .out
            .snapshot
            .get("config_version")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let gathered = self.gather(last_ver).await;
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
            None if gathered.records_fingerprint != last.records_fingerprint => {
                Some("vm_records_changed")
            }
            None if gathered.routing_version != last.routing_version => Some("routing_changed"),
            None => None,
        };
        if let Some(reason) = drift_reason {
            let _ = self.sync_topology_locked(reason).await;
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
/// in-process Rust control plane exists. Without it (Node control plane, or none) the snapshots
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
        let merged = repo
            .merge_passive(&vm_id, &ev.grant, |existing, owner| {
                // A pre-lock clock would rank writes committed during our wait as future.
                let writer_now_ms = vm2_store.now_ms() as u64;
                let (next, changed, landed) =
                    apply_queued_codex_event(engine, existing, &ev, owner, writer_now_ms)?;
                credits_changed = changed;
                applied = landed;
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

/// Only the leader, before publishing its topology, can recognize a pre-fix
/// recreation. A delayed 401 or a standby snapshot must never promote itself.
pub(crate) async fn repair_recreated_codex_slots(
    files: &vm2_slot::vm_file::VmStore,
    store: &SchedulerPersistenceStore,
    slot_lock: impl Fn(&str) -> Arc<tokio::sync::Mutex<()>>,
) -> Result<usize, StoreError> {
    use crate::cp_routes::vm_codex::record_grant;
    use vm2_slot::jscompat_local::json::JsValue as SlotValue;
    use vm2_store::repos::codex_slot_runtime::CodexReplacement;

    let dir = files.vms_dir();
    let candidates = tokio::task::spawn_blocking(move || {
        vm2_slot::vm_file::scan_vm_records(&dir)
            .0
            .into_iter()
            .filter_map(|(id, record)| {
                let grant = record_grant(&record);
                (grant.version == Some(1)
                    && grant.account_key.starts_with("openai:")
                    && vm2_slot::kind::is_codex_vm(&SlotValue::Object(record)))
                .then_some((id, grant))
            })
            .collect::<HashMap<_, _>>()
    })
    .await
    .map_err(|_| StoreError::Config("Codex startup scan failed".into()))?;
    let ids = candidates.keys().cloned().collect::<Vec<_>>();
    let mut repaired = 0;
    for (id, previous) in store.load_codex_bindings(&ids).await? {
        let Some(disk) = candidates.get(&id) else {
            continue;
        };
        if previous.version <= disk.version
            || !previous.account_key.starts_with("openai:")
            || previous.account_key == disk.account_key
        {
            continue;
        }
        let lock = slot_lock(&id);
        let _guard = lock.lock().await;
        let credentials = read_codex_accounts(Path::new(files.project_root()), &id);
        if let Some(account) = credentials
            .first()
            .and_then(|account| account["chatgpt_account_id"].as_str())
            && vm2_schedcfg::codex::chatgpt_id_key(Some(account))
                .is_some_and(|key| key != disk.account_key.as_str())
        {
            continue;
        }
        let gateway_store::StoreDatabase::Postgres(pool) = store.db();
        let mut conn = pool
            .get()
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        let db_error = |e: vm2_store::StoreError| StoreError::Database(e.to_string());
        let pending = CodexReplacement::begin(&mut conn, &id, 2.0)
            .await
            .map_err(db_error)?;
        if !pending.is_retired_slot(&previous).await.map_err(db_error)? {
            continue;
        }
        let mut changed = false;
        files
            .update(&id, |record| {
                if record_grant(record) != *disk
                    || !vm2_slot::kind::is_codex_vm(&SlotValue::Object(record.clone()))
                {
                    return false;
                }
                let Some(SlotValue::Object(mut codex)) = record.get("codex").cloned() else {
                    return false;
                };
                codex.set("_token_version", SlotValue::Number(pending.version()));
                record.set("codex", SlotValue::Object(codex));
                changed = true;
                true
            })
            .map_err(|_| StoreError::Config("Codex startup generation update failed".into()))?;
        if changed {
            let mut owner = disk.clone();
            owner.version = Some(pending.version() as u64);
            let (accepted, _) = pending.commit(&owner).await.map_err(db_error)?.into_parts();
            if !accepted {
                return Err(StoreError::Database(
                    "Codex startup generation conflict".into(),
                ));
            }
            repaired += 1;
        }
    }
    Ok(repaired)
}

pub(crate) struct CodexPerSlotRefresher {
    project_root: PathBuf,
    runtime_view: Arc<dyn FleetSnapshotStore>,
    vm2_store: Option<vm2_store::Store>,
    list_cache_invalidator: Arc<OnceLock<CodexRuntimeListCacheInvalidator>>,
    token_url: String,
    locks: DashMap<String, Arc<tokio::sync::Mutex<()>>>,
    recent_rotations: DashMap<String, (String, u64)>,
}

impl CodexPerSlotRefresher {
    async fn repair_recreated_slots(
        &self,
        store: &SchedulerPersistenceStore,
    ) -> Result<usize, StoreError> {
        let files = vm2_slot::vm_file::VmStore::new(
            self.project_root.to_string_lossy().into_owned(),
            Arc::new(vm2_slot::util::SystemClock),
        );
        repair_recreated_codex_slots(&files, store, |id| self.slot_lock(id)).await
    }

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
        }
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
        self.locks
            .entry(vm_id.trim().to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub(crate) fn record_rotation(&self, vm_id: &str, access_token: &str) {
        let vm_id = vm_id.trim();
        let access_token = access_token.trim();
        if !vm_id.is_empty() && !access_token.is_empty() {
            self.recent_rotations
                .insert(vm_id.to_owned(), (access_token.to_owned(), Self::now_ms()));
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
            let Ok(Some(record)) = store.read(vm_id) else {
                return false;
            };
            let actual = crate::cp_routes::vm_codex::record_grant(&record);
            actual == grant
        };
        let stale = || CodexAccessRefreshOutcome::Skipped {
            reason: CompactString::const_new("account_changed"),
        };
        if !current() {
            return stale();
        }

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

        let proxy_url = self.runtime_view.get_vm(vm_id).and_then(|vm| {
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
        let raw_text = resp.text().await.unwrap_or_default();
        let payload: Value = serde_json::from_str(&raw_text).unwrap_or(Value::Null);

        if !current() {
            return stale();
        }
        if let Some(reason) = Self::is_grant_dead_oauth_error(status, &payload, &raw_text) {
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
    pub cache_sink: Arc<dyn CacheInvalidationSink>,
    pub dataplane: GatewayDataPlane,
    pub spec_registry: Arc<SpecRegistry>,
    pub spec_reload: SpecReloadCoordinator,
    pub price_catalog: Arc<PriceCatalog>,
    pub direct_dialer: Arc<ClusterDirectDialer>,
    pub agent_sessions: Arc<AgentSessionClient>,
    pub(crate) codex_per_slot_refresher: Arc<CodexPerSlotRefresher>,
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
        Self::open_with_handover(cfg, engine, None, true).await
    }

    pub async fn open_with_handover(
        cfg: &GatewayConfig,
        engine: Arc<SchedulerEngine>,
        handover: Option<Arc<HandoverCoordinator>>,
        rust_control_plane: bool,
    ) -> Result<Self, StoreError> {
        let store = Arc::new(GatewayStore::open(&cfg.to_store_config()).await?);
        let spec_registry = Arc::new(SpecRegistry::new(cfg.project_root.clone()));
        global_spec_registry().store_loaded((*spec_registry.current()).clone());

        let price_catalog = Arc::new(PriceCatalog::new());
        let direct_dialer = Arc::new(ClusterDirectDialer::new());

        let rust_topology_owner = cfg.topology_owner == TopologyOwner::Rust;
        let codex_vm2_store = vm2_store::Store::from_gateway(&store);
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
        if rust_topology_owner
            && cfg.dataplane_platforms.codex
            && is_active_leader(&engine, &handover)
        {
            codex_per_slot_refresher
                .repair_recreated_slots(&store.scheduler_store)
                .await?;
        }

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

        // Best-effort startup hydration: always establish authoritative topology & `self.nodes`
        // BEFORE hydrating the 5 persisted scheduler tables (including `credential_health_states`)
        // so credential locks, held seats, and daily reset timezones apply immediately on restart.
        let _ = refresh_price_catalog_from_db(&store.scheduler_store, &price_catalog).await;
        let _ = refresh_cluster_direct_links_from_db(&store.scheduler_store, &direct_dialer).await;
        let rust_topology_controller: Option<RustTopologyController> = if rust_topology_owner {
            let controller = RustTopologyController::new(
                cfg.project_root.clone(),
                cfg.data_dir.clone(),
                cfg.dataplane_platforms,
                Arc::clone(&engine),
                Arc::clone(&store),
                (!rust_control_plane).then(|| Arc::clone(&direct_dialer)),
                google_ai_plan_store.clone(),
            );
            if !controller.sync_topology("startup").await {
                if let Some(ref gs) = google_ai_plan_store {
                    gs.sync_standalone_envs_to_scheduler(&engine);
                }
            }
            Some(controller)
        } else {
            let _ = refresh_topology_from_db(
                &store.scheduler_store,
                store.runtime_view.as_ref(),
                &engine,
            )
            .await;
            if let Some(ref gs) = google_ai_plan_store {
                gs.sync_standalone_envs_to_scheduler(&engine);
            }
            None
        };
        if let Err(e) =
            hydrate_scheduler_state_from_store(&engine, &store.scheduler_store, "startup").await
        {
            warn!(error = %e, "best-effort startup scheduler state hydration failed");
        }
        if !rust_topology_owner {
            let _ = sync_runtime_vm_telemetry(store.runtime_view.as_ref(), &engine);
        }

        let cache_sink: Arc<dyn CacheInvalidationSink> =
            Arc::new(StoreCacheInvalidationSink::new(store.cache.clone()));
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
        let (codex_runtime_tx, mut codex_runtime_rx) =
            tokio::sync::mpsc::channel::<CodexRuntimePersistEvent>(CODEX_RUNTIME_QUEUE_CAPACITY);
        let codex_runtime_persist_hook =
            build_codex_runtime_persist_hook(engine.clone(), codex_runtime_tx);
        let codex_runtime_topology_trigger: Arc<OnceLock<CodexRuntimeTopologyTrigger>> =
            Arc::new(OnceLock::new());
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
        .with_gemini_client(gemini_client)
        .with_spec_registry(Arc::clone(&spec_registry))
        .with_price_catalog(Arc::clone(&price_catalog))
        .with_observability(store.observability.clone())
        .with_codex_runtime_persist_hook(codex_runtime_persist_hook)
        .with_anthropic_quota_persist_hook(anthropic_quota_persist_hook)
        .with_codex_per_slot_refresh_hook(Arc::clone(&codex_per_slot_refresher).as_hook())
        .with_codex_degraded_passive_hook(codex_degraded_passive_hook);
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

        // 0. When `KIN_SCHEDULER_TOPOLOGY_OWNER=rust`, supervise the 2s diff telemetry +
        //    45s heartbeat + drift::detect loop (initial startup snapshot already synced before
        //    5-table hydration; never yields to Node bootstrap).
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
                                let _ = controller.sync_topology("resync_wake").await;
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
                                vm_id: ev.vm_id,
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
                                Ok(Ok(_)) => {}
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
                store.cache.register_listener(move |prefixes, _reason| {
                    if should_wake_metadata_sync(prefixes) {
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
                            if !rust_topology_owner && !eng.is_control_plane_bootstrapped() {
                                let _ = refresh_topology_from_db(&sched_store, fleet.as_ref(), &eng).await;
                            }
                            if let Some(ref gs) = gap_store_sync {
                                let _ = gs.refresh_slot_prefs_from_storage().await;
                                gs.sync_standalone_envs_to_scheduler(&eng);
                            }
                            if !rust_topology_owner {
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
                            if !rust_topology_owner && !eng.is_control_plane_bootstrapped() {
                                let _ = refresh_topology_from_db(&sched_store, fleet.as_ref(), &eng).await;
                            }
                            if let Some(ref gs) = gap_store_sync {
                                let _ = gs.refresh_slot_prefs_from_storage().await;
                                gs.sync_standalone_envs_to_scheduler(&eng);
                            }
                            if !rust_topology_owner {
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
            cache_sink,
            dataplane,
            spec_registry,
            spec_reload,
            price_catalog,
            direct_dialer,
            agent_sessions,
            codex_per_slot_refresher,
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

    /// A standby may only change files after the departing leader has released flock.
    pub(crate) async fn repair_promoted_codex_slots(&self) -> Result<(), StoreError> {
        if let Some(controller) = &self.rust_topology_controller
            && controller.inner.dataplane_platforms.codex
            && self
                .codex_per_slot_refresher
                .repair_recreated_slots(&self.store.scheduler_store)
                .await?
                > 0
            && !controller.sync_topology("codex_recreation").await
        {
            return Err(StoreError::Config(
                "Codex repaired topology unavailable".into(),
            ));
        }
        Ok(())
    }

    /// Synchronously ensure topology & `self.nodes` are populated before hydration
    /// (used prior to blue-green `SIGUSR2` standby promotion).
    pub async fn sync_topology_now(&self, reason: &str) {
        if let Some(ref controller) = self.rust_topology_controller {
            let _ = controller.sync_topology(reason).await;
        } else if !self.engine.is_control_plane_bootstrapped() {
            let _ = refresh_topology_from_db(
                &self.store.scheduler_store,
                self.store.runtime_view.as_ref(),
                &self.engine,
            )
            .await;
        }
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
        self.vm2_risk_engine.shutdown();
        self.store.close_background_watchers();

        let tasks = std::mem::take(&mut self.bg_tasks);
        if tasks.is_empty() {
            return;
        }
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
        let path = |cluster| RustTopologyController::data_path_for(&vm, cluster, Some(&dialer));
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
        inventory.resolve(parse_gemini_host_list(list), start);
        let before_expiry = start + GEMINI_HOST_LIST_MAX_AGE - Duration::from_millis(1);
        let cached = inventory.resolve(None, before_expiry).unwrap();
        assert_eq!(cached.environments[0]["id"], "slot-a");
        assert!(cached.payload_mode_subscription);
        let expiry = start + GEMINI_HOST_LIST_MAX_AGE;
        assert!(inventory.resolve(None, expiry).is_none());
        let later = expiry + Duration::from_secs(1);
        assert!(inventory.resolve(None, later).is_none());
        let recovered = inventory
            .resolve(parse_gemini_host_list(list), later)
            .unwrap();
        assert_eq!(recovered.environments.len(), 1);
    }

    #[test]
    fn gemini_host_list_distinguishes_invalid_and_authoritative_empty() {
        let mut inventory = GeminiHostInventory::default();
        let now = tokio::time::Instant::now();
        let list = br#"{"environments":[{"id":"slot-a"}]}"#;
        inventory.resolve(parse_gemini_host_list(list), now);
        for invalid in [
            "{",
            "{}",
            r#"{"environments":null}"#,
            r#"{"environments":[{}]}"#,
            r#"{"environments":[{"id":"slot-b"},{"id":"?"}]}"#,
        ] {
            let view = inventory
                .resolve(parse_gemini_host_list(invalid.as_bytes()), now)
                .unwrap();
            assert_eq!(view.environments[0]["id"], "slot-a");
        }
        let empty = parse_gemini_host_list(br#"{"environments":[]}"#);
        let cleared = inventory.resolve(empty, now).unwrap();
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
        let sched_store = if let Some(base_pg) = std::env::var("VM2API_TEST_PG_URL")
            .ok()
            .or_else(|| std::env::var("TEST_PG_URL").ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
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
            dataplane_mode: DataplaneMode::All,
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

        // Simulate hosted Node bootstrap -> control_plane_bootstrapped = true and refresh_topology_from_db becomes no-op.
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
}
