//! Package P7 (代理 / 池 / 集群) service ports.
//!
//! The P7 handlers (`handlers::{vm_pools, proxies, cluster}`) read and write through these ports;
//! vm2d wires the production implementations (vm2-store, the vm2-slot exit controller, the
//! vm2-cluster manager). `None` in [`crate::state::PanelInner::p7`] means the panel runs without
//! them (framework tests): the P7 routes then answer Node's generic 500.

use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;

/// Slot records as the P7 routes read them (`listVms(projectRoot)` views, file order).
#[async_trait]
pub trait SlotViews: Send + Sync {
    /// `listVms(cfg.paths.project)`: credential-free summaries in file-name order.
    async fn list(&self) -> Vec<Value>;
}

/// Gemini (Gemini) accounts the host knows (`geminiEnvIdsForPools`, panel-routes.mjs:1254-1266).
#[async_trait]
pub trait GeminiInventory: Send + Sync {
    /// `None` when the host cannot be asked (Node `null`).
    async fn env_ids(&self) -> Option<Vec<String>>;
}

/// Scheduler side effects of pool writes.
#[async_trait]
pub trait SchedulerHooks: Send + Sync {
    /// `notifySchedulerConfigChanged(reason)` (vm-pools routes).
    fn config_changed(&self, reason: &str);

    /// Clear the live binding and flush its routing update before returning.
    async fn delete_sticky(
        &self,
        query: scheduler_proto::StickyQuery,
    ) -> Result<usize, &'static str>;
}

/// Values that depend on the live routing config.
#[async_trait]
pub trait RoutingView: Send + Sync {
    /// `buildOutboundProfile(ctx.routingConfig)` (`admin/outbound-profile.mjs`): preset, CLI
    /// version, entrypoint, user agent, default beta header. vm2d computes it with vm2-slot
    /// `kernel_config` + vm2-dataplane (`official_claude_cli_ua`, spec default betas).
    fn outbound_profile(&self) -> Value;

    /// `GET /api/panel/client-releases`: cached official Claude CLI & Desktop latest releases
    /// combined with the effective `routing.compatibility.client_version_gate` config.
    async fn client_releases(&self) -> Value {
        let now_ms = vm2_jscompat::time::now_millis() as i64;
        vm2_admission::build_client_releases_payload(None, &Value::Null, now_ms)
    }

    /// `POST /api/panel/client-releases/refresh`: trigger an immediate upstream release check
    /// and return the refreshed payload.
    async fn refresh_client_releases(&self) -> Value {
        self.client_releases().await
    }
}

/// Routing not wired: the Node defaults for an empty routing config.
pub struct DefaultRouting;

#[async_trait]
impl RoutingView for DefaultRouting {
    fn outbound_profile(&self) -> Value {
        Value::Null
    }
}

/// Everything the P7 routes need.
#[derive(Clone)]
pub struct P7Deps {
    pub store: vm2_store::Store,
    pub slots: Arc<dyn SlotViews>,
    pub gemini: Arc<dyn GeminiInventory>,
    pub scheduler: Arc<dyn SchedulerHooks>,
    pub routing: Arc<dyn RoutingView>,
    /// Proxy pool + exit controller (`/api/panel/proxies*`, `allocate-proxy`).
    pub proxies: Option<Arc<crate::handlers::proxies::ProxyService>>,
    /// Cluster manager (`/api/panel/cluster/*`, slot migration).
    pub cluster: Option<Arc<dyn crate::handlers::cluster::ClusterApi>>,
    /// The cluster routes' read cache (`cachedRead`, container TTY cache).
    pub cluster_cache: Arc<crate::handlers::cluster::ClusterCache>,
    /// Plain machines (`/api/panel/machines/*`).
    pub machines: Option<Arc<vm2_cluster::machines::Machines>>,
}

/// No slots.
pub struct NoSlotViews;

#[async_trait]
impl SlotViews for NoSlotViews {
    async fn list(&self) -> Vec<Value> {
        Vec::new()
    }
}

/// Gemini host unreachable (`null`).
pub struct NoGemini;

#[async_trait]
impl GeminiInventory for NoGemini {
    async fn env_ids(&self) -> Option<Vec<String>> {
        None
    }
}

/// Scheduler hooks that do nothing.
pub struct NoSchedulerHooks;

#[async_trait]
impl SchedulerHooks for NoSchedulerHooks {
    fn config_changed(&self, _reason: &str) {}

    async fn delete_sticky(&self, _: scheduler_proto::StickyQuery) -> Result<usize, &'static str> {
        Err("scheduler_unavailable")
    }
}

/// The panel was built without P7 deps: Node's generic 500.
pub fn missing() -> axum::response::Response {
    crate::response::internal_error()
}
