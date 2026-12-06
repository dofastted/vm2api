use crate::cache_bridge::StoreCacheInvalidationSink;
use crate::config::{DataplaneMode, GatewayConfig};
use crate::handover::{GatewayRole, HandoverCoordinator};
use crate::proxy::GatewayDataPlane;
use gateway_risk::{
    CragLicenseVerifier, LocalCragLicenseVerifier, PreDispatchGate, UnifiedPreDispatchGate,
};
use gateway_store::{
    DbBackend, GatewayStore, StoreError, spawn_pg_notify_listener,
    spawn_redis_invalidation_subscriber, spawn_redis_reconnect_supervisor,
};
use gateway_upstream::{ApiDirectClient, CragUdsClient, FailoverRunner};
use scheduler_core::SchedulerEngine;
use scheduler_daemon::router::CacheInvalidationSink;
use serde::Serialize;
use std::sync::Arc;
use std::time::Duration;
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

/// Fully wired production Rust dataplane runtime connecting all workspace crates and
/// supervising every background task via a unified `tokio::sync::watch` cancellation channel.
pub struct WiredGatewayRuntime {
    pub store: Arc<GatewayStore>,
    pub cache_sink: Arc<dyn CacheInvalidationSink>,
    pub dataplane: GatewayDataPlane,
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
        let cache_sink: Arc<dyn CacheInvalidationSink> =
            Arc::new(StoreCacheInvalidationSink::new(store.cache.clone()));
        let pre_dispatch: Arc<dyn PreDispatchGate> =
            Arc::new(UnifiedPreDispatchGate::new(store.risk.clone()));
        let license_verifier: Arc<dyn CragLicenseVerifier> =
            Arc::new(LocalCragLicenseVerifier::new());
        let crag_client = Arc::new(CragUdsClient::new(
            cfg.project_root.clone(),
            store.runtime_view.clone(),
            license_verifier,
        ));
        let api_direct_client = Arc::new(ApiDirectClient::default());
        let failover = Arc::new(FailoverRunner::new(
            engine,
            store.auth.clone(),
            store.runtime_view.clone(),
            store.logs.clone(),
            Arc::clone(&pre_dispatch),
            crag_client,
            api_direct_client,
        ));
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
