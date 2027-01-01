use crate::mutation::MutationPlan;
use crate::store::StoreError;
use async_trait::async_trait;
use http::{HeaderValue, StatusCode, header::HeaderName};
use serde_json::{Map, Value};

#[derive(Clone, Debug)]
pub enum ManagedKeyOutcome {
    Invalid,
    Valid,
    Rejected {
        status: StatusCode,
        body: Value,
        headers: Vec<(HeaderName, HeaderValue)>,
    },
}

#[async_trait]
pub trait ManagedKeyAuth: Send + Sync {
    async fn classify(&self, token: &str, method: &str, path: &str) -> ManagedKeyOutcome;
}

pub struct NoManagedKeys;

#[async_trait]
impl ManagedKeyAuth for NoManagedKeys {
    async fn classify(&self, _token: &str, _method: &str, _path: &str) -> ManagedKeyOutcome {
        ManagedKeyOutcome::Invalid
    }
}

#[async_trait]
pub trait OwnershipResolver: Send + Sync {
    async fn vm_owner(&self, vm_id: &str) -> Result<Option<Option<String>>, StoreError>;
    async fn proxy_owner(&self, proxy_id: &str) -> Result<Option<Option<String>>, StoreError>;
}

pub struct NoResources;

#[async_trait]
impl OwnershipResolver for NoResources {
    async fn vm_owner(&self, _vm_id: &str) -> Result<Option<Option<String>>, StoreError> {
        Ok(None)
    }

    async fn proxy_owner(&self, _proxy_id: &str) -> Result<Option<Option<String>>, StoreError> {
        Ok(None)
    }
}

#[async_trait]
pub trait MigrationGate: Send + Sync {
    async fn migration_busy(&self, vm_id: &str) -> bool;
}

pub struct NoMigrations;

#[async_trait]
impl MigrationGate for NoMigrations {
    async fn migration_busy(&self, _vm_id: &str) -> bool {
        false
    }
}

pub trait MutationObserver: Send + Sync {
    fn on_mutation(
        &self,
        method: &str,
        path: &str,
        plan: Option<&MutationPlan>,
        sync_scheduler: bool,
    );
}

pub struct NoopMutations;

impl MutationObserver for NoopMutations {
    fn on_mutation(
        &self,
        _method: &str,
        _path: &str,
        _plan: Option<&MutationPlan>,
        _sync_scheduler: bool,
    ) {
    }
}

pub trait MeExtras: Send + Sync {
    fn extras(&self) -> Map<String, Value>;
}

pub struct NoMeExtras;

impl MeExtras for NoMeExtras {
    fn extras(&self) -> Map<String, Value> {
        Map::new()
    }
}

#[async_trait]
pub trait SlotDirectory: Send + Sync {
    async fn list_views(&self) -> Vec<Value>;
    async fn reclaim_assigned(&self, owner_user_id: &str) -> Result<Vec<String>, String>;
}

pub struct NoSlots;

#[async_trait]
impl SlotDirectory for NoSlots {
    async fn list_views(&self) -> Vec<Value> {
        Vec::new()
    }

    async fn reclaim_assigned(&self, _owner_user_id: &str) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }
}

#[derive(Clone)]
pub struct PanelData {
    pub store: vm2_store::Store,
    pub slots: std::sync::Arc<dyn SlotDirectory>,
    pub key_usage: std::sync::Arc<dyn KeyUsageStats>,
    pub default_key_concurrency: f64,
    pub live_default_key_concurrency: Option<std::sync::Arc<dyn Fn() -> f64 + Send + Sync>>,
    pub key_snapshot:
        Option<std::sync::Arc<dyn Fn() -> scheduler_proto::ConfigSnapshot + Send + Sync>>,
    pub key_list_cache: std::sync::Arc<crate::swr::PanelCache>,
    pub facts: std::sync::Arc<dyn OnboardingFacts>,
    pub key_inflight: std::sync::Arc<dyn KeyInflight>,
}

#[derive(serde::Deserialize)]
pub struct DispatchHint {
    pub request_id: String,
    pub api_key_id: String,
    pub model: Option<String>,
    pub vm_id: Option<String>,
}

#[async_trait]
pub trait KeyInflight: Send + Sync {
    fn process_inflight(&self, key_id: &str) -> u64;
    fn live_inflight_by_key(&self) -> std::collections::HashMap<String, u64>;
    async fn dispatch_hints(&self, _ids: &[&str]) -> Vec<DispatchHint> {
        Vec::new()
    }
}

pub struct NoKeyInflight;

impl KeyInflight for NoKeyInflight {
    fn process_inflight(&self, _key_id: &str) -> u64 {
        0
    }
    fn live_inflight_by_key(&self) -> std::collections::HashMap<String, u64> {
        std::collections::HashMap::new()
    }
}

impl PanelData {
    pub fn new(store: vm2_store::Store, slots: std::sync::Arc<dyn SlotDirectory>) -> Self {
        let clock_store = store.clone();
        let key_list_cache = std::sync::Arc::new(crate::swr::PanelCache::new(std::sync::Arc::new(
            move || clock_store.now_ms(),
        )));
        // A write on a peer bypasses this process's HTTP mutation middleware.
        let weak = std::sync::Arc::downgrade(&key_list_cache);
        store.cache().register_listener(move |prefixes, _| {
            if prefixes
                .iter()
                .any(|p| matches!(p.as_str(), "dash:" | "dash:panel:"))
                && let Some(cache) = weak.upgrade()
            {
                cache.invalidate_namespace("panel");
            }
        });
        Self {
            store,
            slots,
            key_usage: std::sync::Arc::new(NoKeyUsage),
            default_key_concurrency: 20.0,
            live_default_key_concurrency: None,
            key_snapshot: None,
            key_list_cache,
            facts: std::sync::Arc::new(NoOnboardingFacts),
            key_inflight: std::sync::Arc::new(NoKeyInflight),
        }
    }

    pub fn effective_default_key_concurrency(&self) -> f64 {
        self.live_default_key_concurrency
            .as_ref()
            .map(|f| f())
            .unwrap_or(self.default_key_concurrency)
    }
}

#[async_trait]
pub trait KeyUsageStats: Send + Sync {
    async fn key_usage_stats(&self, api_key_id: &str, days: u32) -> Result<Value, String>;
}

pub struct NoKeyUsage;

#[async_trait]
impl KeyUsageStats for NoKeyUsage {
    async fn key_usage_stats(&self, _api_key_id: &str, _days: u32) -> Result<Value, String> {
        Ok(Value::Null)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct NoData;

impl axum::response::IntoResponse for NoData {
    fn into_response(self) -> axum::response::Response {
        crate::response::internal_error()
    }
}

#[async_trait]
pub trait OnboardingFacts: Send + Sync {
    async fn visible_proxy_count(&self, role: &str, owner_user_id: Option<&str>) -> usize;
    async fn has_successful_request(&self, owner_user_id: Option<&str>) -> bool;
    async fn apply_usage_profile(&self, mode: &str) -> Result<(), String>;
}

pub struct NoOnboardingFacts;

#[async_trait]
impl OnboardingFacts for NoOnboardingFacts {
    async fn visible_proxy_count(&self, _role: &str, _owner: Option<&str>) -> usize {
        0
    }
    async fn has_successful_request(&self, _owner: Option<&str>) -> bool {
        false
    }
    async fn apply_usage_profile(&self, _mode: &str) -> Result<(), String> {
        Err("usage profiles are not available".to_owned())
    }
}
