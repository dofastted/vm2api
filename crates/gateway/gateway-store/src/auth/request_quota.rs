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
use tokio::time::{Instant, timeout_at};

// A negative hint only. Lost invalidation can delay a retry by at most this TTL.
// Never grant a unit from Redis, including during failover or a circuit break.
const FULL_HINT_MS: u64 = 250;
/// No further charge starts after it, so that a round normally ends within the
/// lease of its rows. If one does not, a repeat still charges only once.
const RECOVERY_BUDGET: Duration = Duration::from_secs(5);

mod batch;
mod intent;
pub(super) use batch::Lane;
use batch::{Admission, Peer};
use intent::Checkout;

// One local writer per tracked key. Untracked keys still arbitrate in PG.
#[derive(Default)]
pub(super) struct ReservationLanes(
    parking_lot::Mutex<std::collections::HashMap<String, std::sync::Weak<Lane>>>,
    // Held by the only writer allowed to keep a contended client.
    Arc<tokio::sync::Mutex<()>>,
);

impl ReservationLanes {
    pub(super) fn resident_seat(&self) -> Arc<tokio::sync::Mutex<()>> {
        self.1.clone()
    }

    pub(super) fn lane(&self, key: &str) -> Option<Arc<Lane>> {
        let mut lanes = self.0.lock();
        if let Some(active) = lanes.get(key).and_then(std::sync::Weak::upgrade) {
            return Some(active);
        }
        if lanes.len() >= 256 {
            lanes.retain(|_, lane| lane.strong_count() != 0);
            if lanes.len() >= 256 {
                return None;
            }
        }
        let lane = Arc::new(Lane::new());
        lanes.insert(key.to_owned(), Arc::downgrade(&lane));
        Some(lane)
    }
}

/// What is known about the bill of one reserved request. Later states win.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum SettlementOutcome {
    #[default]
    Pending,
    /// The terminal evidence is durable. Any gateway can finish the charge.
    Journaled,
    /// The hold is missing or conflicts, and the ledger has no such charge.
    Unresolved,
    /// Charged now, or proven to be a repeat of an earlier charge.
    Applied,
}

impl SettlementOutcome {
    pub(super) fn is_final(self) -> bool {
        self > Self::Journaled
    }
}

pub(super) struct RequestHold {
    pub(super) op_id: String,
    owner: String,
    key_id: String,
    pool: PgPool,
    cache: Arc<GatewayCache>,
    settlements: Arc<super::billing::Settlements>,
    claimed: AtomicBool,
    pub(super) outcome: tokio::sync::watch::Sender<SettlementOutcome>,
}

impl RequestHold {
    pub(super) fn claim(&self, key_id: &str, requests: u64) -> bool {
        self.key_id == key_id && requests == 1 && !self.claimed.swap(true, Ordering::AcqRel)
    }

    pub(super) fn is_claimed(&self) -> bool {
        self.claimed.load(Ordering::Acquire)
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
    release_before(None, pool, key, op, owner).await
}

/// PG ends the refund this much earlier than its caller stops waiting for it.
const REFUND_REPLY_MARGIN: Duration = Duration::from_millis(500);

/// `exit` can only shorten the usual limits.
async fn release_before(
    exit: Option<Instant>,
    pool: &PgPool,
    key: &str,
    op: &str,
    owner: &str,
) -> Result<(), StoreError> {
    let limit = || {
        let usual = Instant::now() + crate::db::LOCKED_QUERY_TIMEOUT;
        exit.map_or(usual, |exit| usual.min(exit))
    };
    let mut db = timeout_at(limit(), pool.get())
        .await
        .map_err(db_error)?
        .map_err(db_error)?;
    let end = limit();
    let in_pg = end
        .saturating_duration_since(Instant::now())
        .saturating_sub(REFUND_REPLY_MARGIN)
        .as_millis();
    // Zero would switch the limit off.
    if in_pg == 0 {
        return Err(db_error("no time left for the refund"));
    }
    let in_pg = format!("SET LOCAL statement_timeout={in_pg}");
    let refund = async {
        let tx = db.transaction().await?;
        let params: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[&key, &op, &owner];
        let delete = tx.execute(
            "DELETE FROM request_quota_holds WHERE api_key_id=$1 AND op_id=$2 AND owner_id=$3 AND terminal_delta IS NULL",
            params,
        );
        tokio::try_join!(biased; tx.batch_execute(&in_pg), delete)?;
        tx.commit().await
    };
    let refunded = timeout_at(end, refund).await;
    let Ok(refunded) = refunded else {
        // PG no longer applies its own limit once COMMIT has begun.
        crate::db::abandon(db);
        return Err(db_error("refund timed out"));
    };
    refunded.map_err(db_error)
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
        let (pool, cache, settlements, key, op, owner) = (
            self.pool.clone(),
            self.cache.clone(),
            self.settlements.clone(),
            self.key_id.clone(),
            self.op_id.clone(),
            self.owner.clone(),
        );
        rt.spawn(async move {
            for backoff in [0, 50, 250] {
                if backoff > 0 {
                    tokio::time::sleep(Duration::from_millis(backoff)).await;
                }
                if release(&pool, &key, &op, &owner).await.is_ok() {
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
            tracing::error!(op_id = %op, "request hold release failed, the recovery repeats it");
            settlements.refunds.lock().push_back((key, op));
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
        let timed_out = || db_error("request commit confirmation timed out");
        let deadline = Instant::now() + Duration::from_secs(3);
        let db = timeout_at(deadline, self.db.pool().get())
            .await
            .map_err(|_| timed_out())?
            .map_err(db_error)?;
        // The caller leaves when its client disconnects.
        let db = crate::db::InUse::new(db);
        let confirmed = timeout_at(
            deadline,
            db.query_opt(
                "SELECT 1 FROM request_quota_holds
                 WHERE op_id=$1 AND api_key_id=$2 AND owner_id=$3 AND terminal_delta IS NULL
                   AND (($4::text IS NULL AND prepare_until > clock_timestamp()
                         AND dispatch_intent_at IS NULL AND scheduler_request_id IS NULL)
                     OR ($4 IS NOT NULL AND scheduler_request_id=$4
                         AND dispatch_intent_at IS NOT NULL AND prepare_until IS NULL))",
                &[&hold.op_id, &hold.key_id, &self.instance_id, &scheduler_id],
            ),
        )
        .await
        .map_err(|_| timed_out())?;
        let db = db.release();
        if confirmed.map_err(db_error)?.is_none() {
            return Err(db_error("request commit could not be confirmed"));
        }
        Ok(db)
    }

    #[cfg(test)]
    pub(super) async fn prepare_request(
        &self,
        key_id: &str,
        request_id: &str,
        hint_clear: bool,
    ) -> Result<Option<(Self, Checkout)>, StoreError> {
        self.prepare(key_id, request_id, hint_clear, None).await
    }

    pub(super) async fn prepare_dispatch(
        &self,
        key_id: &str,
        request_id: &str,
        hint_clear: bool,
        scheduler: &str,
    ) -> Result<Option<(Self, Checkout)>, StoreError> {
        let live = Arc::new(());
        let result = self
            .prepare(
                key_id,
                request_id,
                hint_clear,
                Some(intent::Registration {
                    scheduler: scheduler.to_owned(),
                    live: Arc::downgrade(&live),
                }),
            )
            .await;
        drop(live);
        result
    }

    async fn prepare(
        &self,
        key_id: &str,
        request_id: &str,
        hint_clear: bool,
        mut registration: Option<intent::Registration>,
    ) -> Result<Option<(Self, Checkout)>, StoreError> {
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
        let pool = self.db.pool();
        let mut timeouts = pool.timeouts();
        let queued_at = tokio::time::Instant::now();
        let deadline =
            queued_at + batch::LOCAL_WAIT.saturating_add(timeouts.wait.unwrap_or_default());
        let lane = self.reservation_lanes.lane(key_id);
        let turn = if let Some(lane) = &lane {
            match lane.enter(request_id, deadline, &mut registration).await? {
                Admission::Write(turn) => Some(turn),
                Admission::Joined(held) => {
                    if !matches!(held, Some((_, Checkout::Recorded(..)))) {
                        tracing::debug!(target: "gateway_dispatch::pg_end", %request_id);
                    }
                    let Some((hold, checkout)) = held else {
                        return Ok(None);
                    };
                    let mut scoped = self.clone_handle();
                    scoped.request_hold = Some(hold);
                    return Ok(Some((scoped, checkout)));
                }
            }
        } else {
            None
        };
        let queued = queued_at.elapsed();
        // Tokio can poll a ready semaphore even after its timeout. Recheck
        // the absolute budget before entering the pool, including that race.
        if let Some(wait) = timeouts.wait {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                tracing::debug!(target:"gateway_dispatch::quota_expired",%request_id,stage="before_pool");
                return Err(db_error("quota checkout budget expired"));
            }
            timeouts.wait = Some(remaining.min(wait));
        }
        tracing::debug!(target: "gateway_dispatch::pg_checkout", %request_id,
            lane_us = queued.as_micros() as u64, waiting = pool.status().waiting);
        let checkout = async {
            match (&lane, &turn) {
                (Some(lane), Some(permit)) => lane.checkout(pool, &timeouts, permit).await,
                _ => pool
                    .timeout_get(&timeouts)
                    .await
                    .map(|c| (c, false))
                    .map_err(db_error),
            }
        };
        let (db, donated) = if tracing::enabled!(target: "gateway_dispatch::pg_connected",tracing::Level::DEBUG)
        {
            let (result, wait, runnable, poll) = super::admission::measured(checkout).await;
            let db = result?;
            tracing::debug!(target: "gateway_dispatch::pg_connected", %request_id,
                wait_us=wait.as_micros() as u64, runnable_us=runnable.as_micros() as u64,
                poll_us=poll.as_micros() as u64);
            db
        } else {
            checkout.await?
        };
        if tokio::time::Instant::now() >= deadline {
            tracing::debug!(target:"gateway_dispatch::quota_expired",%request_id,stage="after_pool");
            return Err(db_error("quota checkout budget expired"));
        }
        let scoped = self.clone_handle();
        let key = key_id.to_owned();
        let request = request_id.to_owned();
        // If ingress disconnects during COMMIT, drop the detached result only
        // after PG has resolved the transaction. Release cannot overtake it.
        let result = tokio::spawn(async move {
            let mut next = None;
            let result = scoped
                .reserve_pg(
                    db,
                    key.clone(),
                    request,
                    marker.clone(),
                    turn,
                    lane.clone(),
                    donated,
                    registration,
                    &mut next,
                )
                .await;
            if let (Some((turn, db)), Some(lane), Ok(Some((store, _)))) = (next, lane, &result) {
                // First-batch receipts must not wait for the next COMMIT.
                // This task owns the original writer permit and pool client.
                let store = store.clone_handle();
                tokio::spawn(store.drain_reservations(key, marker, lane, turn, db, donated));
            }
            result
        })
        .await
        .map_err(db_error)?;
        if result.is_ok() && !matches!(result, Ok(Some((_, Checkout::Recorded(..))))) {
            tracing::debug!(target: "gateway_dispatch::pg_end", %request_id);
        }
        result
    }

    // Serve one key's backlog until it is empty, without scheduling a request
    // task between batches. Every batch keeps its own two durable commits and
    // every caller its own deadline. Any error ends the task: the permit wakes
    // the next caller, and an unproven client is never passed on.
    async fn drain_reservations(
        self,
        key: String,
        marker: String,
        lane: Arc<Lane>,
        mut turn: batch::Writer,
        mut db: deadpool_postgres::Client,
        mut donated: bool,
    ) {
        let pool = self.db.pool();
        let mut residency = batch::Residency::new(self.reservation_lanes.resident_seat());
        loop {
            let status = pool.status();
            let waiting = status.waiting;
            // Same-key settlement and readers use the other clients meanwhile.
            let resident = residency.keep(waiting, status.max_size);
            let reused = resident || lane.may_reuse(waiting, donated);
            let (mut wait, mut runnable, mut poll) = Default::default();
            if reused {
                donated |= waiting > 0;
            } else {
                residency.leave();
                // A donation is used once. Only a fresh client is offered to
                // same-key settlement or snapshot readers.
                if donated {
                    drop(db);
                } else {
                    lane.offer_intent(db);
                }
                // Never wait past the last live caller, and never queue for
                // callers which are all gone. Returning wakes the next head.
                let now = tokio::time::Instant::now();
                let Some(budget) = lane
                    .latest_live_deadline()
                    .map(|deadline| deadline.saturating_duration_since(now))
                    .filter(|left| !left.is_zero())
                else {
                    return;
                };
                let mut timeouts = pool.timeouts();
                timeouts.wait = timeouts.wait.map(|wait| wait.min(budget));
                let result;
                (result, wait, runnable, poll) =
                    super::admission::measured(lane.checkout(pool, &timeouts, &turn)).await;
                (db, donated) = match result {
                    Ok(client) => client,
                    Err(err) => {
                        tracing::debug!(target:"gateway_dispatch::quota_drain_stopped", %err);
                        return;
                    }
                };
            }
            let Some(peer) = lane.continuation(&turn) else {
                drop(turn);
                if !donated {
                    lane.offer_intent(db);
                }
                return;
            };
            let request_id = peer.request.clone();
            tracing::debug!(target:"gateway_dispatch::quota_continue", %request_id, reused, resident);
            tracing::debug!(target:"gateway_dispatch::pg_checkout", %request_id,
                lane_us=peer.queued.elapsed().as_micros() as u64, waiting);
            tracing::debug!(target:"gateway_dispatch::pg_connected", %request_id,
                wait_us=Duration::as_micros(&wait) as u64,
                runnable_us=Duration::as_micros(&runnable) as u64,
                poll_us=Duration::as_micros(&poll) as u64);
            let mut next = None;
            let result = self
                .clone_handle()
                .reserve_pg(
                    db,
                    key.clone(),
                    peer.request,
                    marker.clone(),
                    Some(turn),
                    Some(lane.clone()),
                    donated,
                    peer.registration,
                    &mut next,
                )
                .await;
            match result {
                Ok(Some((mut store, checkout))) => {
                    if let Some(hold) = store.request_hold.take() {
                        let _ = peer.reply.send(Some((hold, checkout)));
                    } else {
                        tracing::error!(%request_id, "continued quota reservation missing hold");
                    }
                }
                Ok(None) => {
                    let _ = peer.reply.send(None);
                }
                Err(err) => {
                    tracing::warn!(%request_id, "continued quota reservation failed: {err}");
                    return;
                }
            }
            let Some((writer, client)) = next else {
                return;
            };
            turn = writer;
            db = client;
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn reserve_pg(
        mut self,
        mut db: deadpool_postgres::Client,
        key: String,
        request: String,
        marker: String,
        turn: Option<batch::Writer>,
        lane: Option<Arc<Lane>>,
        donated: bool,
        registration: Option<intent::Registration>,
        next: &mut Option<(batch::Writer, deadpool_postgres::Client)>,
    ) -> Result<Option<(Self, Checkout)>, StoreError> {
        let tx = db.transaction().await.map_err(db_error)?;
        let setup = tx.batch_execute(
            "SET TRANSACTION ISOLATION LEVEL READ COMMITTED;
             SET LOCAL synchronous_commit=on;
             SET LOCAL lock_timeout='2s';
             SET LOCAL statement_timeout='3s'",
        );
        // Poll SET first, including on a cold statement cache. With cache
        // hits, both writes are submitted before the first server wakeup.
        let reserve = async {
            // Prepare ALL statements before submitting any query. A hit on
            // the insert statement cache must never overtake a cold lock query.
            let fence = tx.prepare_cached(
                "SELECT pg_advisory_xact_lock(hashtextextended('vm2api:request_budget:'||$1::text,0))",
            );
            // Bind key_mode to the outer default only on pre-042 schemas.
            // Keep the lock on the matching key without serializing its entire row.
            let lock = tx.prepare_cached(
                "SELECT 1 FROM (VALUES ('standard'::text)) AS legacy(key_mode)
                 WHERE EXISTS (
                     SELECT 1 FROM api_keys k WHERE k.id=$1 AND k.deleted_at IS NULL
                       AND COALESCE(key_mode,'standard')='standard' FOR KEY SHARE OF k
                 )",
            );
            // KEY SHARE fences limit changes and deletion until COMMIT, but not
            // settlement: it moves a unit from holds to used in one commit, so
            // this statement's single snapshot always sees the same sum.
            let insert = tx.prepare_cached(
            "INSERT INTO request_quota_holds(op_id,api_key_id,request_id,owner_id,prepare_until,hold_xid)
             SELECT r.op,k.id,r.req,$4,clock_timestamp()+interval '30 seconds',pg_current_xact_id()
               FROM api_keys k CROSS JOIN
                 unnest($1::text[], $3::text[]) WITH ORDINALITY AS r(op,req,ord)
              WHERE k.id=$2 AND k.deleted_at IS NULL
                AND COALESCE(k.status,'active')='active'
                AND (COALESCE(k.quota_requests,0)<=0 OR
                     r.ord + (SELECT count(*) FROM request_quota_holds WHERE api_key_id=$2)
                          <= k.quota_requests::numeric - COALESCE(k.quota_requests_used,0))",
        );
            let (fence, lock, insert) = tokio::try_join!(biased; fence, lock, insert)?;
            // Include arrivals during BEGIN and statement preparation. No delay,
            // and no waiting for peers after taking the key fence.
            let peers: Vec<Peer> = lane.as_ref().map_or_else(Vec::new, |l| l.take_waiters());
            let mut requests = vec![request.clone()];
            for peer in &peers {
                // Followers share the writer's checkout. Their wait up to this
                // point is lane wait, not an additional connection acquisition.
                tracing::debug!(target:"gateway_dispatch::pg_checkout", request_id = %peer.request);
                tracing::debug!(target:"gateway_dispatch::pg_connected", request_id = %peer.request);
                requests.push(peer.request.clone());
            }
            let ops: Vec<_> = requests
                .iter()
                .map(|_| format!("req:{}", uuid::Uuid::new_v4().simple()))
                .collect();
            tracing::debug!(target:"gateway_dispatch::quota_batch", request_id = %request, size = requests.len());
            for request_id in &requests {
                tracing::debug!(target: "gateway_dispatch::pg_prepared", %request_id);
            }
            // One connection, separate READ COMMITTED snapshots. Polling in this
            // order pipelines the count behind the fence without holding it across
            // a client wakeup. A single CTE would miss a waiting writer's new hold.
            // Fence before row: at most one KEY SHARE per key, so an administrator
            // waiting FOR UPDATE is not passed by overlapping reservations.
            let locked = async {
                let row = tx.query_opt(&lock, &[&key]).await?;
                for request_id in &requests {
                    tracing::debug!(target: "gateway_dispatch::pg_locked", %request_id);
                }
                Ok(row.is_some())
            };
            let params: &[&(dyn tokio_postgres::types::ToSql + Sync)] =
                &[&ops, &key, &requests, &self.instance_id];
            let fenced: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[&key];
            // Never await the fence alone: the INSERT would then be sent before
            // the row lock and take its snapshot without it.
            let (_, found, written) = tokio::try_join!(
                biased;
                tx.query_one(&fence, fenced),
                locked,
                tx.execute(&insert, params)
            )?;
            Ok((peers, requests, ops, found, written))
        };
        let (_, (peers, requests, ops, found, written)) =
            tokio::try_join!(biased; setup, reserve).map_err(db_error)?;
        if !found {
            // Even if a newly created key became visible to statement two,
            // the first statement did not lock it. Never commit that insert.
            tx.rollback().await.map_err(db_error)?;
            for peer in peers {
                let _ = peer.reply.send(None);
            }
            return Ok(None);
        }
        for request_id in &requests {
            tracing::debug!(target: "gateway_dispatch::pg_written", %request_id);
        }
        let committed = tx.commit().await;
        // Without a backlog the permit is released here, before the intent.
        // Exhausted quota or an unconfirmed COMMIT always ends the drain.
        let mut continuation = turn.filter(|_| {
            committed.is_ok()
                && written == requests.len() as u64
                && registration.is_some()
                && lane.as_ref().is_some_and(|l| l.has_waiters())
        });
        let handoff = lane.filter(|_| !donated && committed.is_ok());
        // Allocate per-request receipts only after PG has released the row.
        let mut holds: Vec<_> = ops
            .into_iter()
            .take(written as usize)
            .map(|op_id| RequestHold {
                op_id,
                owner: self.instance_id.clone(),
                key_id: key.clone(),
                pool: self.db.pool().clone(),
                cache: self.cache.clone(),
                settlements: self.settlements.clone(),
                claimed: AtomicBool::new(false),
                outcome: tokio::sync::watch::channel(SettlementOutcome::Pending).0,
            })
            .collect();
        let admitted = !holds.is_empty();
        if admitted {
            self.request_hold = Some(holds.remove(0));
        }
        if let Err(err) = committed {
            if !admitted || err.as_db_error().is_some() {
                return Err(db_error(err));
            }
            drop(db);
            // Verify every admitted sibling in the same read, with the
            // original owner and no dispatch intent. Never replay the batch.
            db = self.confirm_request_commit(None).await?;
            if !holds.is_empty() {
                let siblings: Vec<_> = holds.iter().map(|h| h.op_id.as_str()).collect();
                let check = tokio::time::timeout(
                    Duration::from_secs(3),
                    db.query_one(
                        "SELECT count(*) FROM request_quota_holds
                     WHERE op_id=ANY($1::text[]) AND api_key_id=$2 AND owner_id=$3
                     AND terminal_delta IS NULL AND prepare_until>clock_timestamp()
                     AND dispatch_intent_at IS NULL AND scheduler_request_id IS NULL",
                        &[&siblings, &key, &self.instance_id],
                    ),
                )
                .await;
                let Ok(check) = check else {
                    crate::db::abandon(db);
                    return Err(db_error("batch confirmation timed out"));
                };
                let check = check.map_err(db_error)?;
                if check.get::<_, i64>(0) != siblings.len() as i64 {
                    return Err(db_error("batch commit could not be confirmed"));
                }
            }
            tracing::warn!(request_id = %request, "confirmed reservation after lost commit response");
        }
        for request_id in &requests {
            tracing::debug!(target: "gateway_dispatch::pg_committed", %request_id);
        }
        // COMMIT is acknowledged or proven here. An intent for the same op must
        // start later on this process clock, whatever the wall clock does.
        for hold in self.request_hold.iter().chain(&holds) {
            tracing::debug!(target:"gateway_dispatch::hold_durable", op_id=%hold.op_id, mono_us=intent::mono_us());
        }
        let shared = !holds.is_empty();
        // A batch of one takes the same path. It must not wait for its caller
        // to be scheduled while it holds the client between both commits.
        if let (Some(leader), Some(reg)) = (&self.request_hold, &registration)
            && peers
                .iter()
                .take(holds.len())
                .all(|p| p.registration.is_some())
        {
            // No wake-up or second checkout between the two durable writes.
            // Match by reservation ordinal, never by external request ID.
            let mut batch = vec![(leader, reg)];
            batch.extend(
                holds
                    .iter()
                    .zip(&peers)
                    .filter_map(|(h, p)| p.registration.as_ref().map(|r| (h, r))),
            );
            for request_id in requests.iter().take(batch.len()) {
                tracing::debug!(target:"gateway_dispatch::pg_end", %request_id);
            }
            let (receipts, reusable) =
                intent::record(&mut db, &key, &self.instance_id, &batch).await?;
            tracing::debug!(target:"gateway_dispatch::intent_direct",request_id=%request,size=receipts.len(),reusable);
            if reusable {
                if let Some(turn) = continuation.take() {
                    *next = Some((turn, db));
                } else if let Some(lane) = handoff {
                    lane.offer_intent(db);
                }
            }
            let mut receipts = receipts.into_iter();
            let first = receipts
                .next()
                .ok_or_else(|| db_error("missing intent receipt"))?;
            let mut siblings = holds.into_iter().zip(receipts);
            for peer in peers {
                let _ = peer.reply.send(siblings.next());
            }
            return Ok(Some((self, first)));
        }
        let mut siblings = holds.into_iter();
        let checkout = if shared {
            Checkout::shared(db, request, &key, &self.instance_id, handoff)
        } else {
            Checkout::Single(db)
        };
        for peer in peers {
            // A closed receiver drops the unarmed hold and schedules its
            // owner-fenced refund. Never arm on behalf of a cancelled peer.
            let held = match (&checkout, siblings.next()) {
                (Checkout::Shared(group, _), Some(hold)) => {
                    Some((hold, Checkout::Shared(group.clone(), peer.request)))
                }
                _ => None,
            };
            let _ = peer.reply.send(held);
        }
        if admitted {
            // Return the checkout with the committed hold. The caller must still
            // be alive to arm it. Redis and scheduler waits never hold this client.
            return Ok(Some((self, checkout)));
        }
        drop(checkout);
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
    pub(super) async fn arm_request_impl(
        &self,
        checkout: impl Into<Checkout>,
        scheduler_id: &str,
    ) -> Result<(), StoreError> {
        let hold = self
            .request_hold
            .as_ref()
            .ok_or_else(|| db_error("missing prepared hold"))?;
        let db = match checkout.into() {
            Checkout::Recorded(id, outcome) => {
                if id != scheduler_id {
                    return Err(db_error("intent scheduler mismatch"));
                }
                return self.confirm_intent(outcome, scheduler_id).await;
            }
            Checkout::Single(db) => db,
            Checkout::Shared(group, request) => {
                if let Some(receipt) = group.join(hold, scheduler_id)? {
                    tracing::debug!(target:"gateway_dispatch::arm_shared",request_id=%request);
                    return self
                        .confirm_intent(receipt.await.map_err(db_error)?, scheduler_id)
                        .await;
                }
                // A late receiver missed the SQL snapshot. It must still arm its
                // own op under the original owner fence before dispatch.
                let start = std::time::Instant::now();
                let db = self.db.pool().get().await.map_err(db_error)?;
                tracing::debug!(target:"gateway_dispatch::arm_checkout",request_id=%request,wait_us=start.elapsed().as_micros() as u64);
                db
            }
        };
        let mut db = crate::db::InUse::new(db);
        let began = intent::mono_us();
        let committed = self.arm_on(&mut db, hold, scheduler_id).await;
        // Not reached when the client disconnects meanwhile.
        drop(db.release());
        if !committed? {
            drop(self.confirm_request_commit(Some(scheduler_id)).await?);
            tracing::warn!(op_id = %hold.op_id, "confirmed dispatch intent after lost commit response");
        }
        intent::log_durable(&hold.op_id, began);
        Ok(())
    }

    /// `false` when the answer to the COMMIT was lost.
    async fn arm_on(
        &self,
        db: &mut deadpool_postgres::Client,
        hold: &RequestHold,
        scheduler_id: &str,
    ) -> Result<bool, StoreError> {
        let tx = db.transaction().await.map_err(db_error)?;
        let setup =
            tx.batch_execute("SET LOCAL synchronous_commit=on; SET LOCAL statement_timeout='3s'");
        let update = async {
            let arm = tx
                .prepare_cached(
                    "UPDATE request_quota_holds SET prepare_until=NULL,
                       dispatch_intent_at=clock_timestamp(), scheduler_request_id=$4
                       WHERE api_key_id=$1 AND op_id=$2 AND owner_id=$3
                         AND prepare_until > clock_timestamp() AND terminal_delta IS NULL",
                )
                .await?;
            tx.execute(
                &arm,
                &[&hold.key_id, &hold.op_id, &self.instance_id, &scheduler_id],
            )
            .await
        };
        let (_, updated) = tokio::try_join!(biased; setup, update).map_err(db_error)?;
        if updated != 1 {
            return Err(db_error("expired or superseded request reservation"));
        }
        match tx.commit().await {
            Ok(()) => Ok(true),
            Err(err) if err.as_db_error().is_some() => Err(db_error(err)),
            Err(_) => Ok(false),
        }
    }

    async fn confirm_intent(
        &self,
        outcome: intent::Outcome,
        scheduler_id: &str,
    ) -> Result<(), StoreError> {
        match outcome {
            intent::Outcome::Armed => Ok(()),
            intent::Outcome::Uncertain => self
                .confirm_request_commit(Some(scheduler_id))
                .await
                .map(drop),
            intent::Outcome::Rejected => Err(db_error("expired or superseded request reservation")),
        }
    }

    // A second process can finish accounting, never resend the upstream request.
    // retry_at is a scheduling lease only. A late worker still has to consume
    // the exact same (key, op) in the idempotent billing transaction.
    //
    // Every step has its own limit and closes a connection which exceeds it.
    // Never cancel this from outside: that returns a busy one to the pool.
    pub(super) async fn recover_requests(&self) -> Result<usize, StoreError> {
        let rows = self.claim_due_requests().await?;
        let started = std::time::Instant::now();
        let mut applied = 0;
        let mut failed = false;
        for row in rows {
            // The rest is due again once its lease has expired.
            if started.elapsed() >= RECOVERY_BUDGET
                || self.settlements.stopping.load(Ordering::Acquire)
            {
                break;
            }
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
            // A split can still own this key long after the journal became
            // due. Leave the lease to expire rather than queue behind it.
            let mut keys = self.settlements.keys();
            if keys.claim(&key).is_err() {
                continue;
            }
            let ops = [(op, delta)];
            let now = current_time_ms();
            let mut checkout = None;
            let result = self
                .commit_part(
                    &ops,
                    &ms_to_iso(now),
                    super::billing::BillingCommit::Recovery,
                    &mut checkout,
                )
                .await;
            drop((checkout, keys));
            match result {
                Ok(committed) => {
                    applied += committed.keys.len();
                    self.apply_cache_and_retire_after_commit(&[key], &ops, now, true)
                        .await;
                }
                Err(err) => {
                    let err = StoreError::from(err);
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

    async fn claim_due_requests(&self) -> Result<Vec<tokio_postgres::Row>, StoreError> {
        let mut db = self.db.pool().get().await.map_err(db_error)?;
        let claim = async {
            let tx = db.transaction().await?;
            let limit = tx.batch_execute(crate::db::LIMIT_STATEMENT_SQL);
            let claim = tx.query(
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
            );
            let (_, rows) = tokio::try_join!(biased; limit, claim)?;
            tx.commit().await?;
            Ok::<_, tokio_postgres::Error>(rows)
        };
        let claimed = tokio::time::timeout(crate::db::LOCKED_QUERY_TIMEOUT, claim).await;
        let Ok(claimed) = claimed else {
            crate::db::abandon(db);
            return Err(db_error("recovery claim timed out"));
        };
        claimed.map_err(db_error)
    }

    /// Repeat refunds which failed while PG was away. An entry leaves the list
    /// only after its DELETE, which never touches a hold with a bill.
    /// Before an exit, until `exit`, there is no next round: each entry then
    /// gets one try, whatever happened to those before it.
    pub(super) async fn retry_refunds(&self, exit: Option<Instant>) {
        let end = exit.unwrap_or_else(|| Instant::now() + crate::db::LOCKED_QUERY_TIMEOUT);
        let mut tries = match exit {
            Some(_) => self.settlements.refunds.lock().len(),
            None => usize::MAX,
        };
        while tries > 0 && Instant::now() < end {
            tries -= 1;
            let next = self.settlements.refunds.lock().front().cloned();
            let Some(next) = next else { return };
            let (key, op) = &next;
            let released = release_before(exit, self.db.pool(), key, op, &self.instance_id).await;
            let mut refunds = self.settlements.refunds.lock();
            refunds.retain(|refund| *refund != next);
            if let Err(err) = released {
                tracing::warn!(%err, "request hold release failed again");
                // One blocked row must not stop the others in the next round.
                refunds.push_back(next);
                if exit.is_none() {
                    return;
                }
            }
        }
    }
}
