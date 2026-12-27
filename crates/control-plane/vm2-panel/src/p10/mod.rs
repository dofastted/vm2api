//! Package P10 (面板剩余接口): the panel routes P4 / P5 / P7 left answering 501.
//!
//! * [`admin`] — the legacy `/admin/*` routes (panel-routes.mjs:2760-2905, :12146-12191) and
//!   `POST /api/panel/debug/cpu-profile` (Node-only, answered 410: DIFFERENCES P10-01).
//! * [`preview`] — `GET /api/panel/persona/preview-vars`, `POST /api/panel/anthropic/brand-sanitizer/preview`
//!   (panel-routes.mjs:11143-11176).
//! * [`catalog`] — `GET /api/panel/models`, the `model-policy` routes and `pricing` GET /
//!   overrides / sync (panel-routes.mjs:10826-11120, admin/pricing-view.mjs).
//!
//! The handlers read and write through the ports below; vm2d wires the production implementations
//! (dataplane account quota, scheduler runtime, slot registry, usage probe, OAuth worker, model
//! policy store, D4's price catalog). Every port has a conservative default that answers like a
//! Node process without that subsystem (or 503 for the catalogues), so the panel runs in tests
//! without the rest of vm2d. `None` in [`crate::state::PanelInner::p10`] → these routes answer
//! Node's generic 500.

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

/// Every P10 handler, registered by [`crate::handlers::registry`].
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

/// A failed scheduler call (`SchedulerUnavailableError` / `SchedulerApiError`).
#[derive(Clone, Debug)]
pub enum SchedulerFailure {
    /// 503 `scheduler_unavailable` + `retry-after: 1` with this message.
    Unavailable(String),
    Api {
        status: u16,
        code: String,
        message: String,
        retry_after_sec: Option<f64>,
        explain: Option<Box<Value>>,
    },
}

/// The embedded scheduler and the data plane's key / pool access resolution, as the explain and
/// un-rest routes use them (`schedulerRuntime.explainDispatch` / `unrestNode` / `configVersion`,
/// `apiKeyStore.getById` / `authenticate`, key-scope.mjs:936 `resolvePoolAccessForKey`).
#[async_trait]
pub trait SchedulerControl: Send + Sync {
    /// `apiKeyStore.getById(id)` (the key record) or `None`.
    async fn api_key_by_id(&self, id: &str) -> Option<Value>;
    /// `apiKeyStore.authenticate(raw)` → the record when `ok`.
    async fn authenticate_key(&self, raw: &str) -> Option<Value>;
    /// `resolvePoolAccessForKey({ key, apiKeyKind, requestedPoolId, model, poolsRepo, vms,
    /// geminiEnvs, geminiOwnerMap, apiEndpoints: [], ownerScope })` → `{ ok, originPool, code?,
    /// message?, ... }`.
    async fn pool_access(
        &self,
        key: Option<&Value>,
        api_key_kind: &str,
        requested_pool_id: Option<&str>,
        model: &str,
        owner_scope: &Value,
    ) -> Value;
    /// `rt.explainDispatch({ originPoolId, poolAccess, apiKeyRecord, apiKeyKind, ownerScope, model,
    /// modelFamily, protocol, machineId, sessionId, parentSessionId })`.
    async fn explain_dispatch(&self, req: &Value) -> Result<Value, SchedulerFailure>;
    /// `rt.configVersion`.
    fn config_version(&self) -> Value;
    /// `rt.unrestNode(nodeKey, { modelScope })` → `{ cleared_cooldowns, sink_cleared, db_cleared }`.
    async fn unrest_node(
        &self,
        node_key: &str,
        model_scope: Option<String>,
    ) -> Result<Value, SchedulerFailure>;
}

/// Live scheduler / Gemini / slot facts of the pool views (`assembleLiveContext`,
/// scheduler-pools-routes.mjs:1478-1531) and the config push after a pool write.
#[async_trait]
pub trait PoolLive: Send + Sync {
    /// `schedulerRuntime.peekLiveSnapshot()` (`{ nodes: [{ node_key, ... }], main_pools? }`).
    fn live_snapshot(&self) -> Option<Value> {
        None
    }
    /// `poolScheduler.snapshot(liveSnap)` (`seats`, `slots`, `vms`, `main_pools`, ...).
    fn pool_snapshot(&self, _live: Option<&Value>) -> Option<Value> {
        None
    }
    /// `geminiScheduler.listEnvironments()` (or its snapshot's `accounts`).
    fn gemini_envs(&self) -> Vec<Value> {
        Vec::new()
    }
    /// `geminiSlotPrefs.all()` (`{ <env id>: { schedule_level, weight, display_name, ... } }`).
    async fn gemini_prefs(&self) -> Value {
        json!({})
    }
    /// `effectiveSlotCount(vm, routing, capacityOptions)`; the default has no CRAG manifest
    /// (vm2d passes the installed manifest's capabilities, `activeCragManifestForSlot`).
    fn slot_count(&self, vm: &Value, routing: &Value) -> Option<f64> {
        Some(vm2_slot::capacity::effective_slot_count(
            &vm2_slot::json_bridge::from_serde(vm),
            &vm2_slot::json_bridge::from_serde(routing),
            &vm2_slot::engine::CragOpts::none(),
            &vm2_slot::env::SlotEnv::default(),
        ))
    }
    /// `listSlotIdentitiesByIdsPgAsync(ids)` (`None` = no slot registry).
    async fn slot_identities(
        &self,
        _ids: &[String],
    ) -> Option<std::collections::HashMap<String, Value>> {
        None
    }
    /// `schedulerRuntime.syncConfigNow(reason)` after a pool write.
    async fn sync_config(&self, _reason: &str) {}
}

/// No scheduler runtime, no Gemini host.
pub struct NoPoolLive;

impl PoolLive for NoPoolLive {}

/// The model policy store and catalogue (protocol/model-policy.mjs, gemini-model-policy.mjs,
/// protocol/models.mjs, admin/catalog-monitor.mjs). The data plane reads the same documents
/// (`vm2_dataplane::transform::model_policy::ModelPolicy` snapshots); vm2d owns the store.
#[async_trait]
pub trait ModelCatalog: Send + Sync {
    /// `getModelPolicy()` / `getGeminiModelPolicy()`.
    fn policy(&self, platform: Platform) -> Value;
    /// Built-in entries for comparison only. Never write defaults while reading the editor.
    fn claude_presets(&self) -> Value {
        json!({})
    }
    /// `saveModelPolicy(next)` / `saveGeminiModelPolicy(next)` (normalise, stamp, persist) → saved.
    fn save_policy(&self, platform: Platform, next: &Value) -> Value;
    /// `resetModelPolicy()` / `resetGeminiModelPolicy()` → the seeded policy.
    fn reset_policy(&self, platform: Platform) -> Value;
    /// `listPolicyModels()` / `listGeminiPolicyModels()`.
    fn policy_models(&self, platform: Platform) -> Value;
    /// Policy ids at least one usable account was probed to offer, switched off ones included.
    /// `None` = nothing is known, so every policy row counts.
    fn available_models(&self, _platform: Platform) -> Option<Vec<String>> {
        None
    }
    /// `listOfficialModels()` (the Claude `effective` list).
    fn official_models(&self) -> Value;
    /// `listImageToolModels()` (OpenAI/GPT `image_tools` list).
    fn image_tools(&self) -> Value {
        json!([])
    }
    /// `seedModelCatalog()` + `syncClaudeKernelConfigs(project, routing)` after a Claude policy
    /// save / reset (kernel.json model directives).
    fn after_claude_policy_change(&self);
    /// `getPolicyCatalogIds()` + `getGeminiPolicyCatalogIds()` (pricing's policy rows).
    fn policy_catalog_ids(&self) -> Vec<String>;
    /// `readCatalogSync()`: `{ claude, codex, gemini, ... }` sync states.
    fn catalog_sync(&self) -> Value;
    /// `syncClaudeCatalog({ projectRoot })` → `{ status: 'ok'|'skipped'|..., error, added }`.
    async fn sync_claude(&self) -> Value;
    /// `syncGeminiCatalog({ callGeminiHost, resolveGeminiProxy, ..., refreshModelsDev: true })`
    /// → `{ ok, error?, synced, added, sources }`.
    async fn sync_gemini(&self) -> Value;
    /// `ctx.fetchWorkerModels()` (the gateway model list of `GET /api/panel/models`).
    async fn worker_models(&self) -> Value;
}

/// D4's price catalogue (admin/price-catalog.mjs): built-in table, models.dev snapshot, panel
/// overrides, `resolvePrice`.
#[async_trait]
pub trait PriceCatalog: Send + Sync {
    /// `listPriceCatalog()`.
    fn entries(&self) -> Vec<Value>;
    /// `resolvePrice(id)` → `{ id, source, price }`; `None` = unpriced.
    fn resolve(&self, id: &str) -> Option<Value>;
    /// `getModelsDevStatus()`.
    fn models_dev_status(&self) -> Value;
    /// `listPriceOverrides()`.
    fn overrides(&self) -> Value;
    /// `setPriceOverride(key, price)` (`price` null = remove) → `Err(error)` = `{ ok:false, error }`.
    fn set_override(&self, key: &str, price: &Value) -> Result<(), String>;
    /// `syncModelsDev()` (HTTP pull of models.dev) → the status document.
    async fn sync_models_dev(&self) -> Value;
}

/// The in-memory account quota tracker of the data plane (`accountQuota`, pool/account-quota.mjs).
#[async_trait]
pub trait AccountQuota: Send + Sync {
    /// `accountQuota.snapshot()`: `{ safety_ratio, accounts: [...], tiers?, ... }`.
    async fn snapshot(&self) -> Value;
    /// `accountQuota.ensure({ account_id, vm_id, email, type, max_concurrency, max_rpm })`.
    fn ensure(&self, _entry: &Value) {}
    /// `quotaFromAccount(acc, with_config ? accountQuota.config : undefined)` (panel-api.mjs:2441):
    /// the account's quota projection (utilization / reset / status per window, observations,
    /// weekly split). The default (no tracker) is `{}`.
    fn quota_view(&self, _acc: &Value, _with_config: bool) -> Value {
        json!({})
    }
    /// `accountQuota.nearLimit(acc)` (the tracker's tier policy over the snapshot `snap`).
    fn near_limit(&self, _acc: &Value, _snap: &Value) -> bool {
        false
    }
}

/// No tracker: Node's tracker before the first account registers.
pub struct NoAccountQuota;

#[async_trait]
impl AccountQuota for NoAccountQuota {
    async fn snapshot(&self) -> Value {
        json!({ "safety_ratio": 0.85, "accounts": [] })
    }
}

/// `{ status, body }` of a failed usage probe (`panel.fail(makeError(...))`).
#[derive(Clone, Debug, PartialEq)]
pub struct ProbeFailure {
    pub status: u16,
    pub body: Value,
}

/// Slot registry facts and actions of the legacy `/admin/*` routes.
#[async_trait]
pub trait LegacySlots: Send + Sync {
    /// `listVms(cfg.paths.project, ctx.routingConfig)`: credential-free summaries, file-name order.
    async fn list(&self) -> Vec<Value>;
    async fn list_snapshot(&self) -> (Vec<Value>, bool) {
        (self.list().await, true)
    }
    /// `summarizeVm(getVm(project, id), project, routing)`; `None` = no such slot (`getVm` null).
    async fn summary(&self, id: &str) -> Option<Value>;
    /// `getActiveVmId(cfg.paths.project)` (the `vms/active.json` pointer, PG `vms.active`).
    fn active_vm_id(&self) -> Option<String>;
    /// `setActiveVm(project, id)` + `reloadActiveVm(cfg)`.
    fn set_active(&self, _id: &str) {}
    /// `clearActiveVmFromDb()` + `clearActiveVm(project)` + `reloadActiveVm(cfg)`.
    fn clear_active(&self) {}
    /// The raw slot record (`getVm(project, id)`) the activation reads (`account_uuid`, email,
    /// `claude.mode`, `policy`); `None` = missing.
    async fn record(&self, id: &str) -> Option<Value>;
}

/// No slots.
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

/// The official usage probe (`panel.buildProbeOne`, panel-api.mjs:1670-2097: one `/api/oauth/usage`
/// round trip through the slot's exit, quota bookkeeping, concurrency / RPM re-apply). Owned by the
/// quota monitor (vm2-slotjobs / dataplane); the panel only shapes the answers.
#[async_trait]
pub trait UsageProbe: Send + Sync {
    /// `buildProbeOne({ id, hop, force })` → `data` or the failure `{ status, body }`.
    async fn probe_one(&self, id: &str, hop: bool, force: bool) -> Result<Value, ProbeFailure>;
}

/// No probe wired: every slot answers the generic probe failure.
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

/// The slot worker's OAuth side (`oauthStatusWithWorker`, `refreshWorkerCredentialForVm`).
#[async_trait]
pub trait OauthWorker: Send + Sync {
    /// `rustKernelHealth(workerExecForVm(vmId))` for an existing slot (`exec` present):
    /// the worker health document (`{ ok, credential?, ... }`). `None` = no exec (`vm_not_found`).
    async fn health(&self, vm_id: &str) -> Option<Value>;
    /// `refreshWorkerCredentialForVm({ vmId, vmPath, homeDir, vm, force: true })`: `{ ok, ... }`.
    async fn refresh(&self, vm_id: &str) -> Value;
}

/// No worker channel.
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

/// The scheduler runtime as the legacy routing view reads it.
#[async_trait]
pub trait SchedulerView: Send + Sync {
    /// `ctx.poolScheduler.snapshot(await rt.fetchLiveSnapshot())`.
    async fn pool_snapshot(&self) -> Value;
    /// `ctx.runtimeRepo.list()` (merged account runtime states).
    async fn account_runtime(&self) -> Vec<Value>;
}

/// No scheduler: empty snapshot, no runtime rows.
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

/// `config/intercept-rules.json` + `cfg.intercept.rules` (the legacy intercept rule list).
pub trait InterceptRules: Send + Sync {
    /// `reloadRules()`: re-read the file (array, else `data.rules || []`; unreadable → `[]`) and
    /// publish it.
    fn reload(&self) -> Value;
    /// `fs.writeFileSync(rulesFile(), JSON.stringify(rules, null, 2))` + publish.
    fn save(&self, rules: &[Value]) -> std::io::Result<()>;
    /// `fs.writeFileSync(rulesFile(), '[]')` + publish `[]`.
    fn clear(&self) -> std::io::Result<()>;
}

/// File-backed rules (`<root>/config/intercept-rules.json`); [`FileInterceptRules::current`] is the
/// published list vm2d hands to whoever applies the rules (and the `/health` count).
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
                // `data.rules || []` (`null.rules` throws → `[]`).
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

/// `personaPreviewVars({ timezone, model })` (identity/crs-persona.mjs:1006): the official Claude
/// Code template constants of the system prompt preview. The template renderer belongs to the
/// identity layer (dataplane D2 follow-up, D2-02); vm2d wires it.
pub trait PersonaPreview: Send + Sync {
    /// `None` = renderer not wired (the route answers 503 `persona_preview_unavailable`).
    fn preview_vars(&self, timezone: &str, model: &str) -> Option<Value>;
}

/// Renderer not wired.
pub struct NoPersonaPreview;

impl PersonaPreview for NoPersonaPreview {
    fn preview_vars(&self, _timezone: &str, _model: &str) -> Option<Value> {
        None
    }
}

/// Everything the P10 routes need. Build with [`P10Deps::new`] and replace the ports vm2d has.
#[derive(Clone)]
pub struct P10Deps {
    /// The live routing document (shared with P5; `GET`/`PUT /admin/routing`, brand preview).
    pub routing: Option<Arc<crate::routing::RoutingRuntime>>,
    pub accounts: Arc<dyn AccountQuota>,
    pub slots: Arc<dyn LegacySlots>,
    pub probe: Arc<dyn UsageProbe>,
    pub oauth: Arc<dyn OauthWorker>,
    pub scheduler: Arc<dyn SchedulerView>,
    pub intercept: Arc<dyn InterceptRules>,
    pub persona: Arc<dyn PersonaPreview>,
    /// Model policy store (`None`: those routes answer 503 `model_catalog_unavailable`).
    pub models: Option<Arc<dyn ModelCatalog>>,
    pub image_keys: Option<Arc<dyn crate::handlers::keys::image::ImageKeys>>,
    /// D4 price catalogue (`None`: pricing routes answer 503 `price_catalog_unavailable`).
    pub prices: Option<Arc<dyn PriceCatalog>>,
    /// Live state of the pool views.
    pub pool_live: Arc<dyn PoolLive>,
    /// SWR cache of the pool views (`getCacheRuntime().dashboard`; vm2d shares P4's).
    pub pool_cache: Arc<crate::swr::PanelCache>,
    /// Embedded scheduler (`None`: explain / unrest answer 503 `scheduler_unavailable`).
    pub scheduler_control: Option<Arc<dyn SchedulerControl>>,
    /// Usage-log aggregates of `/dashboard` and `/usage` (vm2d: `dashboard::P4Totals` + D4 billing).
    pub usage_totals: Arc<dyn dashboard::UsageTotals>,
    /// Slot views / host / gateway / proxy facts of `/dashboard`.
    pub facts: Arc<dyn dashboard::DashboardFacts>,
}

impl P10Deps {
    /// Defaults for every port; `intercept` reads `<root>/config/intercept-rules.json`.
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

/// The deps or Node's generic 500 (a panel built without P10).
pub(crate) fn deps(state: &PanelState) -> Result<Arc<P10Deps>, Box<axum::response::Response>> {
    state
        .p10
        .clone()
        .ok_or_else(|| Box::new(crate::response::internal_error()))
}
