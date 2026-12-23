//! One durable hold per logical request. The request-scoped auth handle is cloned
//! into both SSE paths and cancellation tails. Only the final owner may refund.
use super::{
    AccumulatedBillingDelta, GatewayAuthStore, GatewayCache, StoreError, current_time_ms, ms_to_iso,
};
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
    owner: String,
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

pub(super) async fn release(
    pool: &PgPool,
    key: &str,
    op: &str,
    owner: &str,
) -> Result<(), StoreError> {
    let db = pool.get().await.map_err(db_error)?;
    db.execute(
        "DELETE FROM request_quota_holds WHERE api_key_id=$1 AND op_id=$2 AND owner_id=$3 AND terminal_delta IS NULL",
        &[&key, &op, &owner],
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
        let (pool, cache, key, op, owner) = (
            self.pool.clone(),
            self.cache.clone(),
            self.key_id.clone(),
            self.op_id.clone(),
            self.owner.clone(),
        );
        rt.spawn(async move {
            for backoff in [0, 50, 250] {
                if backoff > 0 {
                    tokio::time::sleep(Duration::from_millis(backoff)).await;
                }
                if matches!(
                    tokio::time::timeout(Duration::from_secs(3), release(&pool, &key, &op, &owner))
                        .await,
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
    // Only the original caller, before it gives a handle to the scheduler,
    // may resolve a lost COMMIT response. Never re-issue INSERT or dispatch
    // on behalf of a different worker. The caller must release its old client.
    pub(super) async fn confirm_request_commit(
        &self,
        scheduler_id: Option<&str>,
    ) -> Result<deadpool_postgres::Client, StoreError> {
        let hold = self
            .request_hold
            .as_ref()
            .ok_or_else(|| db_error("missing operation"))?;
        tokio::time::timeout(Duration::from_secs(3), async {
            let db = self.db.pool().get().await.map_err(db_error)?;
            let confirmed = db
                .query_opt(
                    "SELECT 1 FROM request_quota_holds
                 WHERE op_id=$1 AND api_key_id=$2 AND owner_id=$3 AND terminal_delta IS NULL
                   AND (($4::text IS NULL AND prepare_until > clock_timestamp()
                         AND dispatch_intent_at IS NULL AND scheduler_request_id IS NULL)
                     OR ($4 IS NOT NULL AND scheduler_request_id=$4
                         AND dispatch_intent_at IS NOT NULL AND prepare_until IS NULL))",
                    &[&hold.op_id, &hold.key_id, &self.instance_id, &scheduler_id],
                )
                .await
                .map_err(db_error)?;
            if confirmed.is_none() {
                return Err(db_error("request commit could not be confirmed"));
            }
            Ok(db)
        })
        .await
        .map_err(|_| db_error("request commit confirmation timed out"))?
    }

    pub(super) async fn prepare_request(
        &self,
        key_id: &str,
        request_id: &str,
        hint_clear: bool,
    ) -> Result<Option<Self>, StoreError> {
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
    ) -> Result<Option<Self>, StoreError> {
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
                "INSERT INTO request_quota_holds(op_id,api_key_id,request_id,owner_id,prepare_until)
                 SELECT $1,$2,$3,$6,clock_timestamp()+interval '30 seconds' WHERE $4::bigint <= 0 OR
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
                .execute(
                    &insert,
                    &[&op, &key, &request, &limit, &remaining, &self.instance_id],
                )
                .await
                .map_err(db_error)?
                == 1;
        if admitted {
            self.request_hold = Some(RequestHold {
                op_id: op,
                owner: self.instance_id.clone(),
                key_id: key,
                pool: self.db.pool().clone(),
                cache: self.cache.clone(),
                claimed: AtomicBool::new(false),
            });
        }
        tracing::debug!(target: "gateway_dispatch::pg_written", request_id = %request);
        let committed = tx.commit().await;
        if let Err(err) = committed {
            if !admitted || err.as_db_error().is_some() {
                return Err(db_error(err));
            }
            drop(db);
            db = self.confirm_request_commit(None).await?;
            tracing::warn!(request_id = %request, "confirmed reservation after lost commit response");
        }
        tracing::debug!(target: "gateway_dispatch::pg_committed", request_id = %request);
        drop(db);
        if admitted {
            return Ok(Some(self));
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

    // No scheduler may see this handle until this compare-and-set commits.
    // The competing reaper can only win before that boundary.
    pub(super) async fn arm_request_impl(&self, scheduler_id: &str) -> Result<(), StoreError> {
        let hold = self
            .request_hold
            .as_ref()
            .ok_or_else(|| db_error("missing prepared hold"))?;
        let mut db = self.db.pool().get().await.map_err(db_error)?;
        let tx = db.transaction().await.map_err(db_error)?;
        tx.batch_execute("SET LOCAL synchronous_commit=on; SET LOCAL statement_timeout='3s'")
            .await
            .map_err(db_error)?;
        if tx
            .execute(
                "UPDATE request_quota_holds SET prepare_until=NULL,
                       dispatch_intent_at=clock_timestamp(), scheduler_request_id=$4
                       WHERE api_key_id=$1 AND op_id=$2 AND owner_id=$3
                         AND prepare_until > clock_timestamp() AND terminal_delta IS NULL",
                &[&hold.key_id, &hold.op_id, &self.instance_id, &scheduler_id],
            )
            .await
            .map_err(db_error)?
            != 1
        {
            return Err(db_error("expired or superseded request reservation"));
        }
        match tx.commit().await {
            Ok(()) => Ok(()),
            Err(err) if err.as_db_error().is_some() => Err(db_error(err)),
            Err(_) => {
                drop(db);
                drop(self.confirm_request_commit(Some(scheduler_id)).await?);
                tracing::warn!(op_id = %hold.op_id, "confirmed dispatch intent after lost commit response");
                Ok(())
            }
        }
    }

    // A second process can finish accounting, never resend the upstream request.
    // retry_at is a scheduling lease only. A late worker still has to consume
    // the exact same (key, op) in the idempotent billing transaction.
    pub(super) async fn recover_requests(&self) -> Result<usize, StoreError> {
        let db = self.db.pool().get().await.map_err(db_error)?;
        let rows = db
            .query(
                "WITH expired AS (
            SELECT op_id FROM request_quota_holds WHERE prepare_until <= statement_timestamp()
            ORDER BY prepare_until LIMIT 64 FOR UPDATE SKIP LOCKED
        ), reclaimed AS (
            DELETE FROM request_quota_holds USING expired e WHERE request_quota_holds.op_id=e.op_id
        ), due AS (
            SELECT op_id FROM request_quota_holds WHERE recover_after <= statement_timestamp()
            ORDER BY recover_after LIMIT 32 FOR UPDATE SKIP LOCKED
        ) UPDATE request_quota_holds h SET recover_after=clock_timestamp()+interval '15 seconds'
          FROM due WHERE h.op_id=due.op_id RETURNING h.op_id,h.api_key_id,h.terminal_delta",
                &[],
            )
            .await
            .map_err(db_error)?;
        drop(db);
        let mut applied = 0;
        let mut failed = false;
        for row in rows {
            let op: String = row.get(0);
            let key: String = row.get(1);
            let Ok(delta) = serde_json::from_str::<AccumulatedBillingDelta>(row.get(2)) else {
                tracing::error!(%op,"malformed terminal delta retained");
                failed = true;
                continue;
            };
            if delta.key_id != key || !op.starts_with("req:") {
                tracing::error!(%op,"terminal identity mismatch");
                failed = true;
                continue;
            }
            let ops = [(op, delta)];
            let now = current_time_ms();
            match self
                .commit_billing_ops_to_db(&ops, &ms_to_iso(now), true)
                .await
            {
                Ok(keys) => {
                    applied += keys.len();
                    self.apply_cache_and_retire_after_commit(&[key], &ops, now, true)
                        .await;
                }
                Err(err) => {
                    tracing::warn!(%err,"terminal settlement retained for retry");
                    failed = true;
                }
            }
        }
        if failed {
            return Err(db_error("incomplete request recovery"));
        }
        Ok(applied)
    }
}
