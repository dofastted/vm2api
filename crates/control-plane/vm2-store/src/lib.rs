//! vm2 PostgreSQL storage layer for the Rust rewrite.
//!
//! Shares the live database with the Node build (same tables, advisory lock names, timestamp
//! strings, JSON-in-TEXT columns and `enc:v1:` encrypted columns), so
//! Node can be rolled back onto a database Rust has been writing. Where Node relied on its
//! single thread for read-modify-write sequences, the repositories here use one atomic SQL
//! statement or a transaction holding a per-subject advisory lock (data.md 难点 1).
//!
//! - [`repos`]: hot-path tables (F3), configuration tables (F4: scheduler pools / bindings /
//!   sticky / penalties, vm_pools CRUD, proxies + `bound_vm_id` encoding, cluster nodes + direct
//!   links, Gemini owners, backups, redeem codes, the `vms` mirror) and runtime tables (F5:
//!   accounts + allocations, account runtime, slot identities, credential lifecycles + events,
//!   sticky sessions, daily session gate, thinking owners, evidence files, notify audit). F4/F5
//!   writes return `vm2_core::Committed<T>` carrying the invalidation Node's
//!   `onDbTablesMutated` would have sent ([`cache::table_prefixes`]).
//! - [`log_writer`]: usage / attempt / debug batch writer, one lane per request id.
//! - [`flushers`]: billing, quota, JEV usage and credential-lifecycle batch writers.
//! - [`usage_logs_view`]: keyset-paginated `usage_logs` reads for the log page.
//!
//! - [`migrations`]: the `migrations-runner.mjs` executor over the embedded
//!   `migrations/` set (001..038), on one unpooled session
//!   ([`pool::connect_direct`]); the only DDL this crate runs.
//!
//! The schema is owned by `migrations/`; this crate builds no connection pool:
//! [`pool::Db`] borrows `gateway_store::GatewayStore`'s pool.
//!
//! Deliberate departures from Node are listed in DIFFERENCES.md.

pub mod cache;
pub mod config;
pub mod error;
pub mod flushers;
pub mod jscompat_local;
pub mod log_writer;
pub mod loose;
pub mod migrations;
pub mod pool;
pub mod repos;
pub mod secure;
pub mod sql_split;
pub mod time;
pub mod usage_health;
pub mod usage_logs_view;

pub use error::{Result, StoreError};

use cache::{CacheHub, TypedCache};
use config::CacheConfig;
use pool::Db;
use repos::api_keys::ApiKeyRecord;
use repos::settings::SettingEntry;
use repos::users::UserRecord;
use secure::SecretBox;
use std::sync::Arc;
use time::SharedClock;

/// Typed cache domains owned by the store.
pub struct Caches {
    pub settings: Arc<TypedCache<SettingEntry>>,
    pub users_by_id: Arc<TypedCache<Option<UserRecord>>>,
    pub users_by_name: Arc<TypedCache<Option<UserRecord>>>,
    pub group_rate: Arc<TypedCache<f64>>,
    pub api_key_auth: Arc<TypedCache<ApiKeyRecord>>,
    pub pool_policy: Arc<TypedCache<Option<String>>>,
}

pub(crate) struct StoreInner {
    pub db: Db,
    pub clock: SharedClock,
    pub cache: Arc<CacheHub>,
    pub caches: Caches,
    pub secret: SecretBox,
    pub guards: Arc<repos::refusal_guards::GuardSnapshotCell>,
    pub jev_next_prune_at: std::sync::atomic::AtomicI64,
    pub panel_sessions_last_prune_at: std::sync::atomic::AtomicI64,
    pub direct_links: repos::cluster_nodes::DirectLinksCache,
    pub thinking_owners: repos::thinking_owners::OwnerCaches,
}

/// Cheap-to-clone handle shared by every repository.
#[derive(Clone)]
pub struct Store {
    pub(crate) key_hook: Option<Arc<dyn repos::api_keys::KeyWriteHook>>,
    pub(crate) inner: Arc<StoreInner>,
    key_scope_guard: Option<repos::api_keys::KeyScopeGuard>,
}

impl Store {
    /// Restrict just this request's writes, never other handles sharing the same pool.
    pub fn with_key_scope_guard(&self, guard: repos::api_keys::KeyScopeGuard) -> Self {
        Self {
            key_scope_guard: Some(guard),
            ..self.clone()
        }
    }

    pub fn new(db: Db, clock: SharedClock, cache_config: CacheConfig, secret: SecretBox) -> Store {
        let hub = CacheHub::new(cache_config);
        let caches = Caches {
            settings: hub.domain(cache::SETTING_PREFIX, cache::SETTING_TTL_MS),
            users_by_id: hub.domain(cache::USER_ID_PREFIX, cache::USER_TTL_MS),
            users_by_name: hub.domain(cache::USER_NAME_PREFIX, cache::USER_TTL_MS),
            group_rate: hub.domain(cache::GROUP_RATE_PREFIX, cache::GROUP_TTL_MS),
            api_key_auth: hub.domain(
                cache::APIKEY_AUTH_PREFIX,
                hub.config.api_key_ttl_ms.clamp(1_000, 15_000),
            ),
            pool_policy: hub.domain(cache::POOL_POLICY_PREFIX, cache::POOL_TTL_MS),
        };
        let guards = Arc::new(repos::refusal_guards::GuardSnapshotCell::default());
        {
            let cell = guards.clone();
            hub.register_listener(move |prefixes, _| {
                if prefixes.iter().any(|p| {
                    cache::RISK_GUARDS_PREFIX.starts_with(p.as_str())
                        || p.starts_with(cache::RISK_GUARDS_PREFIX)
                }) {
                    cell.clear();
                }
            });
        }
        Store {
            key_scope_guard: None,
            key_hook: None,
            inner: Arc::new(StoreInner {
                db,
                clock,
                cache: hub,
                caches,
                secret,
                guards,
                jev_next_prune_at: std::sync::atomic::AtomicI64::new(0),
                panel_sessions_last_prune_at: std::sync::atomic::AtomicI64::new(i64::MIN / 2),
                direct_links: Default::default(),
                thinking_owners: Default::default(),
            }),
        }
    }

    /// Build on the process's `GatewayStore`: the repositories borrow its PostgreSQL pool (no second
    /// pool, no DDL), cache settings and `VM2API_DB_SECRET` come from the Node environment variables.
    /// The cache hub keeps its own L1 and is bridged both ways to `gateway.cache`
    /// ([`CacheHub::bridge_gateway`]), so control-plane writes reach data-plane auth at once.
    pub fn from_gateway(gateway: &gateway_store::GatewayStore) -> Store {
        let store = Store::new(
            Db::from_gateway(gateway),
            Arc::new(time::SystemClock),
            CacheConfig::from_env(),
            SecretBox::from_env(),
        );
        store
            .cache()
            .bridge_gateway(Arc::clone(&gateway.cache), gateway.db.clone());
        store
    }

    pub fn db(&self) -> &Db {
        &self.inner.db
    }
    pub fn clock(&self) -> &SharedClock {
        &self.inner.clock
    }
    pub fn now_ms(&self) -> i64 {
        self.inner.clock.now_ms()
    }
    pub fn now_iso(&self) -> String {
        jscompat_local::iso_from_ms(self.now_ms())
    }
    pub fn cache(&self) -> &Arc<CacheHub> {
        &self.inner.cache
    }
    pub fn caches(&self) -> &Caches {
        &self.inner.caches
    }
    pub fn secret(&self) -> &SecretBox {
        &self.inner.secret
    }

    pub fn settings(&self) -> repos::settings::SettingsRepo {
        repos::settings::SettingsRepo::new(self.clone())
    }
    pub fn users(&self) -> repos::users::UsersRepo {
        repos::users::UsersRepo::new(self.clone())
    }
    pub fn groups(&self) -> repos::groups::GroupsRepo {
        repos::groups::GroupsRepo::new(self.clone())
    }
    /// Clone a request-local handle. The shared store and other requests retain their own policy.
    pub fn with_key_hook(&self, hook: Arc<dyn repos::api_keys::KeyWriteHook>) -> Self {
        Self {
            key_hook: Some(hook),
            ..self.clone()
        }
    }

    pub fn api_keys(&self) -> repos::api_keys::ApiKeysRepo {
        repos::api_keys::ApiKeysRepo::new(self.clone())
    }
    pub fn api_endpoints(&self) -> repos::api_endpoints::ApiEndpointsRepo {
        repos::api_endpoints::ApiEndpointsRepo::new(self.clone())
    }
    pub fn codex_slot_runtime(&self) -> repos::codex_slot_runtime::CodexSlotRuntimeRepo {
        repos::codex_slot_runtime::CodexSlotRuntimeRepo::new(self.clone())
    }
    pub fn vm_pools(&self) -> repos::vm_pools::VmPoolsRepo {
        repos::vm_pools::VmPoolsRepo::new(self.clone())
    }
    pub fn panel_sessions(&self) -> repos::panel_sessions::PanelSessionsRepo {
        repos::panel_sessions::PanelSessionsRepo::new(self.clone())
    }
    pub fn plugins(&self) -> repos::plugins::PluginsRepo {
        repos::plugins::PluginsRepo::new(self.clone())
    }
    pub fn refusal_device_blocks(&self) -> repos::refusal_device_blocks::RefusalDeviceBlocksRepo {
        repos::refusal_device_blocks::RefusalDeviceBlocksRepo::new(self.clone())
    }
    pub fn refusal_session_blocks(
        &self,
    ) -> repos::refusal_session_blocks::RefusalSessionBlocksRepo {
        repos::refusal_session_blocks::RefusalSessionBlocksRepo::new(self.clone())
    }
    pub fn refusal_guards(&self) -> repos::refusal_guards::RefusalGuardsRepo {
        repos::refusal_guards::RefusalGuardsRepo::new(self.clone())
    }
    pub fn policy_device_cooldowns(
        &self,
    ) -> repos::policy_device_cooldowns::PolicyDeviceCooldownsRepo {
        repos::policy_device_cooldowns::PolicyDeviceCooldownsRepo::new(self.clone())
    }
    pub fn jev_usage(&self) -> repos::jev_usage::JevUsageRepo {
        repos::jev_usage::JevUsageRepo::new(self.clone())
    }

    // ---- F4 configuration tables
    pub fn scheduler_pools(&self) -> repos::scheduler_pools::SchedulerPoolsRepo {
        repos::scheduler_pools::SchedulerPoolsRepo::new(self.clone())
    }
    pub fn proxies(&self) -> repos::proxies::ProxiesRepo {
        repos::proxies::ProxiesRepo::new(self.clone())
    }
    pub fn cluster_nodes(&self) -> repos::cluster_nodes::ClusterNodesRepo {
        repos::cluster_nodes::ClusterNodesRepo::new(self.clone())
    }
    pub fn gemini_owners(&self) -> repos::gemini_owners::GeminiOwnersRepo {
        repos::gemini_owners::GeminiOwnersRepo::new(self.clone())
    }
    pub fn backup_records(&self) -> repos::backup_records::BackupRecordsRepo {
        repos::backup_records::BackupRecordsRepo::new(self.clone())
    }
    pub fn redeem_codes(&self) -> repos::redeem_codes::RedeemCodesRepo {
        repos::redeem_codes::RedeemCodesRepo::new(self.clone())
    }
    pub fn vms(&self) -> repos::vms::VmsRepo {
        repos::vms::VmsRepo::new(self.clone())
    }

    // ---- F5 runtime / log / billing / risk tables
    pub fn accounts(&self) -> repos::accounts::AccountsRepo {
        repos::accounts::AccountsRepo::new(self.clone())
    }
    pub fn account_runtime(&self) -> repos::account_runtime::AccountRuntimeRepo {
        repos::account_runtime::AccountRuntimeRepo::new(self.clone())
    }
    pub fn slot_identities(&self) -> repos::slot_identities::SlotIdentitiesRepo {
        repos::slot_identities::SlotIdentitiesRepo::new(self.clone())
    }
    pub fn credential_lifecycles(&self) -> repos::credential_lifecycles::CredentialLifecyclesRepo {
        repos::credential_lifecycles::CredentialLifecyclesRepo::new(self.clone())
    }
    pub fn sticky_sessions(&self) -> repos::sticky_sessions::StickySessionsRepo {
        repos::sticky_sessions::StickySessionsRepo::new(self.clone())
    }
    pub fn daily_session_gate(&self) -> repos::daily_session_gate::DailySessionGateRepo {
        repos::daily_session_gate::DailySessionGateRepo::new(self.clone())
    }
    pub fn thinking_owners(&self) -> repos::thinking_owners::ThinkingOwnersRepo {
        repos::thinking_owners::ThinkingOwnersRepo::new(self.clone())
    }
    pub fn notify_audit(&self) -> repos::notify_audit::NotifyAuditRepo {
        repos::notify_audit::NotifyAuditRepo::new(self.clone())
    }
    pub fn evidence_files(&self) -> repos::evidence_files::EvidenceFilesRepo {
        repos::evidence_files::EvidenceFilesRepo::new(self.clone())
    }
    pub fn remediation(&self) -> repos::remediation::RemediationRepo {
        repos::remediation::RemediationRepo::new(self.clone())
    }
    /// The scrolling usage-log view (`UsageLogsView`; `None` = default muted classes `['auth']`).
    pub fn usage_logs_view(&self, muted: Option<Vec<String>>) -> usage_logs_view::UsageLogsView {
        usage_logs_view::UsageLogsView::new(self.clone(), muted)
    }
}
