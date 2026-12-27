pub mod auth;
pub mod cache;
pub mod codex_grant;
pub mod config;
pub mod crypto;
pub mod db;
pub mod endpoint_proxy;
pub mod error;
pub mod log_sink;
pub mod migrations;
pub mod models;
pub mod observability;
pub mod resource_scope;
pub mod risk_store;
pub mod runtime_view;
pub mod scheduler_persistence;
pub mod topology_inputs;
pub mod traits;
pub mod vm2_risk_repo;

pub use auth::*;
pub use cache::*;
pub use config::*;
pub use crypto::*;
pub use db::*;
pub use endpoint_proxy::*;
pub use error::*;
pub use log_sink::*;
pub use migrations::*;
pub use models::*;
pub use observability::*;
pub use risk_store::*;
pub use runtime_view::*;
pub use scheduler_persistence::*;
pub use traits::*;

use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

/// Lightweight operational health & saturation snapshot for `/internal/v1/gateway/stats`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StoreHealthStats {
    pub db_driver: DbBackend,
    pub pg_pool_size: usize,
    pub pg_pool_available: usize,
    pub redis_configured: bool,
    pub redis_connected: bool,
    pub redis_circuit_open: bool,
    #[serde(default)]
    pub redis_state_configured: bool,
    #[serde(default)]
    pub redis_state_connected: bool,
    #[serde(default)]
    pub redis_state_circuit_open: bool,
    #[serde(default)]
    pub redis_state_separate: bool,
    pub l2_errors: u64,
    #[serde(default)]
    pub state_l2_errors: u64,
    pub log_queue_depth: usize,
    pub log_inflight: usize,
    pub billing_pending: usize,
    /// Finished requests which are not charged yet. Counts only requests with a hold.
    #[serde(default)]
    pub billing_uncharged_requests: usize,
    /// All bills in memory, also those which are charged and only wait for
    /// their cache refresh.
    #[serde(default)]
    pub billing_staged_bills: usize,
}

/// Unified bundle wiring all concrete `gateway-store` implementations together
/// around a shared `StoreDatabase` and `GatewayCache` (`CacheInvalidator`).
pub struct GatewayStore {
    pub db: StoreDatabase,
    pub cache: Arc<GatewayCache>,
    pub auth: Arc<GatewayAuthStore>,
    pub logs: Arc<GatewayLogSink>,
    pub runtime_view: Arc<RuntimeViewStore>,
    pub risk: Arc<RiskSnapshotStore>,
    pub observability: Arc<GatewayObservabilityStore>,
    pub scheduler_store: Arc<SchedulerPersistenceStore>,
    pub vm2_risk: vm2_risk_repo::Vm2RiskStore,
}

impl GatewayStore {
    /// Open and wire all `gateway-store` subsystems from `StoreConfig`.
    pub async fn open(config: &StoreConfig) -> Result<Self, StoreError> {
        let db = StoreDatabase::open(config)?;
        let cache = Arc::new(
            GatewayCache::connect(GatewayCacheConfig {
                key_prefix: config.redis_key_prefix.clone(),
                redis_url: config.redis_url.clone(),
                redis_state_url: config.redis_state_url.clone(),
                command_timeout: Duration::from_millis(
                    config.redis_command_timeout_ms.clamp(200, 30_000),
                ),
                connect_timeout: Duration::from_millis(
                    config.redis_connect_timeout_ms.clamp(500, 30_000),
                ),
                ..GatewayCacheConfig::default()
            })
            .await,
        );

        let auth = GatewayAuthStore::new(
            db.clone(),
            Arc::clone(&cache),
            AuthStoreConfig {
                panel_sessions_file: Some(config.data_dir.join("panel-sessions.json")),
                ..AuthStoreConfig::default()
            },
        );
        let logs = GatewayLogSink::new_with_cache(
            db.clone(),
            Some(Arc::clone(&cache)),
            LogSinkConfig::default(),
        );
        let runtime_view = RuntimeViewStore::new(
            RuntimeViewConfig::from_store_config(config),
            Some(db.clone()),
            Some(Arc::clone(&cache)),
        )?;
        let risk = RiskSnapshotStore::new(
            db.clone(),
            Arc::clone(&cache),
            RiskStoreConfig {
                distill_rules_root: Some(config.project_root.clone()),
                ..RiskStoreConfig::default()
            },
        );
        let observability = GatewayObservabilityStore::new(
            db.clone(),
            Some(Arc::clone(&cache)),
            config.data_dir.clone(),
        );
        observability.attach_routing(runtime_view.clone());
        let scheduler_store = Arc::new(SchedulerPersistenceStore::new(db.clone()));
        let vm2_risk = vm2_risk_repo::Vm2RiskStore::new(db.clone(), Arc::clone(&cache));

        // Best-effort initial async warmups (empty DBs in tests succeed cleanly).
        let _ = runtime_view.refresh_api_endpoints_from_db().await;
        let _ = runtime_view.refresh_vm_runtime_states_from_db().await;
        let _ = risk.refresh_all().await;
        let _ = vm2_risk.refresh_pool_client_policies().await;

        Ok(Self {
            db,
            cache,
            auth,
            logs,
            runtime_view,
            risk,
            observability,
            scheduler_store,
            vm2_risk,
        })
    }

    /// Return a cheap in-memory health & queue depth snapshot for ops observability.
    pub fn health_stats(&self) -> StoreHealthStats {
        let (pg_pool_size, pg_pool_available) = self.db.pg_pool_status().unwrap_or((0, 0));
        let log_stats = self.logs.stats();
        let log_queue_depth =
            log_stats.pending_usage + log_stats.pending_attempts + log_stats.pending_debug;
        StoreHealthStats {
            db_driver: self.db.backend(),
            pg_pool_size,
            pg_pool_available,
            redis_configured: self.cache.is_redis_configured(),
            redis_connected: self.cache.has_redis(),
            redis_circuit_open: self.cache.is_redis_circuit_open(),
            redis_state_configured: self.cache.is_state_redis_configured(),
            redis_state_connected: self.cache.has_state_redis(),
            redis_state_circuit_open: self.cache.is_state_redis_circuit_open(),
            redis_state_separate: self.cache.has_separate_state_redis(),
            l2_errors: self.cache.l2_error_count(),
            state_l2_errors: self.cache.state_l2_error_count(),
            log_queue_depth,
            log_inflight: log_stats.inflight,
            billing_pending: self.auth.pending_billing_count(),
            billing_uncharged_requests: self.auth.uncharged_request_count(),
            billing_staged_bills: self.auth.staged_bill_count(),
        }
    }

    /// Stop internal background watchers (`RuntimeViewStore` inotify + `RiskSnapshotStore` refresher)
    /// during graceful shutdown or blue-green handover.
    pub fn close_background_watchers(&self) {
        self.runtime_view.close();
        self.risk.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn truncate_utf8_bytes_preserves_char_boundaries() {
        let s = "abc你好世界";
        assert_eq!(truncate_utf8_bytes(s, 3), "abc");
        assert_eq!(truncate_utf8_bytes(s, 4), "abc");
        assert_eq!(truncate_utf8_bytes(s, 5), "abc");
        assert_eq!(truncate_utf8_bytes(s, 6), "abc你");
        assert_eq!(truncate_utf8_bytes(s, 100), s);
    }

    #[test]
    fn concurrency_permit_invokes_drop_callback() {
        let released = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&released);
        {
            let _permit = ConcurrencyPermit::new(
                "ak_1",
                "tok_1",
                Some(Box::new(move || {
                    flag.store(true, Ordering::SeqCst);
                })),
            );
            assert!(!released.load(Ordering::SeqCst));
        }
        assert!(released.load(Ordering::SeqCst));
    }
}
