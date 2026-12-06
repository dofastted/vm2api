use crate::cache_bridge::StoreCacheInvalidationSink;
use crate::config::{DataplaneMode, GatewayConfig};
use crate::handover::{GatewayRole, HandoverCoordinator};
use crate::proxy::GatewayDataPlane;
use gateway_proto::{
    CLOUD_SPEC_REL_PATH, OVERRIDE_SPEC_REL_PATH, SPEC_OVERRIDE_ENV, SpecRegistry, SpecSourceTier,
    global_spec_registry,
};
use gateway_risk::{
    CragLicenseVerifier, JevHttpRequest, JevHttpResponse, JevHttpTransport, JevTransportError,
    LocalCragLicenseVerifier, PreDispatchGate, RemoteHttpJevClassifier, UnifiedPreDispatchGate,
};
use gateway_store::{
    DbBackend, FleetSnapshotStore, GatewayStore, StoreError, spawn_pg_notify_listener,
    spawn_redis_invalidation_subscriber, spawn_redis_reconnect_supervisor,
};
use gateway_upstream::{
    ApiDirectClient, CodexUdsClient, CragGeminiClient, CragUdsClient, FailoverRunner,
};
use scheduler_core::SchedulerEngine;
use scheduler_daemon::router::CacheInvalidationSink;
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};
use tokio::sync::watch;
use tracing::{info, warn};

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
    pub db_driver: DbBackend,
    pub pg_pool_size: usize,
    pub pg_pool_available: usize,
    pub redis_configured: bool,
    pub redis_connected: bool,
    pub redis_circuit_open: bool,
    pub l2_errors: u64,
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
            db_driver: store_stats.db_driver,
            pg_pool_size: store_stats.pg_pool_size,
            pg_pool_available: store_stats.pg_pool_available,
            redis_configured: store_stats.redis_configured,
            redis_connected: store_stats.redis_connected,
            redis_circuit_open: store_stats.redis_circuit_open,
            l2_errors: store_stats.l2_errors,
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
    /// to every active CRAG slot over its UDS socket.
    pub async fn reload_and_fanout(&self, override_path: Option<&Path>) -> SpecReloadApiResponse {
        let outcome = self.registry.reload_with_override_path(override_path);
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
                    Ok(_) => {
                        crag_slots.reloaded += 1;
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

        SpecReloadApiResponse {
            ok: true,
            reloaded: true,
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

/// Fully wired production Rust dataplane runtime connecting all workspace crates and
/// supervising every background task via a unified `tokio::sync::watch` cancellation channel.
pub struct WiredGatewayRuntime {
    pub store: Arc<GatewayStore>,
    pub cache_sink: Arc<dyn CacheInvalidationSink>,
    pub dataplane: GatewayDataPlane,
    pub spec_registry: Arc<SpecRegistry>,
    pub spec_reload: SpecReloadCoordinator,
    shutdown_tx: watch::Sender<bool>,
    bg_tasks: Vec<(&'static str, tokio::task::JoinHandle<()>)>,
    task_names: Vec<&'static str>,
}

impl WiredGatewayRuntime {
    pub async fn open(
        cfg: &GatewayConfig,
        engine: Arc<SchedulerEngine>,
    ) -> Result<Self, StoreError> {
        let store = Arc::new(GatewayStore::open(&cfg.to_store_config()).await?);
        let spec_registry = Arc::new(SpecRegistry::new(cfg.project_root.clone()));
        global_spec_registry().store_loaded((*spec_registry.current()).clone());

        let cache_sink: Arc<dyn CacheInvalidationSink> =
            Arc::new(StoreCacheInvalidationSink::new(store.cache.clone()));
        let jev_classifier = Arc::new(RemoteHttpJevClassifier::new(ReqwestJevTransport::new()));
        let pre_dispatch: Arc<dyn PreDispatchGate> = Arc::new(
            UnifiedPreDispatchGate::with_classifier(store.risk.clone(), jev_classifier),
        );
        let license_verifier: Arc<dyn CragLicenseVerifier> =
            Arc::new(LocalCragLicenseVerifier::new());
        let crag_client = Arc::new(CragUdsClient::new(
            cfg.project_root.clone(),
            store.runtime_view.clone(),
            license_verifier,
        ));
        let api_direct_client =
            Arc::new(ApiDirectClient::default().with_spec_registry(Arc::clone(&spec_registry)));
        let codex_client = Arc::new(CodexUdsClient::new(
            cfg.project_root.clone(),
            store.runtime_view.clone(),
            Arc::clone(&api_direct_client),
        ));
        let gemini_client = Arc::new(CragGeminiClient::new(
            cfg.project_root.clone(),
            store.runtime_view.clone(),
            Arc::clone(&api_direct_client),
        ));
        let failover = Arc::new(
            FailoverRunner::new(
                engine,
                store.auth.clone(),
                store.runtime_view.clone(),
                store.logs.clone(),
                Arc::clone(&pre_dispatch),
                Arc::clone(&crag_client),
                api_direct_client,
            )
            .with_codex_client(codex_client)
            .with_gemini_client(gemini_client)
            .with_spec_registry(Arc::clone(&spec_registry)),
        );
        let spec_reload = SpecReloadCoordinator::new(
            Arc::clone(&spec_registry),
            Some(store.runtime_view.clone()),
            Some(crag_client),
        );
        let dataplane = GatewayDataPlane {
            auth_store: store.auth.clone(),
            fleet_store: store.runtime_view.clone(),
            pre_dispatch,
            failover,
            log_sink: store.logs.clone(),
        };

        let (shutdown_tx, _) = watch::channel(false);
        let mut bg_tasks: Vec<(&'static str, tokio::task::JoinHandle<()>)> = Vec::new();
        let mut task_names: Vec<&'static str> = vec![
            "log_sink_flusher",
            "risk_snapshot_refresher",
            "runtime_view_watcher",
        ];

        // 1. Billing write-behind batch flusher (always active).
        let billing_handle = store.auth.spawn_billing_flusher_with_shutdown(
            Duration::from_millis(250),
            256,
            shutdown_tx.subscribe(),
        );
        bg_tasks.push(("billing_flusher", billing_handle));
        task_names.push("billing_flusher");

        // 1b. Protocol spec file hot-reload watcher (override & cloud CRAG spec).
        let spec_watcher = spawn_spec_hot_reload_watcher(
            cfg.project_root.clone(),
            spec_reload.clone(),
            Duration::from_secs(2),
            shutdown_tx.subscribe(),
        );
        bg_tasks.push(("spec_hot_reload_watcher", spec_watcher));
        task_names.push("spec_hot_reload_watcher");

        // 2. PG18 `LISTEN vm2api_cache_invalidate` dedicated auto-reconnecting listener.
        if cfg.db_driver == DbBackend::Postgres {
            if let Some(ref db_url) = cfg.database_url {
                let pg_listener = spawn_pg_notify_listener(
                    db_url.clone(),
                    Arc::clone(&store.cache),
                    shutdown_tx.subscribe(),
                );
                bg_tasks.push(("pg_notify_listener", pg_listener));
                task_names.push("pg_notify_listener");
            }
        }

        // 3. Redis 8 Pub/Sub invalidation subscriber + circuit-breaker reconnect supervisor.
        if let Some(ref redis_url) = cfg.redis_url {
            let redis_sub = spawn_redis_invalidation_subscriber(
                redis_url.clone(),
                Arc::clone(&store.cache),
                shutdown_tx.subscribe(),
            );
            bg_tasks.push(("redis_invalidation_subscriber", redis_sub));
            task_names.push("redis_invalidation_subscriber");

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
            shutdown_tx,
            bg_tasks,
            task_names,
        })
    }

    pub fn background_task_names(&self) -> Vec<&'static str> {
        self.task_names.clone()
    }

    /// Immediately signal cancellation, close store watchers, and abort supervised background tasks.
    pub fn stop_background_jobs(&mut self) {
        let _ = self.shutdown_tx.send(true);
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
