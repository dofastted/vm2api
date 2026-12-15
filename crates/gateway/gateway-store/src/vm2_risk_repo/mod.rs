//! Lightweight risk, JEV usage, and pool client-policy repository adapters built directly on
//! [`GatewayStore`](crate::GatewayStore)'s single `deadpool-postgres` pool and [`GatewayCache`].
//!
//! Zero separate PG connection pools are created here: every query borrows from the shared
//! [`StoreDatabase`], uses `pg_advisory_xact_lock` where serialized updates are required, and
//! routes cross-instance invalidation through [`GatewayCache`] (Redis Pub/Sub + PG `NOTIFY`).

pub mod jev_usage;
pub mod js_compat;
pub mod policy_device_cooldowns;
pub mod refusal_device_blocks;
pub mod refusal_guards;
pub mod refusal_session_blocks;
pub mod similarity;

use crate::cache::GatewayCache;
use crate::db::StoreDatabase;
use crate::error::StoreError;
use crate::traits::CacheInvalidator;
use parking_lot::RwLock;
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

pub const RISK_BANS_DEVICE_PREFIX: &str = "risk:bans:device:";
pub const RISK_BANS_SESSION_PREFIX: &str = "risk:bans:session:";
pub const RISK_GUARDS_PREFIX: &str = "risk:guards:";
pub const RISK_COOLDOWNS_PREFIX: &str = "risk:cooldowns:";
pub const LOCAL_RISK_WRITE_REASON: &str = "vm2_risk_local";

pub type Vm2Result<T> = std::result::Result<T, StoreError>;

pub(crate) fn map_pg_err(e: tokio_postgres::Error) -> StoreError {
    if let Some(db) = e.as_db_error() {
        StoreError::Database(format!("{} (sqlstate={})", db.message(), db.code().code()))
    } else {
        StoreError::Database(e.to_string())
    }
}

pub(crate) fn map_pool_err(e: deadpool_postgres::PoolError) -> StoreError {
    match e {
        deadpool_postgres::PoolError::Backend(err) => map_pg_err(err),
        other => StoreError::Database(format!("pg pool error: {other}")),
    }
}

pub(crate) fn is_retryable_pg_conflict(err: &StoreError) -> bool {
    match err {
        StoreError::Database(msg) => {
            msg.contains("sqlstate=40P01") || msg.contains("sqlstate=40001")
        }
        _ => false,
    }
}

pub(crate) async fn retry_conflicts<T, F, Fut>(mut f: F) -> Vm2Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Vm2Result<T>>,
{
    let mut attempt = 0u64;
    loop {
        match f().await {
            Err(e) if is_retryable_pg_conflict(&e) && attempt < 3 => {
                attempt += 1;
                tokio::time::sleep(std::time::Duration::from_millis(5 * attempt)).await;
            }
            other => return other,
        }
    }
}

pub(crate) fn clamp_limit(limit: Option<i64>, default: i64, max: i64) -> i64 {
    match limit {
        Some(n) if n != 0 => n.clamp(1, max),
        _ => default,
    }
}

fn system_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Shared handle to `GatewayStore`'s existing PG18 pool and `GatewayCache` invalidation bus.
#[derive(Clone)]
pub struct Vm2RiskStore {
    inner: Arc<Vm2RiskStoreInner>,
}

struct Vm2RiskStoreInner {
    db: StoreDatabase,
    cache: Arc<GatewayCache>,
    jev_next_prune_at: AtomicI64,
    pool_policies: RwLock<HashMap<String, Option<String>>>,
    pool_policies_loaded: AtomicBool,
    pool_policy_missing_col_warned: AtomicBool,
}

impl Vm2RiskStore {
    pub fn new(db: StoreDatabase, cache: Arc<GatewayCache>) -> Self {
        let store = Self {
            inner: Arc::new(Vm2RiskStoreInner {
                db,
                cache: Arc::clone(&cache),
                jev_next_prune_at: AtomicI64::new(0),
                pool_policies: RwLock::new(HashMap::new()),
                pool_policies_loaded: AtomicBool::new(false),
                pool_policy_missing_col_warned: AtomicBool::new(false),
            }),
        };

        // Keep per-pool `claude_client_policy` cache in sync with PG NOTIFY / Redis Pub/Sub.
        let weak = Arc::downgrade(&store.inner);
        cache.register_listener(move |prefixes, reason| {
            if reason == Some(LOCAL_RISK_WRITE_REASON) {
                return;
            }
            let hit = reason != Some("remote_invalidation")
                || prefixes.iter().any(|p| {
                    p.starts_with("entity:pool:")
                        || p == "entity:"
                        || p.starts_with("sched:")
                        || p.starts_with("risk:")
                });
            if !hit {
                return;
            }
            if let Some(inner) = weak.upgrade() {
                let s = Vm2RiskStore { inner };
                if let Ok(rt) = tokio::runtime::Handle::try_current() {
                    rt.spawn(async move {
                        let _ = s.refresh_pool_client_policies().await;
                    });
                }
            }
        });

        store
    }

    pub fn db(&self) -> &StoreDatabase {
        &self.inner.db
    }

    pub fn cache(&self) -> &Arc<GatewayCache> {
        &self.inner.cache
    }

    pub async fn get_conn(&self) -> Vm2Result<deadpool_postgres::Object> {
        self.inner.db.pool().get().await.map_err(map_pool_err)
    }

    pub fn now_ms(&self) -> i64 {
        system_now_ms()
    }

    pub fn now_iso(&self) -> String {
        js_compat::iso_from_ms(self.now_ms())
    }

    pub(crate) fn jev_next_prune_at(&self) -> &AtomicI64 {
        &self.inner.jev_next_prune_at
    }

    /// Broadcast a risk-table mutation to peer instances via Redis Pub/Sub + PG `NOTIFY`.
    pub fn notify_risk_prefixes(&self, prefixes: &[&str]) {
        let owned: Vec<String> = prefixes.iter().map(|s| (*s).to_string()).collect();
        if owned.is_empty() {
            return;
        }
        let _ = self
            .inner
            .cache
            .invalidate_prefixes(&owned, Some(LOCAL_RISK_WRITE_REASON));
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let cache = Arc::clone(&self.inner.cache);
            let db = self.inner.db.clone();
            rt.spawn(async move {
                cache.publish_invalidation(&owned, Some(&db)).await;
            });
        }
    }

    /// Refresh the in-memory map of `COALESCE(scheduler_pools.claude_client_policy, vm_pools.claude_client_policy)`.
    pub async fn refresh_pool_client_policies(&self) -> Vm2Result<usize> {
        let conn = self.get_conn().await?;
        let res = conn
            .query(
                "SELECT COALESCE(sp.id, vp.id) AS id,
                        COALESCE(sp.claude_client_policy, vp.claude_client_policy) AS claude_client_policy
                 FROM scheduler_pools sp
                 FULL OUTER JOIN vm_pools vp ON vp.id = sp.id",
                &[],
            )
            .await;
        match res {
            Ok(rows) => {
                let mut map = HashMap::with_capacity(rows.len());
                for r in rows {
                    let id: String = r.get(0);
                    let policy: Option<String> = r.get(1);
                    map.insert(id, policy.filter(|s| !s.trim().is_empty()));
                }
                let len = map.len();
                *self.inner.pool_policies.write() = map;
                self.inner
                    .pool_policies_loaded
                    .store(true, Ordering::Release);
                Ok(len)
            }
            Err(e) => {
                if e.code().map(|c| c.code()) == Some("42703") {
                    if !self
                        .inner
                        .pool_policy_missing_col_warned
                        .swap(true, Ordering::AcqRel)
                    {
                        tracing::warn!(
                            "claude_client_policy column not present yet (apply PG migration 037); defaulting to global policy"
                        );
                    }
                    self.inner.pool_policies.write().clear();
                    self.inner
                        .pool_policies_loaded
                        .store(true, Ordering::Release);
                    Ok(0)
                } else {
                    Err(map_pg_err(e))
                }
            }
        }
    }

    /// Lock-free lookup of cached per-pool `claude_client_policy` (`None` = inherit global).
    pub fn pool_claude_client_policy(&self, pool_id: &str) -> Option<String> {
        self.inner
            .pool_policies
            .read()
            .get(pool_id)
            .cloned()
            .flatten()
    }

    pub fn pool_policies_loaded(&self) -> bool {
        self.inner.pool_policies_loaded.load(Ordering::Acquire)
    }

    pub fn policy_device_cooldowns(&self) -> policy_device_cooldowns::PolicyDeviceCooldownsRepo {
        policy_device_cooldowns::PolicyDeviceCooldownsRepo::new(self.clone())
    }

    pub fn refusal_device_blocks(&self) -> refusal_device_blocks::RefusalDeviceBlocksRepo {
        refusal_device_blocks::RefusalDeviceBlocksRepo::new(self.clone())
    }

    pub fn refusal_guards(&self) -> refusal_guards::RefusalGuardsRepo {
        refusal_guards::RefusalGuardsRepo::new(self.clone())
    }

    pub fn refusal_session_blocks(&self) -> refusal_session_blocks::RefusalSessionBlocksRepo {
        refusal_session_blocks::RefusalSessionBlocksRepo::new(self.clone())
    }

    pub fn jev_usage(&self) -> jev_usage::JevUsageRepo {
        jev_usage::JevUsageRepo::new(self.clone())
    }
}
