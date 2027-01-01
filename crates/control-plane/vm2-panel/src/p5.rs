use async_trait::async_trait;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;
use vm2_review::jev::builtins::JevBuiltins;
use vm2_review::jev::config::JevConfig;
use vm2_review::jev::health::TargetSnapshot;
use vm2_review::jev::safe_jev_feedback::SafeJevFeedbackStats;
use vm2_risk::writer::RiskWriter;
use vm2_store::Store;

pub trait JevRuntime: Send + Sync {
    fn configure(&self, config: &JevConfig, api_keys_changed: bool);
    fn health(&self) -> Vec<TargetSnapshot>;
    fn usage_storage_errors(&self) -> u64;
    fn fail_open_count(&self) -> u64 {
        0
    }
    fn safe_jev_feedback_stats(&self) -> SafeJevFeedbackStats {
        SafeJevFeedbackStats::default()
    }
}

impl JevRuntime for vm2_review::jev::client::JevClient {
    fn configure(&self, config: &JevConfig, api_keys_changed: bool) {
        vm2_review::jev::client::JevClient::configure(self, config, api_keys_changed);
    }
    fn health(&self) -> Vec<TargetSnapshot> {
        self.health().snapshot()
    }
    fn usage_storage_errors(&self) -> u64 {
        self.usage().storage_errors()
    }
    fn fail_open_count(&self) -> u64 {
        self.health().fail_open_count()
    }
    fn safe_jev_feedback_stats(&self) -> SafeJevFeedbackStats {
        self.feedback().stats()
    }
}

#[async_trait]
pub trait JevModelLister: Send + Sync {
    async fn list_models(
        &self,
        base_url: &str,
        api_key: &str,
        timeout_ms: f64,
    ) -> Result<(Vec<String>, String), (String, String)>;
}

pub struct NoModelLister;

#[async_trait]
impl JevModelLister for NoModelLister {
    async fn list_models(
        &self,
        _base_url: &str,
        _api_key: &str,
        _timeout_ms: f64,
    ) -> Result<(Vec<String>, String), (String, String)> {
        Err(("fetch_models_failed".into(), "获取模型失败".into()))
    }
}

#[async_trait]
pub trait ScopeVms: Send + Sync {
    async fn vms_with_quota(&self) -> Vec<Value>;
    async fn gemini_envs(&self) -> Vec<Value> {
        Vec::new()
    }
}

pub struct NoScopeVms;

#[async_trait]
impl ScopeVms for NoScopeVms {
    async fn vms_with_quota(&self) -> Vec<Value> {
        Vec::new()
    }
}

pub struct P5Deps {
    pub store: Store,
    pub risk: Arc<RiskWriter>,
    pub jev_builtins: Arc<JevBuiltins>,
    pub jev: Option<Arc<dyn JevRuntime>>,
    pub jev_models: Arc<dyn JevModelLister>,
    pub scope_vms: Arc<dyn ScopeVms>,
    pub refusal_env_flag: Option<String>,
    pub config_root: PathBuf,
    pub backup: Option<Arc<crate::backup::BackupService>>,
    pub routing: Option<Arc<crate::routing::RoutingRuntime>>,
    pub notify: Option<Arc<crate::notify::NotifyService>>,
    pub distill_factory: Option<vm2_review::distill::DistillRules>,
    pub evidence: Option<Arc<EvidenceStore>>,
}

pub struct EvidenceStore {
    pub root: PathBuf,
    pub config: Value,
    pub live_config: Option<Arc<dyn Fn() -> Value + Send + Sync>>,
    pub stats: Arc<dyn Fn() -> Value + Send + Sync>,
}

impl EvidenceStore {
    pub fn normalize_evidence_config(raw: &Value, env_enabled: Option<&str>) -> Value {
        let clamp = |k: &str, min: f64, max: f64, fb: f64| {
            let n = crate::handlers::risk::js_to_number(raw.get(k));
            if n.is_finite() {
                n.trunc().clamp(min, max)
            } else {
                fb
            }
        };
        let mut enabled = !matches!(raw.get("enabled"), Some(Value::Bool(false)))
            && raw.get("enabled").is_some_and(|v| !v.is_null());
        if matches!(env_enabled, Some("0" | "false")) {
            enabled = false;
        }
        if matches!(env_enabled, Some("1" | "true")) {
            enabled = true;
        }
        let num = |x: f64| serde_json::json!(x as i64);
        serde_json::json!({
            "enabled": enabled,
            "pin_days": num(clamp("pin_days", 30.0, 90.0, 60.0)),
            "pin_window_days": num(clamp("pin_window_days", 1.0, 30.0, 7.0)),
            "refusal_retain_days": num(clamp("refusal_retain_days", 1.0, 365.0, 30.0)),
            "snapshot_retain_days": num(clamp("snapshot_retain_days", 1.0, 30.0, 7.0)),
            "max_body_mb": num(clamp("max_body_mb", 1.0, 512.0, 64.0)),
            "max_total_mb": num(clamp("max_total_mb", 64.0, 1_048_576.0, 10_240.0)),
            "snapshot_flush_ms": num(clamp("snapshot_flush_ms", 1000.0, 3_600_000.0, 60_000.0)),
            "max_pending_mb": num(clamp("max_pending_mb", 16.0, 8192.0, 128.0)),
        })
    }

    pub fn effective_config(&self) -> Value {
        self.live_config
            .as_ref()
            .map(|f| f())
            .unwrap_or_else(|| self.config.clone())
    }

    pub fn new(root: PathBuf, raw: &Value, env_enabled: Option<&str>) -> Self {
        let config = Self::normalize_evidence_config(raw, env_enabled);
        Self {
            root,
            config,
            live_config: None,
            stats: Arc::new(
                || serde_json::json!({ "written": 0, "failed": 0, "dropped_pending": 0, "pinned": 0, "pending_sessions": 0, "pending_chars": 0 }),
            ),
        }
    }
}

impl P5Deps {
    pub fn new(store: Store, risk: Arc<RiskWriter>, jev_builtins: Arc<JevBuiltins>) -> Self {
        Self {
            store,
            risk,
            jev_builtins,
            jev: None,
            jev_models: Arc::new(NoModelLister),
            scope_vms: Arc::new(NoScopeVms),
            refusal_env_flag: vm2_risk::policy::refusal_guard_env_flag(),
            config_root: PathBuf::from("."),
            backup: None,
            routing: None,
            notify: None,
            distill_factory: None,
            evidence: None,
        }
    }
}

pub fn to_js(v: &Value) -> vm2_jscompat::json::Value {
    vm2_jscompat::json::parse(&v.to_string()).unwrap_or(vm2_jscompat::json::Value::Null)
}

pub fn from_js(v: &vm2_jscompat::json::Value) -> Value {
    let text = String::from_utf16_lossy(&vm2_jscompat::json::stringify(v));
    serde_json::from_str(&text).unwrap_or(Value::Null)
}

pub fn unavailable() -> axum::response::Response {
    crate::response::json(
        http::StatusCode::SERVICE_UNAVAILABLE,
        &crate::response::fail_body("p5_unavailable", "panel settings backend unavailable"),
    )
}
