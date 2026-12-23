//! Service-layer ports the panel foundation calls. Handlers never touch tables directly
//! (architecture §3.1); other packages (store / slot / keys / scheduler) provide the implementations.
//! Each port has a conservative default so the foundation runs on its own in tests.

use crate::mutation::MutationPlan;
use crate::store::StoreError;
use async_trait::async_trait;
use http::{HeaderValue, StatusCode, header::HeaderName};
use serde_json::{Map, Value};

/// Result of checking a bearer that is neither a panel session nor the master key.
#[derive(Clone, Debug)]
pub enum ManagedKeyOutcome {
    /// Unknown / revoked key -> 401 `invalid_api_key`.
    Invalid,
    /// A live managed client key -> the panel answers 403 (`Panel requires admin login or master API key`).
    Valid,
    /// The key store's own rejection (`key_group_mismatch`, quota / RPM / concurrency gates).
    Rejected {
        status: StatusCode,
        body: Value,
        headers: Vec<(HeaderName, HeaderValue)>,
    },
}

/// `apiKeyStore.authenticateAsync` + `canAcceptAsync` as seen from `requireAuthAsync` (server.mjs:1686-1716).
#[async_trait]
pub trait ManagedKeyAuth: Send + Sync {
    async fn classify(&self, token: &str, method: &str, path: &str) -> ManagedKeyOutcome;
}

/// Default: no managed keys known (every non-session, non-master bearer is 401).
pub struct NoManagedKeys;

#[async_trait]
impl ManagedKeyAuth for NoManagedKeys {
    async fn classify(&self, _token: &str, _method: &str, _path: &str) -> ManagedKeyOutcome {
        ManagedKeyOutcome::Invalid
    }
}

/// Resource owners for tenant 404s (`denyIfUserMissesVm` / `denyIfUserMissesProxy`, panel-tenant.mjs).
/// `Ok(None)`: the resource does not exist. `Ok(Some(owner))`: exists, `owner` = normalized owner id.
#[async_trait]
pub trait OwnershipResolver: Send + Sync {
    async fn vm_owner(&self, vm_id: &str) -> Result<Option<Option<String>>, StoreError>;
    async fn proxy_owner(&self, proxy_id: &str) -> Result<Option<Option<String>>, StoreError>;
}

/// Default: nothing exists (tenants get 404 for every slot/proxy path; admins are unaffected).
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

/// `slotMigrationBusy(projectRoot, id)` (panel-routes.mjs:3266-3272).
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

/// Runs the post-write hooks (`invalidateCachesForPanelMutation` + `notifySchedulerConfigChanged`).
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

/// Extra top-level fields of `GET /api/panel/me` (`afoBackendModeStore.getView()`:
/// `backend_mode`, `afo_mode`).
pub trait MeExtras: Send + Sync {
    fn extras(&self) -> Map<String, Value>;
}

pub struct NoMeExtras;

impl MeExtras for NoMeExtras {
    fn extras(&self) -> Map<String, Value> {
        Map::new()
    }
}

/// Slot records as the panel reads them (`listVms(projectRoot)`, vm.json files) and the one slot
/// write the user routes need. Implemented by the slot package (vm2-slot registry).
#[async_trait]
pub trait SlotDirectory: Send + Sync {
    /// `listVms(projectRoot, routing)` views (credential-free summaries), file order.
    async fn list_views(&self) -> Vec<Value>;
    /// `reclaimAssignedVms(projectRoot, new Set([ownerId]))`: admin-assigned slots of the owner go
    /// back to the platform pool (owner `null`, origin `platform`). Returns the reclaimed ids.
    async fn reclaim_assigned(&self, owner_user_id: &str) -> Result<Vec<String>, String>;
}

/// Default: no slot records.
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

/// Data access for the business handlers (P3+): the shared PostgreSQL store (Node-identical SQL,
/// `vm2-store`) and the slot directory. `None` in [`crate::state::PanelInner::data`] means the
/// panel runs without a database (framework tests); data routes then answer 500.
#[derive(Clone)]
pub struct PanelData {
    pub store: vm2_store::Store,
    pub slots: std::sync::Arc<dyn SlotDirectory>,
    /// `requestLog.keyUsageStats` (usage_logs aggregation, P4).
    pub key_usage: std::sync::Arc<dyn KeyUsageStats>,
    /// `routing.concurrency.default_key_concurrency ?? default_max_per_account ?? 20`.
    pub default_key_concurrency: f64,
    /// Optional live reader overriding [`Self::default_key_concurrency`] when routing reloads.
    pub live_default_key_concurrency: Option<std::sync::Arc<dyn Fn() -> f64 + Send + Sync>>,
    pub key_snapshot:
        Option<std::sync::Arc<dyn Fn() -> scheduler_proto::ConfigSnapshot + Send + Sync>>,
    /// SWR cache of `GET /api/panel/api-keys` (`dash:panel:` namespace).
    pub key_list_cache: std::sync::Arc<crate::swr::PanelCache>,
    /// Proxy / request-log facts and the usage-profile writer for onboarding.
    pub facts: std::sync::Arc<dyn OnboardingFacts>,
    /// PANELGAPS (P3-05): `apiKeyStore.inflight` and the live log's in-flight rows of the key
    /// list (`GET /api-keys`).
    pub key_inflight: std::sync::Arc<dyn KeyInflight>,
}

/// The two in-flight sources of `GET /api/panel/api-keys` (panel-routes.mjs:3655-3693).
pub trait KeyInflight: Send + Sync {
    /// `apiKeyStore.inflight?.get?.(id) || 0` (requests of the key admitted by this process).
    fn process_inflight(&self, key_id: &str) -> u64;
    /// `liveLogs.listLiveAndRecent({ limit: 500, includeRecent: false })`, counted per
    /// `api_key_id` over the rows with `in_flight` (errors → empty, like Node's `catch {}`).
    fn live_inflight_by_key(&self) -> std::collections::HashMap<String, u64>;
}

/// Default: nothing in flight (the panel process serves no inference).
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

/// `requestLog.keyUsageStats({ apiKeyId, days })` (`|| null` when the log is unavailable).
/// `Err` = the statement threw: Node's sync read throws out of the route to the server's catch
/// (server.mjs:3205-3216) → 500 `internal error`.
#[async_trait]
pub trait KeyUsageStats: Send + Sync {
    async fn key_usage_stats(&self, api_key_id: &str, days: u32) -> Result<Value, String>;
}

/// No request log (`requestLog?.keyUsageStats?.(...) || null` → `null`).
pub struct NoKeyUsage;

#[async_trait]
impl KeyUsageStats for NoKeyUsage {
    async fn key_usage_stats(&self, _api_key_id: &str, _days: u32) -> Result<Value, String> {
        Ok(Value::Null)
    }
}

/// The panel was built without [`PanelData`]: data routes answer Node's generic 500.
#[derive(Clone, Copy, Debug)]
pub struct NoData;

impl axum::response::IntoResponse for NoData {
    fn into_response(self) -> axum::response::Response {
        crate::response::internal_error()
    }
}

/// What onboarding reads from other subsystems (panel-routes.mjs:562-584) and the usage-profile
/// writer (usage-profile.mjs `applyUsageProfile`, P5 settings package).
#[async_trait]
pub trait OnboardingFacts: Send + Sync {
    /// `proxyPool.panelSnapshot({ role, ownerUserId }).proxies.length`.
    async fn visible_proxy_count(&self, role: &str, owner_user_id: Option<&str>) -> usize;
    /// `requestLog.hasSuccessfulRequest({ owner_user_id })` (`usage_logs` 2xx, ownerPred).
    async fn has_successful_request(&self, owner_user_id: Option<&str>) -> bool;
    /// `applyUsageProfile({ mode })` for a validated mode (`personal` | `relay`); `Err` = the
    /// `invalid_profile` message.
    async fn apply_usage_profile(&self, mode: &str) -> Result<(), String>;
}

/// Default: no proxies, no traffic, profiles not wired (answers `invalid_profile`).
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
