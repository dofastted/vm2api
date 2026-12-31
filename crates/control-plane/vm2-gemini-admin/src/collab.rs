//! Collaborators the Gemini panel reads from other packages, as narrow ports with Node's
//! "absent" behaviour as the default (`createGeminiPanelHandler` takes every one of them as an
//! optional argument). Integration wires the real implementations:
//!
//! | port | Node | package |
//! |---|---|---|
//! | [`ProxyPoolView`] | `proxyPool()` (`snapshot`, `getProxyByIdWithAuth`, `bindLimitFor`) | slot (S5) |
//! | [`EnvCatalog`] | `collapseAntigravityModels` + model policy (environmentView :1260-1330), `summarizeGeminiQuota` | G2 / G3 |
//! | [`ProfileSanitizer`] | `sanitizeComputerProfileForApi` (identity/unified-identity.mjs) | identity (S2) |
//! | [`OwnersStore`] | `geminiOwnersRepo` | vm2-store `gemini_owners` |
//! | [`SupplierTags`] | `supplierTagStore` (afo/supplier-tags.mjs) | panel / store |
//! | [`BillingStats`] | `requestLog.billingStatsAsync` | P4 |
//! | [`SchedulerView`] | `geminiScheduler` (`inflightOf`, `environmentRestriction`, `completionEvidence`, …) | G3 |
//! | [`SlotSync`] | `slotRegistry` + `lifecycleTracker` (syncEnvsForRead, :3528-3571) | S2 |

use async_trait::async_trait;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::Arc;

/// Result of looking up a proxy row or credentials while distinguishing lock contention (`Busy`)
/// from a confirmed absence (`Missing`).
#[derive(Clone, Debug)]
pub enum ProxyLookup {
    Found(Value),
    Missing,
    Busy,
}

/// `proxyPool` as the Gemini routes read it.
pub trait ProxyPoolView: Send + Sync {
    /// `proxyPool.snapshot({ ownerUserId }).proxies`.
    fn proxies(&self, owner: Option<&str>) -> Vec<Value>;
    /// `proxyPool.getProxyByIdWithAuth(id)`.
    fn with_auth(&self, id: &str) -> Option<Value>;
    /// `proxyPool.snapshot({ ownerUserId }).proxies.find((p) => p.id === id)`.
    fn proxy_row(&self, owner: Option<&str>, id: &str) -> Option<Value> {
        self.proxies(owner)
            .into_iter()
            .find(|e| e.get("id").and_then(Value::as_str) == Some(id))
    }
    /// Non-mutating lookup that distinguishes pool lock timeouts (`Busy`) from missing proxies.
    fn try_proxy_row(&self, owner: Option<&str>, id: &str) -> ProxyLookup {
        match self.proxy_row(owner, id) {
            Some(row) => ProxyLookup::Found(row),
            None => ProxyLookup::Missing,
        }
    }
    /// Credential lookup that distinguishes pool lock timeouts (`Busy`) from missing proxies.
    fn try_with_auth(&self, id: &str) -> ProxyLookup {
        match self.with_auth(id) {
            Some(row) => ProxyLookup::Found(row),
            None => ProxyLookup::Missing,
        }
    }
    /// `typeof pool.bindLimitFor === 'function' ? pool.bindLimitFor('gemini') : (no limit)`.
    fn bind_limit_gemini(&self) -> Option<f64> {
        None
    }
    /// `degraded_pool_ids`: rows kept for degraded accounts, never picked automatically.
    /// `None` = the pool could not be read, so nothing may be picked.
    fn degraded_pool_ids(&self) -> Option<Vec<String>> {
        Some(Vec::new())
    }
    /// `pool.labelOf(id)` (`None` = method absent: the route uses `proxy.label`).
    fn label_of(&self, _id: &str) -> Option<Option<String>> {
        None
    }
    /// `pool.findSocks(spec)` (package import).
    fn find_socks(&self, _spec: &Value) -> Option<Value> {
        None
    }
    /// `pool.ensureSocks(spec, { ownerUserId, label })` -> `{ ok, proxy, created, error }`
    /// (`None` = method absent).
    fn ensure_socks(
        &self,
        _spec: &Value,
        _owner: Option<&str>,
        _label: Option<&str>,
    ) -> Option<Value> {
        None
    }
    /// `pool.update(id, patch)`; `false` = method absent.
    fn update(&self, _id: &str, _patch: &Value) -> bool {
        false
    }
    /// `pool.remove(id)`.
    fn remove(&self, _id: &str) {}
    /// One point-in-time copy of the pool for a whole inventory request
    /// (`createInventoryProxyLookup`): read under a single pool lock, answered from memory after
    /// that. `wait` bounds how long the copy may wait for the pool lock before answering with the
    /// previous copy. `None` = no copy (each lookup reads the pool).
    fn snapshot(
        &self,
        _wait: std::time::Duration,
    ) -> BoxFuture<'_, Option<Arc<dyn ProxyPoolView>>> {
        Box::pin(async { None })
    }
}

/// What `environmentView` derives from an environment's model lists (the `collapseEnvModelList`
/// closure, routes.mjs:1262-1330).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelProjection {
    /// `rawModelsList.filter(filterEnabledEnvModel)` (input of the quota summary).
    pub raw_enabled: Vec<String>,
    /// `visibleModels`.
    pub visible: Vec<String>,
    /// `visibleCallModels` (`None` when the host sent no `call_models` array).
    pub call_visible: Option<Vec<String>>,
    /// Every probed model of the environment, switched off or not. Model tests pick from it: they
    /// decide whether the account can be scheduled, which the policy switch must not change.
    pub testable: Vec<String>,
    /// `{ ...callModelEfforts, ...modelEfforts }`.
    pub model_efforts: Map<String, Value>,
}

/// Model catalog / policy (G2) and quota admission (G3) as the environment view uses them.
pub trait EnvCatalog: Send + Sync {
    fn project_models(&self, env: &Value) -> ModelProjection;
    /// `summarizeGeminiQuota(account, enabledModels, now)`.
    fn quota_status(&self, account: Option<&Value>, enabled: &[String], now_ms: i64) -> Value;
}

/// `sanitizeComputerProfileForApi(profile)`.
pub trait ProfileSanitizer: Send + Sync {
    fn sanitize(&self, profile: &Value) -> Option<Value>;
}

/// `geminiOwnersRepo` (vm2-store `gemini_environment_owners`).
pub trait OwnersStore: Send + Sync {
    fn get_owner(&self, env_id: &str) -> Option<String>;
    fn set_owner(&self, env_id: &str, owner: Option<&str>);
    fn remove(&self, env_id: &str);
    /// Management assigns an existing environment (`None` = the platform pool). Another tenant
    /// than before starts billing from zero; [`Self::set_owner`] on a new environment does not.
    fn change_owner(&self, env_id: &str, owner: Option<&str>) {
        match owner {
            Some(o) => self.set_owner(env_id, Some(o)),
            None => self.remove(env_id),
        }
    }
}

/// `supplierTagStore.get('gemini', id)` / `set` / `remove` / `applyFromBody`
/// (implemented by [`crate::supplier::SupplierTagStore`]).
pub trait SupplierTags: Send + Sync {
    fn external_mode(&self) -> bool {
        false
    }
    fn allow_platform_proxy_fallback(&self) -> bool {
        true
    }
    fn allow_external_owner_ids(&self) -> bool {
        false
    }
    fn default_schedule_level_for(&self, _tag: &Value) -> Option<i64> {
        None
    }
    fn get(&self, env_id: &str) -> Option<Value>;
    /// `supplierTagStore.mapFor('gemini')`: every tag from one read of the store.
    fn map(&self) -> HashMap<String, Value>;
    /// `set` (`Some`) or `remove` (`None`).
    fn set(&self, env_id: &str, tag: Option<&Value>) -> Option<Value>;
    /// `applyFromBody('gemini', id, body, { fallbackOwnerId, afoMode: false, defaultSource })`.
    fn apply_from_body(
        &self,
        env_id: &str,
        body: &Value,
        fallback_owner: Option<&str>,
        default_source: &str,
    ) -> Result<Option<Value>, crate::supplier::TagError>;
}

impl SupplierTags for crate::supplier::SupplierTagStore {
    fn get(&self, env_id: &str) -> Option<Value> {
        crate::supplier::SupplierTagStore::get(self, env_id)
    }
    fn map(&self) -> HashMap<String, Value> {
        crate::supplier::SupplierTagStore::map(self)
    }
    fn set(&self, env_id: &str, tag: Option<&Value>) -> Option<Value> {
        match tag {
            Some(t) => crate::supplier::SupplierTagStore::set(self, env_id, t),
            None => {
                self.remove(env_id);
                None
            }
        }
    }
    fn apply_from_body(
        &self,
        env_id: &str,
        body: &Value,
        fallback_owner: Option<&str>,
        default_source: &str,
    ) -> Result<Option<Value>, crate::supplier::TagError> {
        crate::supplier::SupplierTagStore::apply_from_body(
            self,
            env_id,
            body,
            fallback_owner,
            default_source,
        )
    }
}

/// `requestLog` as the Gemini panel reads it (`None` from a method: the method is absent or
/// threw).
#[async_trait]
pub trait BillingStats: Send + Sync {
    /// `requestLog.billingStatsAsync({ bypass })`.
    async fn billing_stats(&self, bypass: bool) -> Option<Value>;
    /// `typeof requestLog.healthBuckets === 'function'`.
    fn has_health_buckets(&self) -> bool {
        false
    }
    /// `requestLog.healthBuckets({ now, vmId, slots, slotMin }).get(vmId)`.
    fn health_buckets(
        &self,
        _vm_id: &str,
        _now_ms: i64,
        _slots: i64,
        _slot_min: i64,
    ) -> Option<Value> {
        None
    }
    /// `requestLog.topErrors({ vmId, since })`.
    fn top_errors(&self, _vm_id: &str, _since: &str) -> Option<Value> {
        None
    }
    /// `requestLog.costByModel({ vmId })` (`None` = absent or threw → `[]`).
    async fn cost_by_model(&self, _vm_id: &str) -> Option<Value> {
        None
    }
    /// `requestLog.vmUsageStats({ vmId, days })` (`None` = absent or threw → `null`).
    async fn vm_usage_stats(&self, _vm_id: &str, _days: i64) -> Option<Value> {
        None
    }
}

/// `panelUsers.getById(id)` (owner validation).
pub trait PanelUsers: Send + Sync {
    fn exists(&self, user_id: &str) -> bool;
}

/// Removing a deleted account from the account pools (`new VmPoolsRepo(getDb()).removeVm(id)`).
pub trait PoolMembership: Send + Sync {
    fn remove_vm(&self, env_id: &str);
}

/// `terminal.issueTicket(id, { login })` (the Gemini terminal bridge, src/terminal.rs).
#[async_trait]
pub trait TerminalTickets: Send + Sync {
    async fn issue_ticket(
        &self,
        env_id: &str,
        login: bool,
    ) -> Result<Value, crate::error::PanelError>;
}

/// `deadSlotReaper` (S9): when wired, Gemini auto-stop records go through it.
pub trait AutoStopReaper: Send + Sync {
    /// `cancelGeminiAutoStop({ envId, actor, reason, email, ownerUserId, slotCode, clear })`
    /// -> `{ cancelled, auto_stop }`.
    fn cancel_gemini_auto_stop(&self, args: &Value) -> Value;
    /// `scheduleGeminiAutoStop({ envId, reason, detail, authState, actor, email, ownerUserId, slotCode })`.
    fn schedule_gemini_auto_stop(&self, args: &Value);
}

/// The Gemini scheduler as the panel reads it.
#[async_trait]
pub trait SchedulerView: Send + Sync {
    /// `geminiScheduler.inflightOf(id)` (`None` = no scheduler).
    fn inflight_of(&self, _env_id: &str) -> Option<Value> {
        None
    }
    /// `geminiScheduler.environmentRestriction(id)` →
    /// `{ restriction, circuit, liveUnschedulable?, liveNode? }`.
    fn environment_restriction(&self, _env_id: &str) -> Value {
        let mut m = Map::new();
        m.insert("restriction".into(), Value::Null);
        m.insert("circuit".into(), Value::Null);
        Value::Object(m)
    }
    /// [`SchedulerView::environment_restriction`] for every id from one live snapshot
    /// (`indexLiveNodesByKey`): the inventory reads it once per request instead of per row.
    fn environment_restrictions(&self, env_ids: &[String]) -> HashMap<String, Value> {
        env_ids
            .iter()
            .map(|id| (id.clone(), self.environment_restriction(id)))
            .collect()
    }
    /// `geminiScheduler?.completionEvidence` exists.
    fn has_completion_evidence(&self) -> bool {
        false
    }
    /// `completionEvidence({ ...env, owner_user_id }, proxyUrl)`.
    fn completion_evidence(&self, _env: &Value, _proxy_url: Option<&str>) -> Option<Value> {
        None
    }
    /// `geminiScheduler?.invalidateCatalogCache?.()`.
    fn invalidate_catalog_cache(&self) {}
    async fn credential_replaced(&self, _env_id: &str) {}
    fn model_result(&self, _id: &str, _model: &str, _result: &Value) {}
    fn recheck_model(&self, _id: &str) -> Option<String> {
        None
    }
    fn quota_group(&self, _model: &str) -> Option<String> {
        None
    }
    /// `triggerSchedulerSync(reason)` (`syncSchedulerConfig` / `syncConfigNow`).
    async fn sync_config_now(&self, _reason: &str) {}
    /// `geminiScheduler.listEnvironments().length`.
    fn known_environment_count(&self) -> usize {
        self.list_environments().len()
    }
    /// `geminiScheduler.listEnvironments()`.
    fn list_environments(&self) -> Vec<Value> {
        Vec::new()
    }
    /// Whether global `routing.pool.reset_priority` is enabled (defaults to `true`).
    fn reset_priority(&self) -> bool {
        true
    }
    /// `geminiScheduler.syncAccountQuotaState(id, account)` (`None`: no such method) ->
    /// `{ clearedModels, clearedGroups }`.
    fn sync_account_quota_state(&self, _env_id: &str, _account: &Value) -> Option<Value> {
        None
    }
}

pub struct NoScheduler;

impl SchedulerView for NoScheduler {}

/// Slot identities and active lifecycles of a whole inventory, read in one batch
/// (`prefetchSlotIdentitiesAsync` / `prefetchSlotLifecycleSummariesAsync`), keyed by env id.
pub struct SlotReadBatch {
    /// `resolveSlotIdentity(canonicalSlotId(id))` per environment that has one.
    pub identities: HashMap<String, Value>,
    /// Raw active lifecycle row per environment that has one.
    pub lifecycles: HashMap<String, Value>,
    /// Environments that changed tenants with their account unchanged
    /// ([`SlotSync::billing_restarted`]).
    pub billing_restarted: std::collections::HashSet<String>,
    /// `formatLifecycleSummary(row, nowMs)` (applied when a view is rendered).
    pub format_lifecycle: fn(&Value, i64) -> Option<Value>,
    /// PostgreSQL statements the batch issued (slow-log accounting).
    pub queries: u32,
}

impl SlotReadBatch {
    pub fn lifecycle_summary(&self, env_id: &str, now_ms: i64) -> Option<Value> {
        self.lifecycles
            .get(env_id)
            .and_then(|row| (self.format_lifecycle)(row, now_ms))
    }
}

/// `syncEnvsForRead` / `syncGeminiSlotAndLifecycle` (slot registry + lifecycle tracker).
pub trait SlotSync: Send + Sync {
    /// [`SlotSync::slot_identity`] / [`SlotSync::lifecycle_summary`] for every id in one batch;
    /// `None` = no batch read (the view falls back to the per-id methods).
    fn read_batch<'a>(&'a self, _env_ids: &'a [String]) -> BoxFuture<'a, Option<SlotReadBatch>> {
        Box::pin(async { None })
    }
    /// The environment changed tenants: only its current lifecycle counts, archived account totals
    /// and retained logs include the previous tenant's spend.
    fn billing_restarted(&self, _env_id: &str) -> bool {
        false
    }
    /// Returns whether a backfill happened (`didBackfill`).
    fn sync_for_read(&self, _envs: &[Value], _full_list: bool) -> bool {
        false
    }
    /// `slotRegistry.resolveSlotIdentity(canonicalSlotId(id))`.
    fn slot_identity(&self, _env_id: &str) -> Option<Value> {
        None
    }
    /// `lifecycleTracker` is wired (credential lifecycle fields are projected at all).
    fn has_lifecycle(&self) -> bool {
        false
    }
    /// `lifecycleTracker.getSlotLifecycleSummary(canonicalSlotId(id))`.
    fn lifecycle_summary(&self, _env_id: &str) -> Option<Value> {
        None
    }
    /// A lifecycle / registry side effect (`onCredentialStateChange`, `onCredentialEnded`,
    /// `recordEvent`, `syncSlotMetadata`, `markSlotInactive`, `onCredentialRefresh`); `event` is
    /// the Node argument object plus `"fn"`.
    fn lifecycle_event(&self, _event: Value) {}
    /// `syncGeminiSlotAndLifecycle(env, { loaded, ownerUserId, loadSource, actor })`.
    fn sync_slot_and_lifecycle(&self, _env: &Value, _opts: &Value) {}
    /// A person is enabling this environment: automatic stops made before now are undone and only
    /// newer evidence may stop it again.
    fn manual_enabled<'a>(&'a self, _env_id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }
}

pub struct NoSlotSync;

impl SlotSync for NoSlotSync {}

/// The Gemini CRAG subscription (`cragSubscription`, gemini/subscription.mjs) as the panel and the
/// background jobs drive it. Implemented by [`crate::subscription`]; `None` in the deps = Node
/// without a subscription (`license_unconfigured`).
#[async_trait]
pub trait GeminiSubscriptionApi: Send + Sync {
    /// `ensureEnvironmentSeat(id, { env }).catch(() => ({ bound: false })).bound`.
    async fn ensure_environment_seat(&self, env_id: &str, env: &Value) -> bool;
    /// Like `ensure_environment_seat`, returning `(bound, optional_error_code)` so callers
    /// (such as onboarding) can distinguish host/sandbox/mount failures from seat exhaustion.
    async fn ensure_environment_seat_detail(
        &self,
        env_id: &str,
        env: &Value,
    ) -> (bool, Option<String>) {
        (self.ensure_environment_seat(env_id, env).await, None)
    }
    /// `releaseEnvironment(id, { ignoreMissing, deferOnFailure })`.
    async fn release_environment(
        &self,
        env_id: &str,
        ignore_missing: bool,
        defer_on_failure: bool,
    ) -> Result<Value, crate::error::PanelError>;
}

/// `syncDiscoveredAgySlotModels(env)` (routes.mjs:3658-3677: grows the model policy, G2).
pub trait CatalogSync: Send + Sync {
    fn sync_discovered_models(&self, _env: &Value) {}
}

pub struct NoCatalogSync;

impl CatalogSync for NoCatalogSync {}

/// Per-environment computer identity directories (`data/computers/<id>`).
pub trait ComputerDirs: Send + Sync {
    /// `fs.rmSync(computerDirFor(id), { recursive: true, force: true })`.
    fn remove_computer_dir(&self, _env_id: &str) {}
    /// `fs.existsSync(path.join(computerDirFor(id), 'system')) ? collectComputerSystemFiles(dir) : null`.
    fn collect_system_files(&self, _env_id: &str) -> Option<Value> {
        None
    }
    /// `readComputerIdentityJson(computerDirFor(id))`.
    fn identity_json(&self, _env_id: &str) -> Option<Value> {
        None
    }
}

pub struct NoComputerDirs;

impl ComputerDirs for NoComputerDirs {}

/// The unified computer identity (identity/unified-identity.mjs, package S2) as the Gemini routes
/// use it. Absent = Node with a mock host and no identity storage (`canBuildNativeIdentity()`
/// false, `shouldRequireNativeIdentity()` false).
#[async_trait]
pub trait IdentityPort: Send + Sync {
    /// `canBuildNativeIdentity()`.
    fn can_build(&self) -> bool;
    /// `shouldRequireNativeIdentity()`.
    fn must_build(&self) -> bool;
    /// `readComputerProfile(computerDirFor(id))`.
    fn read_profile(&self, env_id: &str) -> Option<Value>;
    /// `fs.existsSync(computerDirFor(id))`.
    fn computer_dir_exists(&self, env_id: &str) -> bool;
    /// `syncUnifiedIdentityNetwork({...})` -> `{ profile, systemFiles }`; `args` carries the
    /// Node option object (`existingProfile`, `requestIp`, `proxyGeo`, `explicitGeo`,
    /// `fallbackSeed`, `persist`, `computerDir` = whether it exists).
    fn sync_network(&self, env_id: &str, args: &Value) -> Result<Value, crate::error::PanelError>;
    /// `buildNativeIdentity({...})` / `createUnifiedComputerIdentity({...})` -> `{ profile, systemFiles }`.
    fn create(&self, env_id: &str, args: &Value) -> Result<Value, crate::error::PanelError>;
    /// `materializeUnifiedComputerIdentity({ outDir: computerDirFor(id), envId: id, provider:
    /// 'gemini', computerProfile, systemFiles, identityJson, requestIp, proxyGeo,
    /// telemetryEnabled, telemetryMode, account })` -> `{ profile, systemFiles }` (package
    /// import; writes the imported identity without regenerating it).
    fn materialize(&self, env_id: &str, args: &Value) -> Result<Value, crate::error::PanelError> {
        let _ = (env_id, args);
        Err(crate::error::PanelError::host(
            "gemini_computer_unavailable",
            503,
        ))
    }
}

/// `pool.detectGeo(proxyId)` (proxy pool, S5): `Some(geo)` when detection produced one.
#[async_trait]
pub trait GeoDetect: Send + Sync {
    async fn detect_geo(&self, proxy_id: &str) -> Option<Value>;
}

#[cfg(test)]
mod extension_tests {
    use super::*;

    struct Tagged;
    impl SupplierTags for Tagged {
        fn default_schedule_level_for(&self, tag: &Value) -> Option<i64> {
            tag["level"].as_i64()
        }
        fn get(&self, _: &str) -> Option<Value> {
            None
        }
        fn map(&self) -> HashMap<String, Value> {
            HashMap::new()
        }
        fn set(&self, _: &str, _: Option<&Value>) -> Option<Value> {
            None
        }
        fn apply_from_body(
            &self,
            _: &str,
            _: &Value,
            _: Option<&str>,
            _: &str,
        ) -> Result<Option<Value>, crate::supplier::TagError> {
            Ok(None)
        }
    }

    #[test]
    fn schedule_policy_is_opt_in() {
        let base = crate::supplier::SupplierTagStore::new(None, Arc::new(|| 1));
        let tag = serde_json::json!({"level": 3});
        assert_eq!(base.default_schedule_level_for(&tag), None);
        assert_eq!(Tagged.default_schedule_level_for(&tag), Some(3));
    }
}
