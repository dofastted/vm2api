//! Shared dependencies of the P5 routes (风控审计 / 设置 / 通知 / 备份).
//!
//! vm2d builds one [`P5Deps`] and hands it to [`crate::PanelStateBuilder::p5`]; without it those
//! routes answer 503 (`p5_unavailable`). Every port has a conservative default so the panel runs in
//! tests without the rest of vm2d.

use async_trait::async_trait;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;
use vm2_review::jev::builtins::JevBuiltins;
use vm2_review::jev::config::JevConfig;
use vm2_review::jev::health::TargetSnapshot;
use vm2_risk::writer::RiskWriter;
use vm2_store::Store;

/// The JEV judge client as the panel sees it (`vm2_review::jev::client::JevClient` in vm2d).
pub trait JevRuntime: Send + Sync {
    /// `rearmJevKeys(next)` + health targets after a saved config (`applyJevPatch`).
    fn configure(&self, config: &JevConfig, api_keys_changed: bool);
    /// Per judge key health (user decision 12-10 ②; data only, no key material).
    fn health(&self) -> Vec<TargetSnapshot>;
    /// `jevUsageStorageErrors()`.
    fn usage_storage_errors(&self) -> u64;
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
}

/// `listDecisionModels(baseUrl, apiKey, timeoutMs)` (jev-intercept.mjs): `GET <base>/models`
/// against the judge. `Err((code, message))` becomes the 502 body.
#[async_trait]
pub trait JevModelLister: Send + Sync {
    async fn list_models(
        &self,
        base_url: &str,
        api_key: &str,
        timeout_ms: f64,
    ) -> Result<(Vec<String>, String), (String, String)>;
}

/// Default: no outbound HTTP from the panel (vm2d wires the judge transport).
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

/// Slots for the risk page's account scope chips (`jevScopeInventory`): every vm record
/// (`listVms`) with `quota` set to the account snapshot's `unified` (or `null`).
#[async_trait]
pub trait ScopeVms: Send + Sync {
    async fn vms_with_quota(&self) -> Vec<Value>;
    /// Gemini environments of the host (they have no slot file).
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

/// What the P5 handlers need from the rest of vm2d.
pub struct P5Deps {
    pub store: Store,
    /// The process-wide risk writer (its index is what the request path reads).
    pub risk: Arc<RiskWriter>,
    /// The deployment's JEV texts (`JevBuiltins::from_value` of the exported file).
    pub jev_builtins: Arc<JevBuiltins>,
    pub jev: Option<Arc<dyn JevRuntime>>,
    pub jev_models: Arc<dyn JevModelLister>,
    pub scope_vms: Arc<dyn ScopeVms>,
    /// `VM2API_REFUSAL_GUARD || REFUSAL_GUARD || KIN_REFUSAL_GUARD` (read once at start).
    pub refusal_env_flag: Option<String>,
    /// `cfg.paths.root` (`config/distill-rules.json` lives under it).
    pub config_root: PathBuf,
    /// Local backup / restore (`None`: the 备份 routes answer 503).
    pub backup: Option<Arc<crate::backup::BackupService>>,
    /// routing.json runtime (`GET` / `PUT /routing`; `None`: 503).
    pub routing: Option<Arc<crate::routing::RoutingRuntime>>,
    /// Notify service (`None`: the 通知 routes answer 503).
    pub notify: Option<Arc<crate::notify::NotifyService>>,
    /// The shipped `config/distill-rules.json` (factory rules; fills omitted fields). The file's
    /// content is not part of this crate; vm2d passes it (the same file Node reads at import).
    pub distill_factory: Option<vm2_review::distill::DistillRules>,
    /// Problem-request evidence (`requestLog.evidenceStore`; `None`: 503 `evidence_disabled`).
    pub evidence: Option<Arc<EvidenceStore>>,
}

/// The evidence store as the panel sees it: the file root (`<data>/evidence`), the normalized
/// config and the capture counters (`stats()`); rows live in PG `evidence_files`.
pub struct EvidenceStore {
    pub root: PathBuf,
    pub config: Value,
    /// Optional live config reader reflecting hot `routing.evidence` updates with env overrides.
    pub live_config: Option<Arc<dyn Fn() -> Value + Send + Sync>>,
    /// `stats()` of the capture side (vm2d's dataplane writer fills it).
    pub stats: Arc<dyn Fn() -> Value + Send + Sync>,
}

impl EvidenceStore {
    /// `normalizeEvidenceConfig(raw, env)` (evidence-store.mjs:111).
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

    /// `normalizeEvidenceConfig(raw, env)` (evidence-store.mjs:111).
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

    pub fn with_jev(mut self, jev: Arc<dyn JevRuntime>) -> Self {
        self.jev = Some(jev);
        self
    }

    pub fn with_jev_models(mut self, v: Arc<dyn JevModelLister>) -> Self {
        self.jev_models = v;
        self
    }

    pub fn with_scope_vms(mut self, v: Arc<dyn ScopeVms>) -> Self {
        self.scope_vms = v;
        self
    }

    pub fn with_config_root(mut self, v: PathBuf) -> Self {
        self.config_root = v;
        self
    }

    pub fn with_backup(mut self, v: Arc<crate::backup::BackupService>) -> Self {
        self.backup = Some(v);
        self
    }

    pub fn with_routing(mut self, v: Arc<crate::routing::RoutingRuntime>) -> Self {
        self.routing = Some(v);
        self
    }

    pub fn with_notify(mut self, v: Arc<crate::notify::NotifyService>) -> Self {
        self.notify = Some(v);
        self
    }

    pub fn with_distill_factory(mut self, v: vm2_review::distill::DistillRules) -> Self {
        self.distill_factory = Some(v);
        self
    }

    pub fn with_evidence(mut self, v: Arc<EvidenceStore>) -> Self {
        self.evidence = Some(v);
        self
    }

    pub fn with_refusal_env_flag(mut self, v: Option<String>) -> Self {
        self.refusal_env_flag = v;
        self
    }
}

/// serde_json → JS value model.
pub fn to_js(v: &Value) -> vm2_jscompat::json::Value {
    vm2_jscompat::json::parse(&v.to_string()).unwrap_or(vm2_jscompat::json::Value::Null)
}

/// JS value model → serde_json (lone surrogates become U+FFFD, as everywhere else in the panel).
pub fn from_js(v: &vm2_jscompat::json::Value) -> Value {
    let text = String::from_utf16_lossy(&vm2_jscompat::json::stringify(v));
    serde_json::from_str(&text).unwrap_or(Value::Null)
}

/// Every P5 route answers this when vm2d did not wire [`P5Deps`].
pub fn unavailable() -> axum::response::Response {
    crate::response::json(
        http::StatusCode::SERVICE_UNAVAILABLE,
        &crate::response::fail_body("p5_unavailable", "panel settings backend unavailable"),
    )
}
