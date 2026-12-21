//! One durable hold per logical request. The request-scoped auth handle is cloned
//! into both SSE paths and cancellation tails. Only the final owner may refund.
use super::{AuthStore, GatewayAuthStore, GatewayCache, StoreError};
use crate::PgPool;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

// A negative hint only. Lost invalidation can delay a retry by at most this TTL.
// Never grant a unit from Redis, including during failover or a circuit break.
const FULL_HINT_MS: u64 = 250;

pub(super) struct RequestHold {
    pub(super) op_id: String,
    key_id: String,
    pool: PgPool,
    cache: Arc<GatewayCache>,
    claimed: AtomicBool,
}

impl RequestHold {
    pub(super) fn claim(&self, key_id: &str, requests: u64) -> bool {
        self.key_id == key_id && requests == 1 && !self.claimed.swap(true, Ordering::AcqRel)
    }
}

pub(super) fn hint(cache: &GatewayCache, key: &str) -> String {
    cache.redis_key(&format!("quota:requests:full:{key}"))
}

async fn release(pool: &PgPool, key: &str, op: &str) -> Result<(), StoreError> {
    let db = pool.get().await.map_err(db_error)?;
    db.execute(
        "DELETE FROM request_quota_holds WHERE api_key_id=$1 AND op_id=$2",
        &[&key, &op],
    )
    .await
    .map_err(db_error)?;
    Ok(())
}

impl Drop for RequestHold {
    fn drop(&mut self) {
        if self.claimed.load(Ordering::Acquire) {
            // The billing queue now owns this op, including PG/Redis replay.
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            tracing::error!("request hold retained at runtime shutdown");
            return;
        };
        let (pool, cache, key, op) = (
            self.pool.clone(),
            self.cache.clone(),
            self.key_id.clone(),
            self.op_id.clone(),
        );
        rt.spawn(async move {
            for backoff in [0, 50, 250] {
                if backoff > 0 {
                    tokio::time::sleep(Duration::from_millis(backoff)).await;
                }
                if matches!(
                    tokio::time::timeout(Duration::from_secs(3), release(&pool, &key, &op)).await,
                    Ok(Ok(()))
                ) {
                    if let Some(mut conn) = cache.state_redis_connection() {
                        let _: Option<i64> = cache
                            .state_redis_op(async {
                                redis::cmd("DEL")
                                    .arg(hint(&cache, &key))
                                    .query_async(&mut conn)
                                    .await
                            })
                            .await;
                    }
                    return;
                }
            }
            tracing::error!(op_id = %op, "request hold release needs reconciliation");
        });
    }
}

fn db_error(err: impl std::fmt::Display) -> StoreError {
    StoreError::Database(format!("request quota reservation: {err}"))
}

impl GatewayAuthStore {
    pub(super) async fn reserve_request_quota_impl(
        &self,
        key_id: &str,
        request_id: &str,
        hint_clear: bool,
    ) -> Result<Option<Arc<dyn AuthStore>>, StoreError> {
        tracing::debug!(target: "gateway_dispatch::quota_start", %request_id);
        let marker = hint(&self.cache, key_id);
        // A positive hint could have expired during risk checks. Re-read it.
        // A missed update on a clear hint still reaches the same PG row lock.
        if !hint_clear && let Some(mut conn) = self.cache.state_redis_connection() {
            let full: Option<bool> = self
                .cache
                .state_redis_op(async {
                    redis::cmd("EXISTS")
                        .arg(&marker)
                        .query_async(&mut conn)
                        .await
                })
                .await;
            if full == Some(true) {
                return Ok(None);
            }
        }
        // Bound detached admission work by pool capacity. A cancelled pool wait
        // must never turn into a future admission.
        tracing::debug!(target: "gateway_dispatch::pg_start", %request_id);
        let db = self.db.pool().get().await.map_err(db_error)?;
        tracing::debug!(target: "gateway_dispatch::pg_connected", %request_id);
        let scoped = self.clone_handle();
        let key = key_id.to_owned();
        let request = request_id.to_owned();
        // If ingress disconnects during COMMIT, drop the detached result only
        // after PG has resolved the transaction. Release cannot overtake it.
        let result = tokio::spawn(scoped.reserve_pg(db, key, request, marker))
            .await
            .map_err(db_error)?;
        tracing::debug!(target: "gateway_dispatch::pg_end", %request_id);
        result
    }

    async fn reserve_pg(
        mut self,
        mut db: deadpool_postgres::Client,
        key: String,
        request: String,
        marker: String,
    ) -> Result<Option<Arc<dyn AuthStore>>, StoreError> {
        let op = format!("req:{}", uuid::Uuid::new_v4().simple());
        let tx = db.transaction().await.map_err(db_error)?;
        tx.batch_execute(
            "SET TRANSACTION ISOLATION LEVEL READ COMMITTED;
             SET LOCAL synchronous_commit=on;
             SET LOCAL lock_timeout='2s';
             SET LOCAL statement_timeout='3s'",
        )
        .await
        .map_err(db_error)?;
        // Separate READ COMMITTED snapshots are essential. A waiter in the
        // first statement cannot see holds just committed by its predecessor.
        let lock = tx
            .prepare_cached(
                "SELECT COALESCE(quota_requests,0), COALESCE(quota_requests_used,0),
                        COALESCE(k.status, 'active')
                 FROM api_keys k WHERE id=$1 AND deleted_at IS NULL
                   AND COALESCE(to_jsonb(k)->>'key_mode','standard')='standard' FOR UPDATE",
            )
            .await
            .map_err(db_error)?;
        let insert = tx
            .prepare_cached(
                "INSERT INTO request_quota_holds(op_id,api_key_id,request_id)
                 SELECT $1,$2,$3 WHERE $4::bigint <= 0 OR
                   (SELECT count(*) FROM request_quota_holds WHERE api_key_id=$2) < $5::bigint",
            )
            .await
            .map_err(db_error)?;
        tracing::debug!(target: "gateway_dispatch::pg_prepared", request_id = %request);
        let Some(row) = tx.query_opt(&lock, &[&key]).await.map_err(db_error)? else {
            return Ok(None);
        };
        tracing::debug!(target: "gateway_dispatch::pg_locked", request_id = %request);
        let limit: i64 = row.get(0);
        let used: i64 = row.get(1);
        let remaining = limit.saturating_sub(used);
        let admitted = row.get::<_, &str>(2) == "active"
            && tx
                .execute(&insert, &[&op, &key, &request, &limit, &remaining])
                .await
                .map_err(db_error)?
                == 1;
        if admitted {
            self.request_hold = Some(RequestHold {
                op_id: op,
                key_id: key,
                pool: self.db.pool().clone(),
                cache: self.cache.clone(),
                claimed: AtomicBool::new(false),
            });
        }
        tracing::debug!(target: "gateway_dispatch::pg_written", request_id = %request);
        tx.commit().await.map_err(db_error)?;
        drop(db);
        if admitted {
            return Ok(Some(Arc::new(self)));
        }
        if let Some(mut conn) = self.cache.state_redis_connection() {
            let _: Option<()> = self
                .cache
                .state_redis_op(async {
                    redis::cmd("SET")
                        .arg(&marker)
                        .arg(1)
                        .arg("PX")
                        .arg(FULL_HINT_MS)
                        .query_async(&mut conn)
                        .await
                })
                .await;
        }
        Ok(None)
    }
}
