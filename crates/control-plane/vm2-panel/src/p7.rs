use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;

#[async_trait]
pub trait SlotViews: Send + Sync {
    async fn list(&self) -> Vec<Value>;
}

#[async_trait]
pub trait GeminiInventory: Send + Sync {
    async fn env_ids(&self) -> Option<Vec<String>>;

    async fn proxy_usage(
        &self,
        _rows: &[vm2_slot::jscompat_local::json::JsObject],
        _page: &[Value],
        _limit: usize,
    ) -> Option<std::collections::HashMap<String, vm2_slot::exit::GeminiBinding>> {
        None
    }
}

#[async_trait]
pub trait SchedulerHooks: Send + Sync {
    fn config_changed(&self, reason: &str);

    /// Clear the live binding and flush its routing update before returning.
    async fn delete_sticky(
        &self,
        query: scheduler_proto::StickyQuery,
    ) -> Result<usize, &'static str>;
}

#[async_trait]
pub trait RoutingView: Send + Sync {
    fn outbound_profile(&self) -> Value;

    async fn client_releases(&self) -> Value {
        let now_ms = vm2_jscompat::time::now_millis() as i64;
        vm2_admission::build_client_releases_payload(None, &Value::Null, now_ms)
    }

    async fn refresh_client_releases(&self) -> Value {
        self.client_releases().await
    }
}

pub struct DefaultRouting;

#[async_trait]
impl RoutingView for DefaultRouting {
    fn outbound_profile(&self) -> Value {
        Value::Null
    }
}

#[derive(Clone)]
pub struct P7Deps {
    pub store: vm2_store::Store,
    pub slots: Arc<dyn SlotViews>,
    pub gemini: Arc<dyn GeminiInventory>,
    pub scheduler: Arc<dyn SchedulerHooks>,
    pub routing: Arc<dyn RoutingView>,
    pub proxies: Option<Arc<crate::handlers::proxies::ProxyService>>,
    pub cluster: Option<Arc<dyn crate::handlers::cluster::ClusterApi>>,
    pub cluster_cache: Arc<crate::handlers::cluster::ClusterCache>,
    pub machines: Option<Arc<vm2_cluster::machines::Machines>>,
}

pub struct NoSlotViews;

#[async_trait]
impl SlotViews for NoSlotViews {
    async fn list(&self) -> Vec<Value> {
        Vec::new()
    }
}

pub struct NoGemini;

#[async_trait]
impl GeminiInventory for NoGemini {
    async fn env_ids(&self) -> Option<Vec<String>> {
        None
    }
}

pub struct NoSchedulerHooks;

#[async_trait]
impl SchedulerHooks for NoSchedulerHooks {
    fn config_changed(&self, _reason: &str) {}

    async fn delete_sticky(&self, _: scheduler_proto::StickyQuery) -> Result<usize, &'static str> {
        Err("scheduler_unavailable")
    }
}

pub fn missing() -> axum::response::Response {
    crate::response::internal_error()
}
