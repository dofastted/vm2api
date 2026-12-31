pub mod admin;
pub mod catalog;
pub mod dashboard;
pub mod pools;
pub mod preview;
pub mod scheduler;

use crate::routes::spec::Method;
use crate::state::PanelState;
use async_trait::async_trait;
use axum::routing::MethodRouter;
use serde_json::{Value, json};
use std::sync::Arc;

pub use catalog::Platform;

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    let mut out = Vec::new();
    out.extend(admin::handlers());
    out.extend(preview::handlers());
    out.extend(catalog::handlers());
    out.extend(pools::handlers());
    out.extend(scheduler::handlers());
    out.extend(dashboard::handlers());
    out
}

#[derive(Clone, Debug)]
pub enum SchedulerFailure {
    Unavailable(String),
    Api {
        status: u16,
        code: String,
        message: String,
        retry_after_sec: Option<f64>,
        explain: Option<Box<Value>>,
    },
}

#[async_trait]
pub trait SchedulerControl: Send + Sync {
    async fn api_key_by_id(&self, id: &str) -> Option<Value>;
    async fn authenticate_key(&self, raw: &str) -> Option<Value>;
    async fn pool_access(
        &self,
        key: Option<&Value>,
        api_key_kind: &str,
        requested_pool_id: Option<&str>,
        model: &str,
        owner_scope: &Value,
    ) -> Value;
    async fn explain_dispatch(&self, req: &Value) -> Result<Value, SchedulerFailure>;
    fn config_version(&self) -> Value;
    async fn unrest_node(
        &self,
        node_key: &str,
        model_scope: Option<String>,
    ) -> Result<Value, SchedulerFailure>;
}

#[async_trait]
pub trait PoolLive: Send + Sync {
    fn live_snapshot(&self) -> Option<Value> {
        None
    }
    fn pool_snapshot(&self, _live: Option<&Value>) -> Option<Value> {
        None
    }
    fn gemini_envs(&self) -> Vec<Value> {
        Vec::new()
    }
    async fn gemini_prefs(&self) -> Value {
        json!({})
    }
    fn slot_count(&self, vm: &Value, routing: &Value) -> Option<f64> {
        Some(vm2_slot::capacity::effective_slot_count(
            &vm2_slot::json_bridge::from_serde(vm),
            &vm2_slot::json_bridge::from_serde(routing),
            &vm2_slot::engine::CragOpts::none(),
            &vm2_slot::env::SlotEnv::default(),
        ))
    }
    async fn slot_identities(
        &self,
        _ids: &[String],
    ) -> Option<std::collections::HashMap<String, Value>> {
        None
    }
    async fn sync_config(&self, _reason: &str) {}
}

pub struct NoPoolLive;

impl PoolLive for NoPoolLive {}

#[async_trait]
pub trait ModelCatalog: Send + Sync {
    fn policy(&self, platform: Platform) -> Value;
    /// Built-in entries for comparison only. Never write defaults while reading the editor.
    fn claude_presets(&self) -> Value {
        json!({})
    }
    fn save_policy(&self, platform: Platform, next: &Value) -> Value;
    fn reset_policy(&self, platform: Platform) -> Value;
    fn policy_models(&self, platform: Platform) -> Value;
    /// `None` means unknown, so every policy row counts.
    fn available_models(&self, _platform: Platform) -> Option<Vec<String>> {
        None
    }
    fn official_models(&self) -> Value;
    fn image_tools(&self) -> Value {
        json!([])
    }
    fn after_claude_policy_change(&self);
    fn policy_catalog_ids(&self) -> Vec<String>;
    fn catalog_sync(&self) -> Value;
    async fn sync_claude(&self) -> Value;
    async fn sync_gemini(&self) -> Value;
    async fn worker_models(&self) -> Value;
}

#[async_trait]
pub trait PriceCatalog: Send + Sync {
    fn entries(&self) -> Vec<Value>;
    fn resolve(&self, id: &str) -> Option<Value>;
    fn models_dev_status(&self) -> Value;
    fn overrides(&self) -> Value;
    fn set_override(&self, key: &str, price: &Value) -> Result<(), String>;
    async fn sync_models_dev(&self) -> Value;
}

#[async_trait]
pub trait AccountQuota: Send + Sync {
    async fn snapshot(&self) -> Value;
    fn ensure(&self, _entry: &Value) {}
    fn quota_view(&self, _acc: &Value, _with_config: bool) -> Value {
        json!({})
    }
    fn near_limit(&self, _acc: &Value, _snap: &Value) -> bool {
        false
    }
}

pub struct NoAccountQuota;

#[async_trait]
impl AccountQuota for NoAccountQuota {
    async fn snapshot(&self) -> Value {
        json!({ "safety_ratio": 0.85, "accounts": [] })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProbeFailure {
    pub status: u16,
    pub body: Value,
}

#[async_trait]
pub trait LegacySlots: Send + Sync {
    async fn list(&self) -> Vec<Value>;
    async fn list_snapshot(&self) -> (Vec<Value>, bool) {
        (self.list().await, true)
    }
    async fn summary(&self, id: &str) -> Option<Value>;
    fn active_vm_id(&self) -> Option<String>;
    fn set_active(&self, _id: &str) {}
    fn clear_active(&self) {}
    async fn record(&self, id: &str) -> Option<Value>;
}

pub struct NoLegacySlots;

#[async_trait]
impl LegacySlots for NoLegacySlots {
    async fn list(&self) -> Vec<Value> {
        Vec::new()
    }
    async fn summary(&self, _id: &str) -> Option<Value> {
        None
    }
    fn active_vm_id(&self) -> Option<String> {
        None
    }
    async fn record(&self, _id: &str) -> Option<Value> {
        None
    }
}

#[async_trait]
pub trait UsageProbe: Send + Sync {
    async fn probe_one(&self, id: &str, hop: bool, force: bool) -> Result<Value, ProbeFailure>;
}

pub struct NoUsageProbe;

#[async_trait]
impl UsageProbe for NoUsageProbe {
    async fn probe_one(&self, _id: &str, _hop: bool, _force: bool) -> Result<Value, ProbeFailure> {
        Err(ProbeFailure {
            status: 503,
            body: json!({ "ok": false, "error": { "code": "usage_probe_unavailable", "message": "usage probe is not available" } }),
        })
    }
}

#[async_trait]
pub trait OauthWorker: Send + Sync {
    async fn health(&self, vm_id: &str) -> Option<Value>;
    async fn refresh(&self, vm_id: &str) -> Value;
}

pub struct NoOauthWorker;

#[async_trait]
impl OauthWorker for NoOauthWorker {
    async fn health(&self, _vm_id: &str) -> Option<Value> {
        None
    }
    async fn refresh(&self, _vm_id: &str) -> Value {
        json!({ "ok": false, "error": "worker_unavailable" })
    }
}

#[async_trait]
pub trait SchedulerView: Send + Sync {
    async fn pool_snapshot(&self) -> Value;
    async fn account_runtime(&self) -> Vec<Value>;
}

pub struct NoSchedulerView;

#[async_trait]
impl SchedulerView for NoSchedulerView {
    async fn pool_snapshot(&self) -> Value {
        json!({})
    }
    async fn account_runtime(&self) -> Vec<Value> {
        Vec::new()
    }
}

pub trait InterceptRules: Send + Sync {
    fn reload(&self) -> Value;
    fn save(&self, rules: &[Value]) -> std::io::Result<()>;
    fn clear(&self) -> std::io::Result<()>;
}

pub struct FileInterceptRules {
    pub path: std::path::PathBuf,
    pub current: Arc<parking_lot::RwLock<Value>>,
}

impl FileInterceptRules {
    pub fn new(root: &std::path::Path) -> Self {
        let primary = root.join("config").join("intercept-rules.json");
        let legacy = root.join("src").join("config").join("intercept-rules.json");
        let path = if primary.exists() || !legacy.exists() {
            primary
        } else {
            legacy
        };
        Self {
            path,
            current: Arc::new(parking_lot::RwLock::new(Value::Array(Vec::new()))),
        }
    }
}

impl InterceptRules for FileInterceptRules {
    fn reload(&self) -> Value {
        let rules = std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|t| vm2_core::jscompat_local::json::parse(&t).ok())
            .map(|v| match v {
                Value::Array(_) => v,
                other => other
                    .get("rules")
                    .filter(|r| vm2_store::jscompat_local::truthy(r))
                    .cloned()
                    .unwrap_or_else(|| Value::Array(Vec::new())),
            })
            .unwrap_or_else(|| Value::Array(Vec::new()));
        *self.current.write() = rules.clone();
        rules
    }
    fn save(&self, rules: &[Value]) -> std::io::Result<()> {
        let v = Value::Array(rules.to_vec());
        std::fs::write(
            &self.path,
            vm2_core::jscompat_local::json::stringify_pretty(&v),
        )?;
        *self.current.write() = v;
        Ok(())
    }
    fn clear(&self) -> std::io::Result<()> {
        std::fs::write(&self.path, "[]")?;
        *self.current.write() = Value::Array(Vec::new());
        Ok(())
    }
}

pub trait PersonaPreview: Send + Sync {
    fn preview_vars(&self, timezone: &str, model: &str) -> Option<Value>;
}

pub struct NoPersonaPreview;

impl PersonaPreview for NoPersonaPreview {
    fn preview_vars(&self, _timezone: &str, _model: &str) -> Option<Value> {
        None
    }
}

#[derive(Clone)]
pub struct P10Deps {
    pub routing: Option<Arc<crate::routing::RoutingRuntime>>,
    pub accounts: Arc<dyn AccountQuota>,
    pub slots: Arc<dyn LegacySlots>,
    pub probe: Arc<dyn UsageProbe>,
    pub oauth: Arc<dyn OauthWorker>,
    pub scheduler: Arc<dyn SchedulerView>,
    pub intercept: Arc<dyn InterceptRules>,
    pub persona: Arc<dyn PersonaPreview>,
    pub models: Option<Arc<dyn ModelCatalog>>,
    pub image_keys: Option<Arc<dyn crate::handlers::keys::image::ImageKeys>>,
    pub prices: Option<Arc<dyn PriceCatalog>>,
    pub pool_live: Arc<dyn PoolLive>,
    pub pool_cache: Arc<crate::swr::PanelCache>,
    pub scheduler_control: Option<Arc<dyn SchedulerControl>>,
    pub usage_totals: Arc<dyn dashboard::UsageTotals>,
    pub facts: Arc<dyn dashboard::DashboardFacts>,
}

impl P10Deps {
    pub fn new(root: &std::path::Path) -> Self {
        Self {
            routing: None,
            accounts: Arc::new(NoAccountQuota),
            slots: Arc::new(NoLegacySlots),
            probe: Arc::new(NoUsageProbe),
            oauth: Arc::new(NoOauthWorker),
            scheduler: Arc::new(NoSchedulerView),
            intercept: Arc::new(FileInterceptRules::new(root)),
            persona: Arc::new(NoPersonaPreview),
            models: None,
            image_keys: None,
            prices: None,
            pool_live: Arc::new(NoPoolLive),
            pool_cache: Arc::new(crate::swr::PanelCache::new(Arc::new(
                crate::jscompat_local::now_ms,
            ))),
            scheduler_control: None,
            usage_totals: Arc::new(dashboard::NoUsageTotals),
            facts: Arc::new(dashboard::NoDashboardFacts),
        }
    }
}

pub(crate) fn deps(state: &PanelState) -> Result<Arc<P10Deps>, Box<axum::response::Response>> {
    state
        .p10
        .clone()
        .ok_or_else(|| Box::new(crate::response::internal_error()))
}
