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
pub const RISK_RELOAD_TIMEOUT: std::time::Duration = crate::db::LOCKED_QUERY_TIMEOUT;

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
    pool_policies_refresh_lock: tokio::sync::Mutex<()>,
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
                pool_policies_refresh_lock: tokio::sync::Mutex::new(()),
            }),
        };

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

    pub async fn get_conn_before(
        &self,
        deadline: tokio::time::Instant,
    ) -> Vm2Result<crate::db::InUse> {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(StoreError::Timeout("pg pool get timed out".to_owned()));
        }
        let timeouts = deadpool_postgres::Timeouts {
            wait: Some(remaining),
            create: Some(remaining),
            recycle: Some(remaining),
        };
        let client = tokio::time::timeout_at(deadline, self.inner.db.pool().timeout_get(&timeouts))
            .await
            .map_err(|_| StoreError::Timeout("pg pool get timed out".to_owned()))?
            .map_err(map_pool_err)?;
        Ok(crate::db::InUse::new(client))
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

    pub async fn refresh_pool_client_policies(&self) -> Vm2Result<usize> {
        let _refresh_guard = self.inner.pool_policies_refresh_lock.lock().await;
        let deadline = tokio::time::Instant::now() + RISK_RELOAD_TIMEOUT;
        let conn = self.get_conn_before(deadline).await?;
        let query = conn.query(
            "SELECT COALESCE(sp.id, vp.id) AS id,
                    COALESCE(sp.claude_client_policy, vp.claude_client_policy) AS claude_client_policy
             FROM scheduler_pools sp
             FULL OUTER JOIN vm_pools vp ON vp.id = sp.id",
            &[],
        );
        let res = match tokio::time::timeout_at(deadline, query).await {
            Ok(res) => res,
            Err(_) => {
                return Err(StoreError::Timeout(
                    "refresh_pool_client_policies timed out".to_owned(),
                ));
            }
        };
        match res {
            Ok(rows) => {
                let _ = conn.release();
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
                if e.code().is_some() {
                    let _ = conn.release();
                }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::GatewayCacheConfig;
    use crate::db::test_pg::IsolatedPgSchema;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::Notify;

    #[tokio::test]
    async fn v2_p6_pool_policy_concurrent_refresh_does_not_overwrite_with_stale() {
        let Some(pg) = IsolatedPgSchema::open("risk_pol_race", 4).await else {
            return;
        };
        let admin = pg.pool.get().await.unwrap();
        admin
            .batch_execute(
                r#"
                CREATE TABLE scheduler_pools (
                    id TEXT PRIMARY KEY,
                    claude_client_policy TEXT
                );
                CREATE TABLE vm_pools (
                    id TEXT PRIMARY KEY,
                    claude_client_policy TEXT
                );
                INSERT INTO scheduler_pools (id, claude_client_policy)
                VALUES ('p1', 'old_policy');
                "#,
            )
            .await
            .unwrap();

        let mut relay_url = url::Url::parse(&pg.url).unwrap();
        let target = (
            relay_url.host_str().unwrap().to_owned(),
            relay_url.port().unwrap_or(5432),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_port = listener.local_addr().unwrap().port();
        relay_url.set_host(Some("127.0.0.1")).unwrap();
        relay_url.set_port(Some(relay_port)).unwrap();
        relay_url
            .query_pairs_mut()
            .append_pair("sslmode", "disable");

        let held_once = Arc::new(AtomicBool::new(false));
        let held = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let relay_task = tokio::spawn({
            let held_once = Arc::clone(&held_once);
            let held = Arc::clone(&held);
            let release = Arc::clone(&release);
            async move {
                while let Ok((mut client, _)) = listener.accept().await {
                    let target = target.clone();
                    let held_once = Arc::clone(&held_once);
                    let held = Arc::clone(&held);
                    let release = Arc::clone(&release);
                    tokio::spawn(async move {
                        let Ok(mut server) = TcpStream::connect(target).await else {
                            return;
                        };
                        let (mut cr, mut cw) = client.split();
                        let (mut sr, mut sw) = server.split();
                        let c2s = tokio::io::copy(&mut cr, &mut sw);
                        let s2c = async {
                            let mut buf = [0u8; 8192];
                            while let Ok(n) = sr.read(&mut buf).await {
                                if n == 0 {
                                    break;
                                }
                                let chunk = &buf[..n];
                                if chunk.windows(10).any(|w| w == b"old_policy")
                                    && !held_once.swap(true, Ordering::AcqRel)
                                {
                                    held.notify_one();
                                    release.notified().await;
                                }
                                if cw.write_all(chunk).await.is_err() {
                                    break;
                                }
                            }
                        };
                        let _ = tokio::join!(c2s, s2c);
                    });
                }
            }
        });

        let relay_pool = crate::db::build_pg_pool(relay_url.as_str(), 4).unwrap();
        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let store = Vm2RiskStore::new(StoreDatabase::Postgres(relay_pool), cache);

        let store_r1 = store.clone();
        let refresh1 = tokio::spawn(async move { store_r1.refresh_pool_client_policies().await });
        tokio::time::timeout(Duration::from_secs(5), held.notified())
            .await
            .expect("refresh1 did not receive old_policy from PG");

        admin
            .execute(
                "UPDATE scheduler_pools SET claude_client_policy = 'new_policy' WHERE id = 'p1'",
                &[],
            )
            .await
            .unwrap();

        let store_r2 = store.clone();
        let mut refresh2 =
            tokio::spawn(async move { store_r2.refresh_pool_client_policies().await });
        let r2_done = tokio::time::timeout(Duration::from_millis(200), &mut refresh2).await;

        release.notify_one();
        refresh1.await.unwrap().unwrap();
        match r2_done {
            Ok(res) => {
                res.unwrap().unwrap();
            }
            Err(_) => {
                refresh2.await.unwrap().unwrap();
            }
        }

        assert_eq!(
            store.pool_claude_client_policy("p1").as_deref(),
            Some("new_policy"),
            "stale concurrent refresh must not overwrite newer pool policy"
        );

        relay_task.abort();
        drop(admin);
        pg.cleanup().await;
    }
}
