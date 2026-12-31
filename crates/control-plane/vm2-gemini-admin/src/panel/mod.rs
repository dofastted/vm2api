//! `createGeminiPanelHandler` (routes.mjs:3285): the `/api/panel/gemini*` endpoints.
//!
//! [`GeminiPanel::handle`] is `handleGeminiPanel` (routes.mjs:3947): writes to one environment
//! (`/environments/:id/...` except test-chat, terminal-ticket, proxy probe and usage) run one at a
//! time per environment, and every write drops the inventory cache. The route bodies live in the
//! submodules, one per route group.

mod actions;
mod auth;
mod create;
pub(crate) mod envs;
mod general;
mod package_routes;
mod patch;
mod proxy;
mod subscription_routes;

pub(crate) use general::spread_into;

use crate::answer::{PanelAnswer, fail_code};
use crate::collab::{
    AutoStopReaper, BillingStats, CatalogSync, ComputerDirs, EnvCatalog, GeminiSubscriptionApi,
    ModelProjection, NoCatalogSync, NoComputerDirs, NoScheduler, NoSlotSync, OwnersStore,
    PanelUsers, PoolMembership, ProfileSanitizer, ProxyPoolView, SchedulerView, SlotSync,
    SupplierTags, TerminalTickets,
};
use crate::error::{PanelError, catch_answer};
use crate::host_api::HostApi;
use crate::inventory::{LastGoodInventory, inventory_key_of};
use crate::request::PanelRequest;
use async_trait::async_trait;
use parking_lot::Mutex;
use regex::Regex;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

pub const PANEL_PATH: &str = "/api/panel/gemini";

/// Clock (ms since epoch); tests swap it.
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// `previewGeminiWafSanitizer` / `previewGeminiToolDescriptionRules` /
/// `validateGeminiToolDescriptionRulesPatch` (prompt-normalizer.mjs, tool-description-rules.mjs:
/// package G2). `Err((code, message))` carries the thrown error's `code` / `message`.
pub trait PreviewApi: Send + Sync {
    fn waf_preview(
        &self,
        body: &Value,
        routing: &Value,
    ) -> Result<Value, (Option<String>, Option<String>)>;
    fn validate_tool_rules(&self, config: &Value) -> Result<(), (Option<String>, Option<String>)>;
    fn tool_rules_preview(
        &self,
        tools: Option<&Value>,
        config: Option<&Value>,
        environment_id: Option<&str>,
    ) -> Result<Value, (Option<String>, Option<String>)>;
}

/// The maintenance socket (`callGeminiMaintenance`).
#[async_trait]
pub trait MaintenanceApi: Send + Sync {
    async fn call(
        &self,
        op: crate::gemini_host::maintenance::MaintenanceOp,
        body: Value,
    ) -> Result<Value, crate::gemini_host::GeminiError>;
}

#[async_trait]
impl MaintenanceApi for crate::gemini_host::maintenance::MaintenanceClient {
    async fn call(
        &self,
        op: crate::gemini_host::maintenance::MaintenanceOp,
        body: Value,
    ) -> Result<Value, crate::gemini_host::GeminiError> {
        crate::gemini_host::maintenance::MaintenanceClient::call(self, op, &body).await
    }
}

/// Everything `createGeminiPanelHandler` is constructed with.
pub struct GeminiPanelDeps {
    pub host: Arc<dyn HostApi>,
    pub maintenance: Arc<dyn MaintenanceApi>,
    pub previews: Option<Arc<dyn PreviewApi>>,
    /// `proxyPool()`.
    pub proxy_pool: Option<Arc<dyn ProxyPoolView>>,
    pub catalog: Arc<dyn EnvCatalog>,
    pub profiles: Arc<dyn ProfileSanitizer>,
    /// `geminiOwnersRepo`.
    pub owners: Option<Arc<dyn OwnersStore>>,
    /// `supplierTagStore`.
    pub supplier_tags: Option<Arc<dyn SupplierTags>>,
    /// `requestLog` (billing); `billingReady = Boolean(requestLog)`.
    pub billing: Option<Arc<dyn BillingStats>>,
    pub slot_sync: Arc<dyn SlotSync>,
    /// `deadSlotReaper` (S9).
    pub reaper: Option<Arc<dyn AutoStopReaper>>,
    /// `configuredDnsUpstream()` (proxy pool settings `dns_primary` chain).
    pub dns_upstream: Option<String>,
    /// `panelUsers` (owner validation; AFO `allow_external_owner_ids` not modelled).
    pub panel_users: Option<Arc<dyn PanelUsers>>,
    /// `cragSubscription` (seat hooks of the environment routes).
    pub subscription: Option<Arc<dyn GeminiSubscriptionApi>>,
    /// `cragSubscription` itself (the `crag-subscription*` / `crag-license*` routes and the
    /// inventory's status / seat reconcile).
    pub crag: Option<Arc<crate::subscription::GeminiCragSubscription>>,
    /// `publicBaseUrl` (the adapter evaluates `sameOriginPost` against it).
    pub public_base_url: Option<String>,
    pub catalog_sync: Arc<dyn CatalogSync>,
    /// `terminal` (`createGeminiTerminal`).
    pub terminal: Option<Arc<dyn TerminalTickets>>,
    pub computers: Arc<dyn ComputerDirs>,
    /// `VmPoolsRepo.removeVm` (account pools).
    pub pools: Option<Arc<dyn PoolMembership>>,
    /// `resolveTestChatLoopback()`: the gateway's own public entry + master key.
    pub loopback: Option<crate::testchat::LoopbackTarget>,
    pub loopback_post: Option<Arc<dyn crate::testchat::LoopbackPost>>,
    pub test_chat_models: Option<Arc<dyn crate::testchat::TestChatModels>>,
    /// Run ids (`crypto.randomBytes(16).toString('hex')`).
    pub run_id_gen: Arc<dyn Fn() -> String + Send + Sync>,
    /// `gemini-${randomBytes(12).hex}` candidate ids for new environments.
    pub id_gen: Arc<dyn Fn() -> String + Send + Sync>,
    /// Unified computer identity (S2); `None` = no native identity (mock host default).
    pub identity: Option<Arc<dyn crate::collab::IdentityPort>>,
    /// `pool.detectGeo` (S5).
    pub geo: Option<Arc<dyn crate::collab::GeoDetect>>,
    pub scheduler: Arc<dyn SchedulerView>,
    /// `getRoutingConfig()` (the whole routing.json view).
    pub routing: Arc<dyn Fn() -> Value + Send + Sync>,
    /// `DEFAULT_CONTROL_PLANE_VERSION` of the maintenance view.
    pub control_plane_version: Option<String>,
    /// The official release this process was built as; `None` for source, fork and
    /// non-release builds, which never sync the host on their own.
    pub official_release: Option<String>,
    /// The deployment's install directory as this process sees it, to tell whether a Google host
    /// was ever installed while the maintenance service cannot be reached.
    pub install_dir: Option<std::path::PathBuf>,
    /// `geminiSlotPrefs` (one store shared with the scheduler and the background jobs).
    pub prefs: Arc<crate::prefs::SlotPrefs>,
    /// `inventorySwrMs`: `None` = Node's default (2 s against the real host).
    pub inventory_swr_ms: Option<i64>,
    pub clock: Clock,
}

impl GeminiPanelDeps {
    pub fn new(host: Arc<dyn HostApi>, maintenance: Arc<dyn MaintenanceApi>) -> Self {
        let clock: Clock = Arc::new(now_ms);
        Self {
            prefs: Arc::new(crate::prefs::SlotPrefs::in_memory()),
            host,
            maintenance,
            previews: None,
            scheduler: Arc::new(NoScheduler),
            proxy_pool: None,
            catalog: Arc::new(UnportedCatalog),
            profiles: Arc::new(UnportedProfiles),
            owners: None,
            supplier_tags: None,
            billing: None,
            slot_sync: Arc::new(NoSlotSync),
            reaper: None,
            dns_upstream: None,
            panel_users: None,
            subscription: None,
            crag: None,
            public_base_url: None,
            catalog_sync: Arc::new(NoCatalogSync),
            terminal: None,
            computers: Arc::new(NoComputerDirs),
            pools: None,
            identity: None,
            loopback: None,
            loopback_post: None,
            test_chat_models: None,
            run_id_gen: Arc::new(|| {
                let mut b = [0u8; 16];
                let _ = getrandom::getrandom(&mut b);
                hex::encode(b)
            }),
            id_gen: Arc::new(|| {
                let mut b = [0u8; 12];
                let _ = getrandom::getrandom(&mut b);
                format!("gemini-{}", hex::encode(b))
            }),
            geo: None,
            routing: Arc::new(|| Value::Object(serde_json::Map::new())),
            control_plane_version: None,
            official_release: None,
            install_dir: None,
            inventory_swr_ms: None,
            clock,
        }
    }
}

/// Placeholder until G2/G3 wire the model catalog and quota summary: model ids pass the
/// `modelName` check unchanged, quota is `unknown`. Integration must replace it.
pub struct UnportedCatalog;

impl EnvCatalog for UnportedCatalog {
    fn project_models(&self, env: &Value) -> ModelProjection {
        let list = |k: &str| {
            crate::view::items(env.get(k), 128, |m| {
                crate::view::model_name(Some(m)).map(Value::from)
            })
            .into_iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect::<Vec<_>>()
        };
        let models = list("models");
        let call_visible = env
            .get("call_models")
            .and_then(Value::as_array)
            .map(|_| list("call_models"));
        ModelProjection {
            raw_enabled: models.clone(),
            testable: call_visible
                .clone()
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| models.clone()),
            visible: models,
            call_visible,
            model_efforts: serde_json::Map::new(),
        }
    }

    /// `summarizeGeminiQuota` (quota-admission.mjs) shape with the per-model windows not yet ported:
    /// state is always `unknown`, but every field the console reads is present (HOTFIX5: the VM page
    /// called `quota_status.exhausted_models.join` and crashed on the bare `{ state }` placeholder).
    fn quota_status(&self, account: Option<&Value>, enabled: &[String], now_ms: i64) -> Value {
        quota_status_unknown(account, enabled, now_ms)
    }
}

/// Placeholder until the identity package wires `sanitizeComputerProfileForApi`: no profile.
pub struct UnportedProfiles;

impl ProfileSanitizer for UnportedProfiles {
    fn sanitize(&self, _profile: &Value) -> Option<Value> {
        None
    }
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// `ID`: a Gemini environment id.
static ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$").expect("id regex"));

static RUN_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-f0-9]{32}$").expect("run id regex"));

/// `validRunId(value)`.
pub fn valid_run_id(v: &str) -> bool {
    RUN_ID.is_match(v)
}

/// `validId(value)`.
pub fn valid_id(v: &str) -> bool {
    ID.is_match(v)
}

/// The environment sub-route matcher (routes.mjs:5097).
static ENV_ROUTE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^/api/panel/gemini/environments/([A-Za-z0-9_-]{1,64})(?:/(authorization|auto-stop/cancel|",
        r"concurrency|credential-json|package|disable|enable|refresh|usage|schedulable|prefs|recover|",
        r"owner|supplier|import|terminal-ticket|fingerprint/reset|proxy/probe|proxy|models|test-chat|",
        r"health|stats|onboarding(?:/retry)?|crag-license(?:/(?:bind|activate|release))?)(?:/([^/]+))?)?$"
    ))
    .expect("environment route regex")
});

static ENV_RESOURCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^/api/panel/gemini/environments/([A-Za-z0-9_-]{1,64})(/.*)?$")
        .expect("environment resource regex")
});

pub struct GeminiPanel {
    pub(crate) deps: GeminiPanelDeps,
    pub(crate) last_good: LastGoodInventory,
    /// `environmentMutations`: one writer per environment, FIFO.
    env_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Inventory SWR cache (`inventoryCache`, `inventoryInflight`, `inventoryEpoch`).
    pub(crate) inv: Mutex<envs::InvState>,
    inventory_observer: std::sync::OnceLock<Arc<dyn Fn() + Send + Sync>>,
    /// Bound CPU work independently of the host RPCs and the gateway's Tokio workers.
    inventory_cpu: Arc<tokio::sync::Semaphore>,
    /// `pendingGeminiSeats`: proxy id -> creates/moves in flight holding a seat.
    pub(crate) pending_seats: Mutex<HashMap<String, usize>>,
    /// `reservedAutoProxyIds` / `reservedAutoProxyIps` (automatic picks in flight).
    pub(crate) auto_reservations: Mutex<(Vec<String>, Vec<String>)>,
    /// `panelTestRuns`.
    pub(crate) test_runs: Arc<crate::testchat::TestRuns>,
    /// `resolvedUsageProbeMonitor` (set by [`GeminiPanel::attach_usage_probe`]).
    pub(crate) usage_probe: Mutex<Option<Arc<crate::usage_probe::UsageProbeMonitor>>>,
    /// Post-login onboarding drivers in flight (one per environment).
    pub(crate) onboarding: Arc<crate::onboarding::OnboardingRuns>,
    pub(crate) host_sync: Arc<crate::gemini_host::host_sync::HostSync>,
    /// Environments with an async post-proxy-bind model discovery already in flight.
    pub(crate) proxy_discovery_inflight: Mutex<std::collections::HashSet<String>>,
}

impl GeminiPanel {
    /// Returns whether the live scheduler health verdict for `id` is currently quarantined.
    pub fn is_env_quarantined(&self, id: &str) -> bool {
        let rt = self.deps.scheduler.environment_restriction(id);
        crate::background::is_quarantined_health_verdict(&rt["liveNode"]["health_verdict"])
    }

    /// Returns interrupted model tests for the incoming leader to reschedule.
    pub fn set_model_test_leader(&self, leader: bool) -> Vec<(String, String)> {
        self.test_runs.set_leader(leader)
    }

    pub fn new(deps: GeminiPanelDeps) -> Self {
        let clock = deps.clock.clone();
        let host_sync = Arc::new(crate::gemini_host::host_sync::HostSync::new(
            Arc::clone(&deps.maintenance),
            deps.official_release.clone(),
            deps.control_plane_version.clone(),
            clock.clone(),
        ));
        Self {
            host_sync,
            deps,
            last_good: LastGoodInventory::new(),
            env_locks: Mutex::new(HashMap::new()),
            inv: Mutex::new(envs::InvState::default()),
            inventory_observer: Default::default(),
            inventory_cpu: Arc::new(tokio::sync::Semaphore::new(2)),
            usage_probe: Mutex::new(None),
            pending_seats: Mutex::new(HashMap::new()),
            auto_reservations: Mutex::new((Vec::new(), Vec::new())),
            test_runs: Arc::new(crate::testchat::TestRuns::new(clock)),
            onboarding: Arc::default(),
            proxy_discovery_inflight: Mutex::new(std::collections::HashSet::new()),
        }
    }

    /// The terminal login hook of this panel (`terminal.setOnLoginComplete(...)`): a committed
    /// login starts the onboarding instead of releasing the environment.
    pub fn login_complete_hook(self: &Arc<Self>) -> Arc<dyn crate::terminal::LoginComplete> {
        Arc::new(crate::onboarding::PanelLoginComplete(Arc::downgrade(self)))
    }

    pub fn now(&self) -> i64 {
        (self.deps.clock)()
    }

    /// Builds the panel's usage-probe monitor (`createGeminiPanelUsageProbeMonitor`) over this
    /// panel's host client, prefs and stores, and keeps it for the `/usage-probe` routes.
    pub fn attach_usage_probe(self: &Arc<Self>) -> Arc<crate::usage_probe::UsageProbeMonitor> {
        let backend = Arc::new(crate::background::PanelProbeBackend {
            bg: crate::background::Background {
                panel: self.clone(),
            },
        });
        let monitor = crate::usage_probe::UsageProbeMonitor::new(backend, self.deps.clock.clone());
        *self.usage_probe.lock() = Some(monitor.clone());
        monitor
    }

    pub(crate) fn monitor(self: &Arc<Self>) -> Arc<crate::usage_probe::UsageProbeMonitor> {
        if let Some(m) = self.usage_probe.lock().clone() {
            return m;
        }
        self.attach_usage_probe()
    }

    pub fn last_good(&self) -> &LastGoodInventory {
        &self.last_good
    }

    /// `publicBaseUrl` (for the adapter's `sameOriginPost`).
    pub fn public_base_url(&self) -> Option<&str> {
        self.deps.public_base_url.as_deref()
    }

    pub fn on_inventory_invalidated(&self, observer: Arc<dyn Fn() + Send + Sync>) {
        let _ = self.inventory_observer.set(observer);
    }

    pub fn invalidate_inventory_cache(&self, env_id: Option<&str>) {
        // Global edits can change model policy, which isn't in the per-row fingerprint.
        self.invalidate_inventory(env_id.is_some());
    }

    pub(crate) fn invalidate_inventory(&self, reuse_rows: bool) {
        self.inv.lock().invalidate(reuse_rows);
        if let Some(observer) = self.inventory_observer.get() {
            observer();
        }
    }

    /// `handleGeminiPanel(req, res, pathname)`. `None`: the route is not ported yet (the panel
    /// answers 501 as for any unported endpoint).
    pub async fn handle(self: &Arc<Self>, req: &PanelRequest) -> Option<PanelAnswer> {
        let is_write = matches!(req.method.as_str(), "POST" | "PUT" | "PATCH" | "DELETE");
        let resource = ENV_RESOURCE.captures(&req.path).map(|c| {
            (
                c.get(1).map_or("", |m| m.as_str()).to_owned(),
                c.get(2).map(|m| m.as_str().to_owned()),
            )
        });
        let mutation = match &resource {
            Some((_, sub)) if is_write => !matches!(
                sub.as_deref(),
                Some(
                    "/test-chat"
                        | "/terminal-ticket"
                        | "/proxy/probe"
                        | "/usage"
                        | "/onboarding/retry"
                )
            ),
            _ => false,
        };
        if !mutation {
            let out = self.handle_unlocked(req).await;
            if is_write {
                self.invalidate_inventory_cache(resource.as_ref().map(|(id, _)| id.as_str()));
            }
            return out;
        }
        let (id, sub) = resource.unwrap_or_default();
        self.with_mutation_lock(&id, async {
            let out = self.handle_unlocked(req).await;
            self.invalidate_inventory_cache(Some(&id));
            if out.as_ref().is_some_and(|answer| answer.status == 200) {
                match (req.method.as_str(), sub.as_deref()) {
                    ("DELETE", None) => self.last_good.revoke(&id, true),
                    ("POST", Some("/disable")) => self.last_good.revoke(&id, false),
                    _ => {}
                }
            }
            out
        })
        .await
    }

    async fn with_mutation_lock<T>(&self, key: &str, work: impl Future<Output = T>) -> T {
        let lock = self
            .env_locks
            .lock()
            .entry(key.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        let out = {
            let _guard = lock.lock().await;
            work.await
        };
        let mut locks = self.env_locks.lock();
        // Only this map and our clone hold it: nobody is waiting, drop the entry.
        if Arc::strong_count(&lock) == 2 {
            locks.remove(key);
        }
        out
    }

    /// `handleGeminiPanelUnlocked`.
    async fn handle_unlocked(self: &Arc<Self>, req: &PanelRequest) -> Option<PanelAnswer> {
        let path = req.path.as_str();
        if path == "/api/panel/gemini/maintenance"
            || path.starts_with("/api/panel/gemini/maintenance/")
        {
            return Some(self.maintenance(req).await);
        }
        match self.dispatch(req).await {
            Ok(answer) => answer,
            Err(error) => {
                if req.method == "GET" && path == PANEL_PATH {
                    let key = inventory_key_of(&req.raw_url);
                    return Some(self.last_good.failure_answer(&key, &error, self.now()));
                }
                Some(catch_answer(&error))
            }
        }
    }

    async fn maintenance(&self, req: &PanelRequest) -> PanelAnswer {
        let jobs = req.method == "POST" && req.path == "/api/panel/gemini/maintenance/jobs";
        let body = jobs.then(|| req.read_body(2048).map_err(|e| e.inner));
        let maint = self.deps.maintenance.clone();
        let synced = match &body {
            Some(Ok(body)) => self.host_sync.intercept(body).await,
            _ => None,
        };
        let mut answer = match synced {
            Some(answer) => answer,
            None => {
                crate::gemini_host::maintenance::handle(
                    &req.method,
                    &req.path,
                    body,
                    self.deps.control_plane_version.as_deref(),
                    |op, body| {
                        let maint = Arc::clone(&maint);
                        async move { maint.call(op, body).await }
                    },
                )
                .await
            }
        };
        self.host_sync.annotate(&mut answer.body);
        if let Some(dir) = &self.deps.install_dir {
            crate::gemini_host::maintenance::note_host_installed(&mut answer.body, dir);
        }
        PanelAnswer::json(answer.status, answer.body)
    }

    async fn dispatch(
        self: &Arc<Self>,
        req: &PanelRequest,
    ) -> Result<Option<PanelAnswer>, PanelError> {
        if let Some(answer) = self.general(req).await? {
            return Ok(Some(answer));
        }
        if let Some(answer) = self.subscription_route(req).await? {
            return Ok(Some(answer));
        }
        if envs::is_inventory(req) {
            return self.inventory(req).await.map(Some);
        }
        if req.method == "POST" && req.path == "/api/panel/gemini/package" {
            return self.import_package(req).await.map(Some);
        }
        let Some(caps) = ENV_ROUTE.captures(&req.path) else {
            return Ok(Some(fail_code(404, "not_found")));
        };
        let id = caps.get(1).map_or("", |m| m.as_str());
        if !valid_id(id) {
            return Ok(Some(fail_code(404, "not_found")));
        }
        let action = caps.get(2).map(|m| m.as_str());
        let run_id = caps.get(3).map(|m| m.as_str());
        if action.is_none() && run_id.is_none() && req.method == "GET" {
            return self.environment_detail(req, id).await.map(Some);
        }
        self.env_action(req, id, action, run_id).await
    }
}

/// The `unknown` branch of `summarizeGeminiQuota` with its full field set: `exhausted_models: []`,
/// `unknown_count` / `unknown_models` over the enabled models, `checked_at` and `snapshot_state` from
/// the account's probe timestamp (`usage_probed_at || data_at || checked_at`, stale after one hour or
/// on an `error` / `reauth_required` account), `reset_at: null`.
pub(crate) fn quota_status_unknown(
    account: Option<&Value>,
    enabled: &[String],
    now_ms: i64,
) -> Value {
    const STALE_AFTER_MS: i64 = 3_600_000;
    let get = |k: &str| account.and_then(|a| a.get(k)).and_then(Value::as_str);
    let raw = get("usage_probed_at")
        .or_else(|| get("data_at"))
        .or_else(|| get("checked_at"));
    let at = raw
        .and_then(crate::jsv::date_parse)
        .filter(|t| t.is_finite())
        .map(|t| t as i64);
    let unprobeable =
        vm2_catalog::gemini_policy::quota_admission::is_gemini_quota_unprobeable(account);
    let snapshot_state = if unprobeable {
        if matches!(get("state"), Some("error" | "reauth_required")) {
            "stale"
        } else {
            "fresh"
        }
    } else {
        match at {
            None => "unknown",
            Some(t) if t > now_ms => "unknown",
            Some(t)
                if now_ms - t > STALE_AFTER_MS
                    || matches!(get("state"), Some("error" | "reauth_required")) =>
            {
                "stale"
            }
            Some(_) => "fresh",
        }
    };
    let mut models: Vec<String> = Vec::new();
    for m in enabled {
        if !models.contains(m) {
            models.push(m.clone());
        }
    }
    let mut out = serde_json::Map::new();
    out.insert(
        "state".into(),
        Value::from(if unprobeable {
            "unprobeable"
        } else {
            "unknown"
        }),
    );
    if unprobeable {
        out.insert("probe_supported".into(), Value::Bool(false));
    }
    out.insert("model_count".into(), Value::from(models.len()));
    out.insert("exhausted_models".into(), Value::Array(Vec::new()));
    out.insert(
        "unknown_count".into(),
        Value::from(if unprobeable { 0 } else { models.len() }),
    );
    if !unprobeable && !models.is_empty() {
        out.insert(
            "unknown_models".into(),
            Value::Array(models.into_iter().map(Value::from).collect()),
        );
    }
    out.insert("reset_at".into(), Value::Null);
    out.insert(
        "checked_at".into(),
        at.and_then(|t| crate::jsv::iso(t as f64))
            .map(Value::from)
            .unwrap_or(Value::Null),
    );
    out.insert("snapshot_state".into(), Value::from(snapshot_state));
    Value::Object(out)
}
