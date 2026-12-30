use super::lua::{
    accumulate_key_usage_script, ack_key_usage_script, claim_key_usage_script,
    encode_redis_op_payload, parse_redis_hash_ops, reclaim_key_usage_script,
};
use super::pg::{
    AppliedBillingBatch, BillingCheckout, CommitError, Committed, commit_billing_ops_pg,
    journal_billing_ops_pg, refresh_api_keys_pg_with_schema, valid_operation,
};
use super::quota::is_record_quota_capped;
use super::{
    APIKEY_AUTH_PREFIX, APIKEY_DOMAIN_PREFIX, AccumulatedBillingDelta, BILLING_DELTA_HASH_PREFIX,
    BILLING_DIRTY_SET_KEY, BILLING_INFLIGHT_PREFIX, BILLING_INFLIGHT_ZSET_KEY, BillingFlushReport,
    ClaimedBillingBatch, GatewayAuthStore, SettlementOutcome, WINDOW_1D_MS, WINDOW_5H_MS,
    WINDOW_7D_MS, current_time_ms, is_synthetic_auth_key_id, ms_to_iso, roll_spend_window,
    sort_billing_entries_by_key_id,
};
use crate::db::StoreDatabase;
use crate::error::StoreError;
use crate::models::{ApiKeyAuthRecord, BillingDelta};
use compact_str::CompactString;
use dashmap::DashMap;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

struct InFlightFlushGuard {
    counter: Arc<AtomicUsize>,
    notify: Arc<tokio::sync::Notify>,
}

impl InFlightFlushGuard {
    fn acquire(counter: &Arc<AtomicUsize>, notify: &Arc<tokio::sync::Notify>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self {
            counter: Arc::clone(counter),
            notify: Arc::clone(notify),
        }
    }
}

impl Drop for InFlightFlushGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
        self.notify.notify_waiters();
    }
}

struct LocalOpsRestoreGuard {
    queue: Arc<DashMap<String, BTreeMap<String, AccumulatedBillingDelta>>>,
    dirty_seq: Arc<AtomicU64>,
    ops: Option<Vec<(String, AccumulatedBillingDelta)>>,
}

impl LocalOpsRestoreGuard {
    fn arm(
        queue: &Arc<DashMap<String, BTreeMap<String, AccumulatedBillingDelta>>>,
        dirty_seq: &Arc<AtomicU64>,
        ops: Vec<(String, AccumulatedBillingDelta)>,
    ) -> Self {
        Self {
            queue: Arc::clone(queue),
            dirty_seq: Arc::clone(dirty_seq),
            ops: Some(ops),
        }
    }

    fn disarm(&mut self) {
        self.ops = None;
    }

    fn restore_only(&mut self, failed: &[(String, AccumulatedBillingDelta)]) {
        let failed: std::collections::HashSet<&str> =
            failed.iter().map(|(op, _)| op.as_str()).collect();
        if let Some(ops) = &mut self.ops {
            ops.retain(|(op, _)| failed.contains(op.as_str()));
        }
        self.restore_now();
    }

    fn restore_now(&mut self) {
        if let Some(ops) = self.ops.take() {
            restore_local_dirty_ops_to_map(&self.queue, &self.dirty_seq, &ops);
        }
    }
}

impl Drop for LocalOpsRestoreGuard {
    fn drop(&mut self) {
        self.restore_now();
    }
}

fn restore_local_dirty_ops_to_map(
    queue: &DashMap<String, BTreeMap<String, AccumulatedBillingDelta>>,
    dirty_seq: &AtomicU64,
    ops: &[(String, AccumulatedBillingDelta)],
) {
    if ops.is_empty() {
        return;
    }
    for (op_id, entry) in ops {
        if entry.is_empty() {
            continue;
        }
        queue
            .entry(entry.key_id.clone())
            .or_default()
            .insert(op_id.clone(), entry.clone());
    }
    dirty_seq.fetch_add(1, Ordering::AcqRel);
}

#[derive(Clone, Debug)]
pub(super) struct StagedOverlayOp {
    pub(super) delta: AccumulatedBillingDelta,
    pub(super) handed_off: bool,
    /// Only a request with a hold has one.
    outcome: Option<Receipt>,
    /// Charged or reported for review, only its cache refresh is left.
    settled: bool,
}

impl StagedOverlayOp {
    /// Counted in [`Settlements::backlog`].
    fn in_backlog(&self) -> bool {
        self.outcome.is_some() && !self.settled
    }
}

/// Most operations in one settlement transaction.
const MAX_BATCH_OPS: usize = 512;
/// From the start of one batch to the start of the next. An idle gateway never waits.
pub(super) const BATCH_GAP: Duration = Duration::from_millis(25);
/// Reserved requests which are finished but not settled. New ones are refused above it.
pub(super) const MAX_BACKLOG: usize = 16_384;
/// The same for one key, so that a key which PG keeps refusing stops only itself.
pub(super) const MAX_KEY_BACKLOG: usize = 2_048;
/// Attempts to find the operations which spoil one batch.
const MAX_SPLITS: usize = 64;
/// Equal errors in a row before an unusual one is blamed on an operation.
const EQUAL_ERRORS: usize = 3;
const SETTLE_TIMEOUT: Duration = Duration::from_secs(10);
/// Keys per cache refresh. Bounds how long one refresh holds the cache lock.
const REFRESH_KEYS: usize = 16;
/// Isolated keys retried by one background flush.
const ISOLATED_RETRIES: usize = 8;

type Receipt = tokio::sync::watch::Sender<SettlementOutcome>;
type BillingOps = Vec<(String, AccumulatedBillingDelta)>;
type OpsByKey = BTreeMap<String, BillingOps>;
/// Operations and the `(key_id, lease)` pairs they were claimed under.
type RedisClaim = (BillingOps, Vec<(String, String)>);
type Turn<'a> = tokio::sync::MutexGuard<'a, Option<tokio::time::Instant>>;

pub(super) enum BillingCommit {
    Local { strong: bool },
    Recovery,
}

/// A batch can outlive its turn while PG errors are isolated. Keep ownership
/// through every split and the restoration of failed operations. Unlike the
/// admission lanes, this covers every key, including overflow beyond 256.
pub(super) struct SettlementKeys<'a> {
    settlements: &'a Settlements,
    keys: Vec<String>,
    released: Arc<tokio::sync::Notify>,
}

impl SettlementKeys<'_> {
    pub(super) fn claim(&mut self, key: &str) -> Result<(), tokio::sync::futures::OwnedNotified> {
        let mut active = self.settlements.active.lock();
        if let Some(owner) = active.get(key) {
            // Subscribe under the same lock as removal, before a possible wakeup.
            return Err(owner.clone().notified_owned());
        }
        active.insert(key.to_owned(), self.released.clone());
        self.keys.push(key.to_owned());
        Ok(())
    }
}

impl Drop for SettlementKeys<'_> {
    fn drop(&mut self) {
        let mut active = self.settlements.active.lock();
        for key in &self.keys {
            active.remove(key);
        }
        drop(active);
        self.released.notify_waiters();
    }
}

/// Shared by every settlement path of one gateway process.
#[derive(Default)]
pub(super) struct Settlements {
    active: parking_lot::Mutex<HashMap<String, Arc<tokio::sync::Notify>>>,
    /// Start of the last batch. Its owner alone may take operations of other
    /// keys. Never wait for it while holding a PG client.
    pub(super) turn: tokio::sync::Mutex<Option<tokio::time::Instant>>,
    /// Keys which shared batches have yet to visit before starting over.
    pass: parking_lot::Mutex<Vec<String>>,
    /// Keys kept out of shared batches: failures so far and the next retry.
    pub(super) isolated: parking_lot::Mutex<HashMap<String, (u32, std::time::Instant)>>,
    refresh: parking_lot::Mutex<Refresh>,
    /// Reported for review. Their holds are the evidence, so a stop must not refund them.
    pub(super) for_review: parking_lot::Mutex<Vec<String>>,
    pub(super) backlog: AtomicUsize,
    refused: AtomicU64,
    refused_by_key: AtomicU64,
    /// `(key_id, op_id)` of holds which could not be released.
    pub(super) refunds: parking_lot::Mutex<std::collections::VecDeque<(String, String)>>,
    /// The flusher has stopped. A running recovery starts no further charge.
    pub(super) stopping: AtomicBool,
}

#[derive(Default)]
pub(super) struct Refresh {
    /// The pass under way. A key queued meanwhile waits for the next pass, or
    /// busy keys at the front would keep the others from ever being refreshed.
    pass: OpsByKey,
    pub(super) pending: OpsByKey,
    running: bool,
}

impl Refresh {
    pub(super) fn next_keys(&mut self) -> Option<(Vec<String>, BillingOps)> {
        if self.pass.is_empty() {
            self.pass = std::mem::take(&mut self.pending);
        }
        next_refresh(&mut self.pass)
    }
}

/// Where every operation of a claimed batch went. `done` left the queue: it is
/// charged, a repeat, or reported for review.
#[derive(Default)]
struct Settled {
    done: BillingOps,
    failed: BillingOps,
    error: Option<StoreError>,
}

impl Settled {
    fn has_failed(&self, key: &str) -> bool {
        self.failed.iter().any(|(_, delta)| delta.key_id == key)
    }
}

impl Settlements {
    pub(super) fn keys(&self) -> SettlementKeys<'_> {
        SettlementKeys {
            settlements: self,
            keys: Vec::new(),
            released: Arc::default(),
        }
    }

    fn is_isolated(&self, key: &str) -> bool {
        self.isolated.lock().contains_key(key)
    }

    fn isolate(&self, ops: &[(String, AccumulatedBillingDelta)]) {
        let now = std::time::Instant::now();
        let mut isolated = self.isolated.lock();
        for (_, delta) in ops {
            isolated.entry(delta.key_id.clone()).or_insert((0, now));
        }
    }

    fn postpone(&self, ops: &[(String, AccumulatedBillingDelta)]) {
        let now = std::time::Instant::now();
        let mut isolated = self.isolated.lock();
        let keys: std::collections::BTreeSet<_> = ops.iter().map(|(_, d)| &d.key_id).collect();
        for key in keys {
            let entry = isolated.entry(key.clone()).or_insert((0, now));
            entry.1 = now + Duration::from_millis(250_u64 << entry.0.min(6));
            entry.0 += 1;
        }
    }

    fn reinstate(&self, settled: &Settled) {
        let mut isolated = self.isolated.lock();
        if isolated.is_empty() {
            return;
        }
        for (_, delta) in &settled.done {
            if !settled.has_failed(&delta.key_id) {
                isolated.remove(&delta.key_id);
            }
        }
    }

    fn isolated_keys(&self, urgent: bool) -> Vec<String> {
        let now = std::time::Instant::now();
        let isolated = self.isolated.lock();
        isolated
            .iter()
            .filter(|(_, (_, retry_at))| urgent || *retry_at <= now)
            .map(|(key, _)| key.clone())
            .collect()
    }
}

async fn pace(last: &Option<tokio::time::Instant>) {
    let next = last.map(|started| started + BATCH_GAP);
    if let Some(next) = next.filter(|next| *next > tokio::time::Instant::now()) {
        tokio::time::sleep_until(next).await;
    }
}

/// An outcome never goes back, whichever writer reports last.
fn advance(receipt: &Receipt, outcome: SettlementOutcome) {
    receipt.send_if_modified(|current| {
        let newer = outcome > *current;
        if newer {
            *current = outcome;
        }
        newer
    });
}

/// Only a proven charge is a success.
fn outcome_result(outcome: SettlementOutcome, error: Option<StoreError>) -> Result<(), StoreError> {
    match outcome {
        SettlementOutcome::Applied => Ok(()),
        SettlementOutcome::Unresolved => Err(StoreError::Database(
            "request hold missing or in conflict, charge needs review".into(),
        )),
        SettlementOutcome::Pending | SettlementOutcome::Journaled => {
            Err(error.unwrap_or_else(|| StoreError::Database("request is not charged yet".into())))
        }
    }
}

fn ops_by_key(ops: Vec<(String, AccumulatedBillingDelta)>) -> OpsByKey {
    let mut by_key = OpsByKey::new();
    for (op, delta) in ops {
        by_key
            .entry(delta.key_id.clone())
            .or_default()
            .push((op, delta));
    }
    by_key
}

fn next_refresh(pending: &mut OpsByKey) -> Option<(Vec<String>, BillingOps)> {
    let mut keys = Vec::new();
    let mut ops = Vec::new();
    while keys.len() < REFRESH_KEYS
        && let Some((key, mut queued)) = pending.pop_first()
    {
        keys.push(key);
        ops.append(&mut queued);
    }
    (!keys.is_empty()).then_some((keys, ops))
}

impl GatewayAuthStore {
    fn next_billing_op_id(&self) -> String {
        let seq = self.next_op_seq.fetch_add(1, Ordering::Relaxed);
        format!("{}:{}:{}", self.instance_id, current_time_ms(), seq)
    }

    pub fn pending_local_dirty_count(&self) -> usize {
        self.local_dirty_queue.len()
    }

    /// Number of API keys with pending unflushed billing deltas in this process.
    pub fn pending_billing_count(&self) -> usize {
        self.local_dirty_queue.len().max(self.pending_overlay.len())
    }

    /// Finished requests which are not charged yet. Counts only requests with a hold.
    pub fn uncharged_request_count(&self) -> usize {
        self.settlements.backlog.load(Ordering::Acquire)
    }

    /// Bills held in memory, with or without a hold: not charged yet, or
    /// charged and waiting for their cache refresh.
    pub fn staged_bill_count(&self) -> usize {
        self.pending_overlay.iter().map(|ops| ops.len()).sum()
    }

    /// Spawn a background billing flusher task that exits cleanly when `shutdown` becomes `true`.
    pub fn spawn_billing_flusher_with_shutdown(
        self: &Arc<Self>,
        interval: Duration,
        batch_size: usize,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        let store = Arc::clone(self);
        store.settlements.stopping.store(false, Ordering::Release);
        let tick = interval.max(Duration::from_millis(50));
        let batch = batch_size.max(1);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + tick, tick);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut recovery = tokio::time::interval(Duration::from_secs(5));
            recovery.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut recovering: Option<tokio::task::JoinHandle<()>> = None;
            loop {
                tokio::select! {
                    _ = recovery.tick() => {
                        if *shutdown.borrow() { break; }
                        // A task of its own: a stuck connection must delay
                        // neither the charges below nor the exit.
                        if recovering.as_ref().is_none_or(|task| task.is_finished()) {
                            let store = Arc::clone(&store);
                            recovering = Some(tokio::spawn(async move {
                                if let Err(err) = store.recover_requests().await {
                                    tracing::warn!(%err,"request recovery failed");
                                }
                                store.retry_refunds(None).await;
                            }));
                        }
                    }
                    _ = ticker.tick() => {
                        if *shutdown.borrow() {
                            break;
                        }
                        if let Err(err) = store.flush_pending_billing(batch).await {
                            tracing::warn!(error = %err, "billing write-behind flush tick failed");
                        }
                    }
                    res = shutdown.changed() => {
                        if res.is_err() || *shutdown.borrow() {
                            break;
                        }
                    }
                }
            }
            // The recovery ends by itself after the charge it is busy with.
            store.settlements.stopping.store(true, Ordering::Release);
        })
    }

    pub(super) fn apply_accumulated_delta_to_record(
        mut rec: ApiKeyAuthRecord,
        acc: &AccumulatedBillingDelta,
        now_ms: u64,
    ) -> ApiKeyAuthRecord {
        let now_iso_str = acc
            .last_used_at
            .clone()
            .unwrap_or_else(|| ms_to_iso(now_ms));
        rec.quota_used += acc.cost_usd;
        rec.quota_requests_used = rec.effective_quota_requests_used() + acc.quota_requests_used;
        rec.window_5h = roll_spend_window(
            &rec.window_5h,
            WINDOW_5H_MS,
            acc.cost_usd,
            now_ms,
            &now_iso_str,
        );
        rec.window_1d = roll_spend_window(
            &rec.window_1d,
            WINDOW_1D_MS,
            acc.cost_usd,
            now_ms,
            &now_iso_str,
        );
        rec.window_7d = roll_spend_window(
            &rec.window_7d,
            WINDOW_7D_MS,
            acc.cost_usd,
            now_ms,
            &now_iso_str,
        );
        if rec.status == "active" {
            let usd_hit = rec
                .quota_limit
                .is_some_and(|limit| limit > 0.0 && rec.quota_used >= limit);
            let req_limit = rec.effective_quota_requests();
            let req_hit = req_limit > 0 && rec.quota_requests_used >= req_limit;
            if usd_hit || req_hit {
                rec.status = CompactString::const_new("quota_exhausted");
            }
        }
        rec
    }

    pub(super) fn apply_overlay_to_record(
        &self,
        rec: ApiKeyAuthRecord,
        now_ms: u64,
    ) -> ApiKeyAuthRecord {
        self.apply_overlay_excluding(rec, &std::collections::HashSet::new(), now_ms)
    }

    pub(super) fn apply_overlay_excluding(
        &self,
        rec: ApiKeyAuthRecord,
        excluded_ops: &std::collections::HashSet<&str>,
        now_ms: u64,
    ) -> ApiKeyAuthRecord {
        match self.pending_delta_excluding(rec.id.as_str(), excluded_ops) {
            Some(acc) => Self::apply_accumulated_delta_to_record(rec, &acc, now_ms),
            None => rec,
        }
    }

    pub(super) fn pending_delta_excluding(
        &self,
        key: &str,
        excluded_ops: &std::collections::HashSet<&str>,
    ) -> Option<AccumulatedBillingDelta> {
        let overlay_map = self.pending_overlay.get(key)?;
        let mut combined: Option<AccumulatedBillingDelta> = None;
        for (op_id, entry) in overlay_map.iter() {
            if excluded_ops.contains(op_id.as_str()) {
                continue;
            }
            match combined.as_mut() {
                Some(c) => c.merge_from(&entry.delta),
                None => combined = Some(entry.delta.clone()),
            }
        }
        combined
    }

    pub(super) fn has_handed_off_ops_for_hash(&self, hash: &str) -> bool {
        self.handed_off_keys
            .iter()
            .any(|e| e.value().as_deref().is_none_or(|h| h == hash))
    }

    #[cfg(test)]
    pub(super) async fn accumulate_dirty_usage_with_op(
        &self,
        op_id: &str,
        entry: &AccumulatedBillingDelta,
    ) {
        if entry.is_empty() {
            return;
        }
        if let Some(mut conn) = self.cache.state_redis_connection() {
            let hash_key = self
                .cache
                .redis_key(&format!("{}{}", BILLING_DELTA_HASH_PREFIX, entry.key_id));
            let dirty_key = self.cache.redis_key(BILLING_DIRTY_SET_KEY);
            let inflight_key = self
                .cache
                .redis_key(&format!("{}{}", BILLING_INFLIGHT_PREFIX, entry.key_id));
            let script = accumulate_key_usage_script();
            let op_payload = if op_id.is_empty() {
                String::new()
            } else {
                encode_redis_op_payload(entry)
            };
            let res: Option<i32> = self
                .cache
                .state_redis_op(async {
                    script
                        .key(&hash_key)
                        .key(&dirty_key)
                        .key(&inflight_key)
                        .arg(entry.requests.to_string())
                        .arg(entry.quota_requests_used.to_string())
                        .arg(entry.tokens_in.to_string())
                        .arg(entry.tokens_out.to_string())
                        .arg(entry.cache_read_tokens.to_string())
                        .arg(entry.cache_creation_tokens.to_string())
                        .arg(entry.cost_usd.to_string())
                        .arg(entry.last_used_at.as_deref().unwrap_or(""))
                        .arg(&entry.key_id)
                        .arg(op_id)
                        .arg(&op_payload)
                        .invoke_async(&mut conn)
                        .await
                })
                .await;
            if res.is_some() {
                self.dirty_seq.fetch_add(1, Ordering::AcqRel);
                return;
            }
        }
        self.accumulate_local_dirty_with_op(op_id, entry);
    }

    pub(super) fn accumulate_local_dirty_with_op(
        &self,
        op_id: &str,
        entry: &AccumulatedBillingDelta,
    ) {
        if entry.is_empty() {
            return;
        }
        let oid = if op_id.is_empty() {
            self.next_billing_op_id()
        } else {
            op_id.to_string()
        };
        self.local_dirty_queue
            .entry(entry.key_id.clone())
            .or_default()
            .insert(oid, entry.clone());
        self.dirty_seq.fetch_add(1, Ordering::AcqRel);
    }

    fn restore_local_dirty_ops(&self, ops: &[(String, AccumulatedBillingDelta)]) {
        restore_local_dirty_ops_to_map(&self.local_dirty_queue, &self.dirty_seq, ops);
    }

    async fn reclaim_redis_inflight_items(
        &self,
        items: &[(String, Option<String>)],
        now_ms: u64,
    ) -> usize {
        if items.is_empty() {
            return 0;
        }
        let Some(mut conn) = self.cache.state_redis_connection() else {
            return 0;
        };
        let dirty_key = self.cache.redis_key(BILLING_DIRTY_SET_KEY);
        let zset_key = self.cache.redis_key(BILLING_INFLIGHT_ZSET_KEY);
        let script = reclaim_key_usage_script();
        let mut reclaimed = 0usize;
        for (key_id, expected_gen) in items {
            if self.cache.is_state_redis_circuit_open() {
                break;
            }
            let delta_key = self
                .cache
                .redis_key(&format!("{}{}", BILLING_DELTA_HASH_PREFIX, key_id));
            let inflight_key = self
                .cache
                .redis_key(&format!("{}{}", BILLING_INFLIGHT_PREFIX, key_id));
            let expected_arg = expected_gen.as_deref().unwrap_or("");
            let now_arg = if expected_gen.is_some() {
                "0".to_string()
            } else {
                now_ms.to_string()
            };
            let res: Option<i32> = self
                .cache
                .state_redis_op(async {
                    script
                        .key(&delta_key)
                        .key(&inflight_key)
                        .key(&dirty_key)
                        .key(&zset_key)
                        .arg(key_id)
                        .arg(expected_arg)
                        .arg(&now_arg)
                        .invoke_async(&mut conn)
                        .await
                })
                .await;
            if let Some(v) = res {
                let mut guard = self.pending_recover_keys.lock();
                let should_clear = match (guard.get(key_id), expected_gen.as_ref()) {
                    (Some(Some(stored)), Some(used)) => stored == used,
                    (Some(_), None) => true,
                    (Some(None), Some(_)) => true,
                    (None, _) => false,
                };
                if should_clear {
                    guard.remove(key_id);
                }
                if v > 0 {
                    reclaimed += 1;
                }
            }
        }
        reclaimed
    }

    /// Claim up to `batch_size` dirty billing deltas using F05 lease-generation Redis Lua
    /// (`RECLAIM` expired 30s ZSET leases -> `SRANDMEMBER` -> `CLAIM` with `_lease_gen`) plus local fallback.
    /// Does NOT delete Redis `inflight` keys until the caller explicitly invokes
    /// [`ack_claimed_billing_entries`] after PG18 persistence succeeds (or [`reclaim_claimed_billing_entries`] on failure).
    pub async fn claim_dirty_billing_entries(&self, batch_size: usize) -> ClaimedBillingBatch {
        let (batch, _, _) = self.claim_dirty_billing_ops_internal(batch_size).await;
        batch
    }

    /// The Redis half. It needs no settlement turn, so a slow Redis cannot
    /// hold up anyone else's bill.
    async fn claim_redis_billing_ops(
        &self,
        limit: usize,
    ) -> (ClaimedBillingBatch, Vec<(String, AccumulatedBillingDelta)>) {
        let mut merged: BTreeMap<String, AccumulatedBillingDelta> = BTreeMap::new();
        let mut redis_claims: Vec<(String, String)> = Vec::new();
        let mut redis_ops: Vec<(String, AccumulatedBillingDelta)> = Vec::new();
        let mut reclaimed_count = 0usize;

        if let Some(mut conn) = self.cache.state_redis_connection() {
            let dirty_key = self.cache.redis_key(BILLING_DIRTY_SET_KEY);
            let zset_key = self.cache.redis_key(BILLING_INFLIGHT_ZSET_KEY);
            let now_ms = current_time_ms();

            // Step A: Reclaim pending recovery keys (with lease_gen) + lease-expired inflight keys.
            let mut to_reclaim: BTreeMap<String, Option<String>> = {
                let guard = self.pending_recover_keys.lock();
                guard.iter().map(|(k, g)| (k.clone(), g.clone())).collect()
            };
            let expired: Option<Vec<String>> = self
                .cache
                .state_redis_op(async {
                    redis::cmd("ZRANGEBYSCORE")
                        .arg(&zset_key)
                        .arg("-inf")
                        .arg(now_ms as f64)
                        .arg("LIMIT")
                        .arg(0)
                        .arg(limit as isize)
                        .query_async(&mut conn)
                        .await
                })
                .await;
            if let Some(list) = expired {
                for id in list {
                    if !id.is_empty() {
                        to_reclaim.entry(id).or_insert(None);
                    }
                }
            }
            if !to_reclaim.is_empty() && !self.cache.is_state_redis_circuit_open() {
                let items: Vec<(String, Option<String>)> = to_reclaim.into_iter().collect();
                reclaimed_count += self.reclaim_redis_inflight_items(&items, now_ms).await;
            }

            // Step B: Peek candidate dirty keyIds via SRANDMEMBER and move them to inflight under a unique `_lease_gen`.
            if !self.cache.is_state_redis_circuit_open() {
                let picked: Option<Vec<String>> = self
                    .cache
                    .state_redis_op(async {
                        redis::cmd("SRANDMEMBER")
                            .arg(&dirty_key)
                            .arg(limit as isize)
                            .query_async(&mut conn)
                            .await
                    })
                    .await;
                if let Some(key_ids) = picked {
                    if !key_ids.is_empty() {
                        let lease_until = now_ms + self.inflight_lease_ms;
                        let claim_script = claim_key_usage_script();
                        let mut seen = std::collections::HashSet::with_capacity(key_ids.len());
                        let mut failed_items: Vec<(String, Option<String>)> = Vec::new();
                        let mut empty_claims: Vec<(String, String)> = Vec::new();

                        for key_id in key_ids {
                            if !seen.insert(key_id.clone()) {
                                continue;
                            }
                            if self.cache.is_state_redis_circuit_open() {
                                break;
                            }
                            let lease_gen = uuid::Uuid::new_v4().simple().to_string();
                            let delta_key = self
                                .cache
                                .redis_key(&format!("{}{}", BILLING_DELTA_HASH_PREFIX, key_id));
                            let inflight_key = self
                                .cache
                                .redis_key(&format!("{}{}", BILLING_INFLIGHT_PREFIX, key_id));
                            let res: Option<Vec<String>> = self
                                .cache
                                .state_redis_op(async {
                                    claim_script
                                        .key(&delta_key)
                                        .key(&inflight_key)
                                        .key(&dirty_key)
                                        .key(&zset_key)
                                        .arg(&key_id)
                                        .arg(now_ms.to_string())
                                        .arg(lease_until.to_string())
                                        .arg(&lease_gen)
                                        .invoke_async(&mut conn)
                                        .await
                                })
                                .await;
                            match res {
                                Some(raw) => {
                                    if raw.is_empty() {
                                        continue;
                                    }
                                    if let Some((total, ops)) =
                                        parse_redis_hash_ops(&key_id, &lease_gen, &raw)
                                    {
                                        if !total.is_empty() {
                                            merged.insert(key_id.clone(), total);
                                            redis_claims.push((key_id, lease_gen));
                                            redis_ops.extend(ops);
                                        } else {
                                            empty_claims.push((key_id, lease_gen));
                                        }
                                    } else {
                                        empty_claims.push((key_id, lease_gen));
                                    }
                                }
                                None => {
                                    failed_items.push((key_id, Some(lease_gen)));
                                }
                            }
                        }

                        if !empty_claims.is_empty() && !self.cache.is_state_redis_circuit_open() {
                            let _ = self.ack_claimed_billing_entries(&empty_claims).await;
                        }

                        if !failed_items.is_empty() {
                            {
                                let mut guard = self.pending_recover_keys.lock();
                                for (id, gen_opt) in &failed_items {
                                    guard.insert(id.clone(), gen_opt.clone());
                                }
                            }
                            let _ = self
                                .reclaim_redis_inflight_items(&failed_items, now_ms)
                                .await;
                        }
                    }
                }
            }
        }

        let batch = ClaimedBillingBatch {
            entries: merged.into_values().collect(),
            redis_claims,
            local_entries: Vec::new(),
            reclaimed: reclaimed_count,
        };
        (batch, redis_ops)
    }

    pub(super) async fn claim_dirty_billing_ops_internal(
        &self,
        batch_size: usize,
    ) -> (
        ClaimedBillingBatch,
        Vec<(String, AccumulatedBillingDelta)>,
        Vec<(String, AccumulatedBillingDelta)>,
    ) {
        let limit = batch_size.clamp(1, 5_000);
        let (mut batch, redis_ops) = self.claim_redis_billing_ops(limit).await;
        let mut merged: BTreeMap<String, AccumulatedBillingDelta> = batch
            .entries
            .into_iter()
            .map(|entry| (entry.key_id.clone(), entry))
            .collect();
        let mut local_entries: Vec<AccumulatedBillingDelta> = Vec::new();
        let mut local_ops: Vec<(String, AccumulatedBillingDelta)> = Vec::new();

        // Step C: Drain locally buffered dirty entries (no-Redis mode or transient fallback).
        if !self.local_dirty_queue.is_empty() && merged.len() < limit {
            let candidate_keys: Vec<String> = self
                .local_dirty_queue
                .iter()
                .take(limit)
                .map(|e| e.key().clone())
                .collect();
            for key_id in candidate_keys {
                if merged.len() >= limit && !merged.contains_key(&key_id) {
                    break;
                }
                if let Some((_, op_map)) = self.local_dirty_queue.remove(&key_id) {
                    let mut summed: Option<AccumulatedBillingDelta> = None;
                    for (op_id, delta) in op_map {
                        if delta.is_empty() {
                            continue;
                        }
                        local_ops.push((op_id, delta.clone()));
                        match summed.as_mut() {
                            Some(s) => s.merge_from(&delta),
                            None => summed = Some(delta),
                        }
                    }
                    if let Some(delta) = summed {
                        local_entries.push(delta.clone());
                        merged
                            .entry(key_id)
                            .and_modify(|e| e.merge_from(&delta))
                            .or_insert(delta);
                    }
                }
            }
        }

        // BTreeMap guarantees deterministic key_id ascending order; also run explicit helper.
        batch.entries = merged.into_values().collect();
        sort_billing_entries_by_key_id(&mut batch.entries);
        batch.local_entries = local_entries;
        (batch, redis_ops, local_ops)
    }

    /// Post-commit ACK of claimed Redis `inflight` hashes guarded by `_lease_gen` (`ACK_KEY_USAGE_LUA`).
    /// Stale callers with an outdated `lease_gen` return `0` without deleting another worker's lease.
    pub async fn ack_claimed_billing_entries(&self, claims: &[(String, String)]) -> usize {
        if claims.is_empty() {
            return 0;
        }
        let Some(mut conn) = self.cache.state_redis_connection() else {
            tracing::warn!(
                claim_count = claims.len(),
                "state redis unavailable during post-commit billing ACK; leases will expire naturally"
            );
            return 0;
        };
        let zset_key = self.cache.redis_key(BILLING_INFLIGHT_ZSET_KEY);
        let ack_script = ack_key_usage_script();
        let mut acked = 0usize;
        for (key_id, lease_gen) in claims {
            if self.cache.is_state_redis_circuit_open() {
                tracing::warn!(
                    key_id = %key_id,
                    "state redis circuit open during post-commit billing ACK; lease left for expiry recovery"
                );
                break;
            }
            let inflight_key = self
                .cache
                .redis_key(&format!("{}{}", BILLING_INFLIGHT_PREFIX, key_id));
            let res: Option<i32> = self
                .cache
                .state_redis_op(async {
                    ack_script
                        .key(&inflight_key)
                        .key(&zset_key)
                        .arg(key_id)
                        .arg(lease_gen)
                        .invoke_async(&mut conn)
                        .await
                })
                .await;
            match res {
                Some(v) if v > 0 => acked += 1,
                Some(_) => {
                    tracing::debug!(
                        key_id = %key_id,
                        "post-commit billing ACK skipped due to superseded or missing lease generation"
                    );
                }
                None => {
                    tracing::warn!(
                        key_id = %key_id,
                        "post-commit billing ACK failed transiently against state redis"
                    );
                }
            }
        }
        acked
    }

    /// Reclaim unacknowledged Redis `inflight` deltas back into live `delta` + `dirty` on DB failure,
    /// guarded by `_lease_gen` (`RECLAIM_KEY_USAGE_LUA`). Queues `(key_id, Some(lease_gen))` for
    /// next-pass recovery if Redis itself is transiently unreachable.
    pub async fn reclaim_claimed_billing_entries(&self, claims: &[(String, String)]) -> usize {
        if claims.is_empty() {
            return 0;
        }
        {
            let mut guard = self.pending_recover_keys.lock();
            for (key_id, lease_gen) in claims {
                guard.insert(key_id.clone(), Some(lease_gen.clone()));
            }
        }
        let items: Vec<(String, Option<String>)> = claims
            .iter()
            .map(|(k, g)| (k.clone(), Some(g.clone())))
            .collect();
        self.reclaim_redis_inflight_items(&items, 0).await
    }

    /// Finished work is never dropped, so a full backlog refuses new requests:
    /// those of one key, or of all keys.
    pub(super) fn admit(&self, key_id: &str) -> Result<(), StoreError> {
        let of_key = self.pending_overlay.get(key_id).map_or(0, |ops| {
            if ops.len() < MAX_KEY_BACKLOG {
                return 0;
            }
            ops.values().filter(|op| op.in_backlog()).count()
        });
        let backlog = self.settlements.backlog.load(Ordering::Acquire);
        let (scope, refused) = if of_key >= MAX_KEY_BACKLOG {
            ("key", &self.settlements.refused_by_key)
        } else if backlog >= MAX_BACKLOG {
            ("gateway", &self.settlements.refused)
        } else {
            return Ok(());
        };
        let refused = refused.fetch_add(1, Ordering::Relaxed) + 1;
        if refused % 1000 == 1 {
            tracing::error!(
                scope,
                key_id,
                of_key,
                backlog,
                refused,
                "settlement backlog full, refusing requests"
            );
        }
        Err(StoreError::Database("settlement backlog full".into()))
    }

    /// Charged operations, and those reported for review, only wait for their
    /// cache refresh. A slow refresh must not refuse new requests.
    fn leave_backlog(&self, ops: &[(String, AccumulatedBillingDelta)]) {
        let mut settled = 0;
        for (op_id, delta) in ops {
            if let Some(mut map) = self.pending_overlay.get_mut(&delta.key_id)
                && let Some(op) = map.get_mut(op_id)
            {
                settled += usize::from(op.in_backlog());
                op.settled = true;
            }
        }
        self.settlements
            .backlog
            .fetch_sub(settled, Ordering::AcqRel);
    }

    pub(super) fn retire_local_overlay_ops_locked(
        &self,
        ops: &[(String, AccumulatedBillingDelta)],
    ) {
        if ops.is_empty() {
            return;
        }
        let mut by_key: HashMap<&str, Vec<&str>> = HashMap::new();
        for (op_id, delta) in ops {
            by_key
                .entry(delta.key_id.as_str())
                .or_default()
                .push(op_id.as_str());
        }
        self.overlay_retire_seq.fetch_add(1, Ordering::AcqRel);
        for (key_id, op_ids) in by_key {
            let mut has_remaining_handed_off = false;
            let mut settled = 0;
            self.pending_overlay.remove_if_mut(key_id, |_, map| {
                for op_id in &op_ids {
                    let removed = map.remove(*op_id);
                    settled += usize::from(removed.is_some_and(|op| op.in_backlog()));
                }
                has_remaining_handed_off = map.values().any(|entry| entry.handed_off);
                map.is_empty()
            });
            self.settlements
                .backlog
                .fetch_sub(settled, Ordering::AcqRel);
            if !has_remaining_handed_off {
                self.handed_off_keys.remove(key_id);
            }
        }
        self.overlay_retire_seq.fetch_add(1, Ordering::AcqRel);
        self.auth_read_seq.fetch_add(1, Ordering::AcqRel);
    }

    pub(super) async fn retire_local_overlay_ops(&self, ops: &[(String, AccumulatedBillingDelta)]) {
        if ops.is_empty() {
            return;
        }
        let _w = self.quota_consistency_lock.write().await;
        self.retire_local_overlay_ops_locked(ops);
    }

    /// Mark staged overlay operations as in-flight before PG commit or Redis handoff so any
    /// concurrent `authenticate_api_key` enters MVCC reconciliation and never double-counts them.
    pub(super) fn mark_ops_in_flight_for_commit(&self, ops: &[(String, AccumulatedBillingDelta)]) {
        if ops.is_empty() {
            return;
        }
        let mut marked_any = false;
        for (op_id, acc) in ops {
            if op_id.is_empty() || acc.key_id.is_empty() {
                continue;
            }
            if let Some(mut map) = self.pending_overlay.get_mut(&acc.key_id) {
                if let Some(op_entry) = map.get_mut(op_id) {
                    op_entry.handed_off = true;
                    let key_hash = self
                        .key_snapshots
                        .get(acc.key_id.as_str())
                        .map(|r| r.key_hash.to_string())
                        .filter(|h| !h.is_empty());
                    self.handed_off_keys
                        .entry(acc.key_id.clone())
                        .and_modify(|v| {
                            if v.is_none() {
                                *v = key_hash.clone();
                            }
                        })
                        .or_insert(key_hash);
                    marked_any = true;
                }
            }
        }
        if marked_any {
            self.auth_read_seq.fetch_add(1, Ordering::AcqRel);
        }
    }

    pub(super) async fn claim_single_key_ops_from_redis(
        &self,
        key_id: &str,
        now_ms: u64,
    ) -> Option<(Vec<(String, AccumulatedBillingDelta)>, String)> {
        let mut conn = self.cache.state_redis_connection()?;
        if self.cache.is_state_redis_circuit_open() {
            return None;
        }
        let dirty_key = self.cache.redis_key(BILLING_DIRTY_SET_KEY);
        let zset_key = self.cache.redis_key(BILLING_INFLIGHT_ZSET_KEY);
        let delta_key = self
            .cache
            .redis_key(&format!("{}{}", BILLING_DELTA_HASH_PREFIX, key_id));
        let inflight_key = self
            .cache
            .redis_key(&format!("{}{}", BILLING_INFLIGHT_PREFIX, key_id));
        let lease_until = now_ms + self.inflight_lease_ms;
        let lease_gen = uuid::Uuid::new_v4().simple().to_string();
        let claim_script = claim_key_usage_script();
        let res: Option<Vec<String>> = self
            .cache
            .state_redis_op(async {
                claim_script
                    .key(&delta_key)
                    .key(&inflight_key)
                    .key(&dirty_key)
                    .key(&zset_key)
                    .arg(key_id)
                    .arg(now_ms.to_string())
                    .arg(lease_until.to_string())
                    .arg(&lease_gen)
                    .invoke_async(&mut conn)
                    .await
            })
            .await;
        match res {
            Some(raw) => {
                if raw.is_empty() {
                    return None;
                }
                if let Some((total, ops)) = parse_redis_hash_ops(key_id, &lease_gen, &raw) {
                    if !total.is_empty() && !ops.is_empty() {
                        return Some((ops, lease_gen));
                    }
                }
                let _ = self
                    .ack_claimed_billing_entries(&[(key_id.to_string(), lease_gen)])
                    .await;
                None
            }
            None => {
                {
                    let mut guard = self.pending_recover_keys.lock();
                    guard.insert(key_id.to_string(), Some(lease_gen.clone()));
                }
                let _ = self
                    .reclaim_redis_inflight_items(&[(key_id.to_string(), Some(lease_gen))], now_ms)
                    .await;
                None
            }
        }
    }

    #[cfg(test)]
    pub(super) async fn commit_billing_ops_to_db(
        &self,
        ops: &[(String, AccumulatedBillingDelta)],
        now_iso_str: &str,
        strong_commit: bool,
    ) -> Result<Vec<String>, StoreError> {
        let mut checkout = BillingCheckout::get(self.db.pool(), None).await?;
        let committed = self
            .commit_billing_with_checkout(
                ops,
                now_iso_str,
                BillingCommit::Local {
                    strong: strong_commit,
                },
                &mut checkout,
            )
            .await?;
        Ok(committed.keys)
    }

    async fn commit_billing_with_checkout(
        &self,
        ops: &[(String, AccumulatedBillingDelta)],
        now_iso_str: &str,
        mode: BillingCommit,
        checkout: &mut BillingCheckout,
    ) -> Result<Committed, CommitError> {
        if ops.is_empty() {
            return Ok(Committed::default());
        }
        // Snapshot exact local waiters before PG. Pubsub can retire the
        // overlay before the committing task gets scheduled again.
        let receipts = self.receipts(ops);
        let strong_commit = match mode {
            BillingCommit::Local { strong } => {
                let journaled = journal_billing_ops_pg(ops, checkout).await?;
                for (op, receipt) in &receipts {
                    if journaled.contains(op) {
                        advance(receipt, SettlementOutcome::Journaled);
                    }
                }
                strong
            }
            // Recovery reads the already committed terminal evidence. Accounting
            // still consumes and validates the exact hold under its row lock.
            BillingCommit::Recovery => true,
        };
        let committed = commit_billing_ops_pg(
            self.db.pool(),
            ops,
            now_iso_str,
            strong_commit,
            &self.billing_ops_table_ready,
            Some(checkout),
        )
        .await?;
        self.leave_backlog(ops);
        // Reserved operations always use synchronous_commit, including
        // background flushes. No final outcome on rollback or unknown COMMIT.
        for (op, receipt) in &receipts {
            if !committed.unresolved.contains(op) {
                advance(receipt, SettlementOutcome::Applied);
            }
        }
        self.report_unresolved(&committed.unresolved, &receipts);
        Ok(committed)
    }

    fn receipts(&self, ops: &[(String, AccumulatedBillingDelta)]) -> Vec<(String, Receipt)> {
        ops.iter()
            .filter_map(|(op, d)| {
                let receipt = self
                    .pending_overlay
                    .get(&d.key_id)?
                    .get(op)?
                    .outcome
                    .clone()?;
                Some((op.clone(), receipt))
            })
            .collect()
    }

    fn report_unresolved(&self, ops: &[String], receipts: &[(String, Receipt)]) {
        if ops.is_empty() {
            return;
        }
        self.settlements
            .for_review
            .lock()
            .extend(ops.iter().filter(|op| op.starts_with("req:")).cloned());
        for (op, receipt) in receipts {
            if ops.contains(op) {
                advance(receipt, SettlementOutcome::Unresolved);
            }
        }
        tracing::error!(
            count = ops.len(),
            ?ops,
            "billing operations need review, not charged by this batch"
        );
    }

    async fn refresh_api_keys_by_ids(&self, key_ids: &[String]) -> AppliedBillingBatch {
        if key_ids.is_empty() {
            return AppliedBillingBatch {
                refreshed: Vec::new(),
                refresh_failed_ids: Vec::new(),
            };
        }
        match &self.db {
            StoreDatabase::Postgres(pool) => {
                refresh_api_keys_pg_with_schema(pool, key_ids, Some(&self.key_read_full_schema))
                    .await
            }
        }
    }

    pub(super) async fn apply_cache_and_retire_after_commit(
        &self,
        committed_key_ids: &[String],
        committed_ops: &[(String, AccumulatedBillingDelta)],
        now_ms: u64,
        _invalidate_all_committed: bool,
    ) -> AppliedBillingBatch {
        self.apply_after_commit(committed_key_ids, committed_ops, now_ms, None)
            .await
    }

    pub(super) async fn apply_after_commit(
        &self,
        committed_key_ids: &[String],
        committed_ops: &[(String, AccumulatedBillingDelta)],
        now_ms: u64,
        mut checkout: Option<BillingCheckout>,
    ) -> AppliedBillingBatch {
        // The lock owner may itself need the pool. Never wait for it while
        // holding a client, or enough settlements could starve that owner.
        let _cache_guard = match self.post_commit_cache_lock.try_lock() {
            Ok(guard) => guard,
            Err(_) => {
                if let Some(checkout) = checkout.take() {
                    checkout.release();
                }
                self.post_commit_cache_lock.lock().await
            }
        };
        // Bump read sequence BEFORE touching L1/L2 so any concurrent `authenticate_api_key`
        // straddling commit->cache->retire discards stale baselines and never backfills L1/L2.
        self.auth_read_seq.fetch_add(1, Ordering::AcqRel);

        // The read stays under the lock: an older row must never overwrite a
        // newer snapshot. The client is handed on before any Redis round trip.
        let applied = match checkout {
            Some(checkout) => {
                checkout
                    .refresh_with_schema(
                        self.db.pool(),
                        committed_key_ids,
                        Some(&self.key_read_full_schema),
                    )
                    .await
            }
            None => self.refresh_api_keys_by_ids(committed_key_ids).await,
        };
        let mut invalidated_cache_keys = Vec::new();
        let mut bypass_l2_keys = Vec::new();
        let mut need_prefix_fallback = false;
        let mut refreshed_ids = std::collections::HashSet::with_capacity(applied.refreshed.len());

        for row in &applied.refreshed {
            refreshed_ids.insert(row.id.as_str());
            if row.key_hash.is_empty() {
                need_prefix_fallback = true;
                continue;
            }
            if self.handed_off_keys.contains_key(row.id.as_str()) {
                self.handed_off_keys
                    .insert(row.id.to_string(), Some(row.key_hash.to_string()));
            }
            let cache_key = format!("{}{}", APIKEY_AUTH_PREFIX, row.key_hash);
            // Always invalidate L1 and L2 on commit (never overwrite cache with potentially older baseline).
            let l2_ok = self
                .cache
                .invalidate_key_checked(&cache_key, &[APIKEY_DOMAIN_PREFIX, APIKEY_AUTH_PREFIX])
                .await;
            self.cache.delete_l1(&cache_key);
            if !l2_ok {
                self.mark_l2_stale(row.key_hash.as_str());
                bypass_l2_keys.push(cache_key.clone());
            }
            invalidated_cache_keys.push(cache_key);
        }

        // Also handle committed key IDs whose post-commit refresh failed (or returned no row).
        for failed_id in &applied.refresh_failed_ids {
            if let Some(hash) = self
                .key_snapshots
                .get(failed_id.as_str())
                .map(|r| r.key_hash.to_string())
                .filter(|h| !h.is_empty())
            {
                let cache_key = format!("{}{}", APIKEY_AUTH_PREFIX, hash);
                let l2_ok = self
                    .cache
                    .invalidate_key_checked(&cache_key, &[APIKEY_DOMAIN_PREFIX, APIKEY_AUTH_PREFIX])
                    .await;
                self.cache.delete_l1(&cache_key);
                if !l2_ok {
                    self.mark_l2_stale(&hash);
                    bypass_l2_keys.push(cache_key.clone());
                }
                invalidated_cache_keys.push(cache_key);
            } else {
                need_prefix_fallback = true;
            }
        }
        // Also cover any requested key_id missing from both refreshed and failed lists.
        for key_id in committed_key_ids {
            if !refreshed_ids.contains(key_id.as_str())
                && !applied.refresh_failed_ids.contains(key_id)
            {
                if let Some(hash) = self
                    .key_snapshots
                    .get(key_id.as_str())
                    .map(|r| r.key_hash.to_string())
                    .filter(|h| !h.is_empty())
                {
                    let cache_key = format!("{}{}", APIKEY_AUTH_PREFIX, hash);
                    let l2_ok = self
                        .cache
                        .invalidate_key_checked(
                            &cache_key,
                            &[APIKEY_DOMAIN_PREFIX, APIKEY_AUTH_PREFIX],
                        )
                        .await;
                    self.cache.delete_l1(&cache_key);
                    if !l2_ok {
                        self.mark_l2_stale(&hash);
                        bypass_l2_keys.push(cache_key.clone());
                    }
                    invalidated_cache_keys.push(cache_key);
                } else {
                    need_prefix_fallback = true;
                }
            }
        }

        let mut bypass_all_l2 = false;
        let mut publish_prefixes = vec![
            APIKEY_DOMAIN_PREFIX.to_string(),
            APIKEY_AUTH_PREFIX.to_string(),
        ];
        if need_prefix_fallback {
            let (_removed, l2_ok) = self
                .cache
                .invalidate_prefixes_async_checked(
                    &[APIKEY_AUTH_PREFIX.to_string()],
                    Some("billing_refresh_fallback"),
                )
                .await;
            if !l2_ok {
                self.mark_all_l2_stale();
                bypass_all_l2 = true;
            }
        } else if invalidated_cache_keys.is_empty() && !committed_ops.is_empty() {
            publish_prefixes.clear();
        }

        let committed_billing_ops: Vec<(String, String)> = committed_ops
            .iter()
            .filter(|(op_id, d)| !op_id.is_empty() && !d.key_id.is_empty())
            .map(|(op_id, d)| (d.key_id.clone(), op_id.clone()))
            .collect();

        if need_prefix_fallback
            || !invalidated_cache_keys.is_empty()
            || bypass_all_l2
            || !bypass_l2_keys.is_empty()
            || !committed_billing_ops.is_empty()
        {
            self.cache
                .publish_invalidation_payload(
                    &invalidated_cache_keys,
                    &publish_prefixes,
                    &bypass_l2_keys,
                    bypass_all_l2,
                    &committed_billing_ops,
                    Some(&self.db),
                )
                .await;
        }

        // Step 2 (AFTER L1/L2 invalidation): retire committed op_ids under seqlock.
        self.retire_local_overlay_ops(committed_ops).await;

        // Step 3: refresh local snapshots with remaining un-retired overlay ops.
        for failed_id in &applied.refresh_failed_ids {
            self.key_snapshots.remove(failed_id.as_str());
        }
        for row in &applied.refreshed {
            let merged = self.apply_overlay_to_record(row.clone(), now_ms);
            self.key_snapshots.insert(merged.id.to_string(), merged);
        }
        applied
    }

    /// Settle one batch: up to `batch_size` keys from Redis, then local operations up to
    /// [`MAX_BATCH_OPS`]. Runs in an uncancellable background task, so caller timeouts/aborts
    /// never lose claimed local deltas. [`Self::drain_billing_with_timeout`] repeats it until empty.
    pub async fn flush_pending_billing(
        &self,
        batch_size: usize,
    ) -> Result<BillingFlushReport, StoreError> {
        self.flush_detached(batch_size, false).await
    }

    async fn flush_detached(
        &self,
        batch_size: usize,
        urgent: bool,
    ) -> Result<BillingFlushReport, StoreError> {
        let store = self.clone_handle();
        let jh =
            tokio::spawn(
                async move { store.flush_pending_billing_inner(batch_size, urgent).await },
            );
        jh.await
            .map_err(|e| StoreError::Database(format!("billing flush task failed: {e}")))?
    }

    async fn flush_pending_billing_inner(
        &self,
        batch_size: usize,
        urgent: bool,
    ) -> Result<BillingFlushReport, StoreError> {
        let _inflight_guard =
            InFlightFlushGuard::acquire(&self.in_flight_flushes, &self.flush_notify);
        let (batch, redis_ops) = self
            .claim_redis_billing_ops(batch_size.clamp(1, 5_000))
            .await;
        let mut flushed = std::collections::BTreeSet::new();
        let mut error = None;
        if !redis_ops.is_empty() || !self.local_dirty_queue.is_empty() {
            let turn = self.settlements.turn.lock().await;
            pace(&turn).await;
            let room = MAX_BATCH_OPS.saturating_sub(redis_ops.len());
            let mut keys = self.settlements.keys();
            let locals = self.take_local_ops(None, None, true, room, &mut keys);
            if !redis_ops.is_empty() || !locals.is_empty() {
                let settled = self
                    .settle_claimed(
                        (redis_ops, batch.redis_claims),
                        locals,
                        false,
                        current_time_ms(),
                        Some(turn),
                        &mut None,
                    )
                    .await;
                drop(keys);
                self.finish_flush(settled, urgent, &mut flushed, &mut error)
                    .await;
            }
        }
        // Keys which spoiled a batch are retried on their own, without a turn.
        let mut retries = if urgent { usize::MAX } else { ISOLATED_RETRIES };
        for key in self.settlements.isolated_keys(urgent) {
            let mut keys = self.settlements.keys();
            if keys.claim(&key).is_err() {
                continue;
            }
            let locals = self.take_local_ops(Some(&key), None, false, MAX_BATCH_OPS, &mut keys);
            if locals.is_empty() {
                continue;
            }
            let settled = self
                .settle_claimed(
                    RedisClaim::default(),
                    locals,
                    false,
                    current_time_ms(),
                    None,
                    &mut None,
                )
                .await;
            drop(keys);
            self.finish_flush(settled, urgent, &mut flushed, &mut error)
                .await;
            retries -= 1;
            if retries == 0 {
                break;
            }
        }
        match error {
            Some(err) => Err(err),
            None => Ok(BillingFlushReport {
                flushed: flushed.len(),
                failed: 0,
                reclaimed: batch.reclaimed,
            }),
        }
    }

    /// An `urgent` flush runs before the process may exit. It must not wait for
    /// a cache refresh while other operations are still to be charged.
    async fn finish_flush(
        &self,
        settled: Settled,
        urgent: bool,
        flushed: &mut std::collections::BTreeSet<String>,
        error: &mut Option<StoreError>,
    ) {
        flushed.extend(settled.done.iter().map(|(_, delta)| delta.key_id.clone()));
        if urgent {
            self.refresh_later(settled.done);
        } else {
            let mut by_key = ops_by_key(settled.done);
            while let Some((keys, ops)) = next_refresh(&mut by_key) {
                self.apply_after_commit(&keys, &ops, current_time_ms(), None)
                    .await;
            }
        }
        if settled.error.is_some() {
            *error = settled.error;
        }
    }

    /// The caller already owns `key`. Claim other keys only when taking
    /// their queued work, since a pass can still list keys flushed meanwhile.
    pub(super) fn take_local_ops(
        &self,
        key: Option<&str>,
        own_op: Option<&str>,
        shared: bool,
        limit: usize,
        keys: &mut SettlementKeys<'_>,
    ) -> Vec<(String, AccumulatedBillingDelta)> {
        let mut ops = Vec::new();
        let mut take = |id: &str, first: Option<&str>| {
            self.local_dirty_queue.remove_if_mut(id, |_, queued| {
                if Some(id) != key && keys.claim(id).is_err() {
                    return false;
                }
                if let Some(op) = first
                    && let Some(delta) = queued.remove(op)
                {
                    ops.push((op.to_owned(), delta));
                }
                while ops.len() < limit
                    && let Some((op, delta)) = queued.pop_first()
                {
                    if !delta.is_empty() {
                        ops.push((op, delta));
                    }
                }
                queued.is_empty()
            });
            ops.len() < limit
        };
        let mut room = limit > 0;
        if let Some(key) = key {
            room = take(key, own_op);
        }
        if shared && room {
            // The map has a fixed order. Full batches which each start at its
            // front would never reach the keys at its end.
            let mut pass = self.settlements.pass.lock();
            let mut refilled = false;
            loop {
                let Some(other) = pass.pop() else {
                    if refilled {
                        break;
                    }
                    refilled = true;
                    pass.extend(self.local_dirty_queue.iter().map(|e| e.key().clone()));
                    continue;
                };
                if Some(other.as_str()) != key
                    && !self.settlements.is_isolated(&other)
                    && !take(&other, None)
                {
                    break;
                }
            }
        }
        ops
    }

    /// Charge claimed operations, then put back exactly those which failed.
    async fn settle_claimed(
        &self,
        (mut ops, redis_claims): RedisClaim,
        locals: BillingOps,
        strong_commit: bool,
        now_ms: u64,
        turn: Option<Turn<'_>>,
        checkout: &mut Option<BillingCheckout>,
    ) -> Settled {
        ops.extend(locals.iter().cloned());
        let mut restore_guard =
            LocalOpsRestoreGuard::arm(&self.local_dirty_queue, &self.dirty_seq, locals);
        self.mark_ops_in_flight_for_commit(&ops);
        let settled = self
            .settle(ops, strong_commit, now_ms, turn, checkout)
            .await;
        restore_guard.restore_only(&settled.failed);
        if !redis_claims.is_empty() {
            // Never hold a PG client while waiting for Redis.
            *checkout = None;
            let (retry, done): (Vec<_>, Vec<_>) = redis_claims
                .into_iter()
                .partition(|(key, _)| settled.has_failed(key));
            let _ = self.ack_claimed_billing_entries(&done).await;
            let _ = self.reclaim_claimed_billing_entries(&retry).await;
        }
        settled
    }

    /// Commit in parts of at most [`MAX_BATCH_OPS`]. A part refused by PG is
    /// halved until the operation at fault stands alone. The first failure ends
    /// the turn: the search must not hold up keys outside this batch.
    /// An unusual error starts the search only once it has repeated itself.
    async fn settle(
        &self,
        ops: BillingOps,
        strong_commit: bool,
        now_ms: u64,
        mut turn: Option<Turn<'_>>,
        checkout: &mut Option<BillingCheckout>,
    ) -> Settled {
        let mut settled = Settled::default();
        let (mut ops, bad): (BillingOps, BillingOps) =
            ops.into_iter().partition(|(op, d)| valid_operation(op, d));
        self.set_aside(bad, &mut settled);
        // Halving should separate keys before the operations of one key.
        ops.sort_by(|(a, x), (b, y)| (&x.key_id, a).cmp(&(&y.key_id, b)));
        let mut parts: Vec<BillingOps> = ops.chunks(MAX_BATCH_OPS).map(<[_]>::to_vec).collect();
        let now_iso_str = ms_to_iso(now_ms);
        let mut attempts = 0;
        // The last unusual error, and how often it came without another between.
        let mut reported = (String::new(), 0);
        while let Some(mut part) = parts.pop() {
            if let Some(turn) = &mut turn {
                pace(turn).await;
                **turn = Some(tokio::time::Instant::now());
            }
            attempts += 1;
            tracing::debug!(target:"gateway_dispatch::settlement_batch", size=part.len(), attempts);
            let result = self
                .commit_part(
                    &part,
                    &now_iso_str,
                    BillingCommit::Local {
                        strong: strong_commit,
                    },
                    checkout,
                )
                .await;
            if let Err(CommitError::Reported(code, err)) = &result {
                turn = None;
                if reported.0 != *code {
                    reported = (code.clone(), 0);
                }
                reported.1 += 1;
                if reported.1 < EQUAL_ERRORS && attempts < MAX_SPLITS {
                    tracing::warn!(%err, code, size=part.len(), "billing failed, trying again");
                    parts.push(part);
                    tokio::time::sleep(BATCH_GAP).await;
                    continue;
                }
            }
            if matches!(
                result,
                Err(CommitError::Refused(_) | CommitError::Reported(..) | CommitError::Busy(_))
            ) {
                // New operations of these keys stay out of shared batches
                // until the search is over.
                self.settlements.isolate(&part);
                turn = None;
            }
            let (err, busy) = match result {
                Ok(_) => {
                    settled.done.append(&mut part);
                    continue;
                }
                Err(CommitError::Invalid(bad)) => {
                    let (bad, rest): (BillingOps, BillingOps) =
                        part.into_iter().partition(|(op, _)| bad.contains(op));
                    self.set_aside(bad, &mut settled);
                    if !rest.is_empty() {
                        parts.push(rest);
                    }
                    continue;
                }
                Err(CommitError::Retry(err)) => {
                    settled.failed.append(&mut part);
                    settled.failed.extend(parts.drain(..).flatten());
                    settled.error = Some(err);
                    continue;
                }
                Err(CommitError::Refused(err) | CommitError::Reported(_, err)) => (err, false),
                Err(CommitError::Busy(err)) => (err, true),
            };
            // Parts are sorted by key.
            let one_key = part[0].1.key_id == part[part.len() - 1].1.key_id;
            if part.len() > 1 && attempts < MAX_SPLITS && !(busy && one_key) {
                let half = part.split_off(part.len() / 2);
                parts.push(half);
                parts.push(part);
                continue;
            }
            tracing::warn!(%err, op_id=%part[0].0, key_id=%part[0].1.key_id, size=part.len(),
                "billing refused, retrying apart from other keys");
            self.settlements.postpone(&part);
            settled.failed.append(&mut part);
            settled.error = Some(err);
        }
        self.settlements.reinstate(&settled);
        settled
    }

    pub(super) async fn commit_part(
        &self,
        part: &[(String, AccumulatedBillingDelta)],
        now_iso_str: &str,
        mode: BillingCommit,
        slot: &mut Option<BillingCheckout>,
    ) -> Result<Committed, CommitError> {
        let checkout = match slot {
            Some(checkout) => checkout,
            None => slot.insert(
                BillingCheckout::get(self.db.pool(), None)
                    .await
                    .map_err(CommitError::Retry)?,
            ),
        };
        let commit = self.commit_billing_with_checkout(part, now_iso_str, mode, checkout);
        // One dead connection must not stop every key.
        let finished = tokio::time::timeout(SETTLE_TIMEOUT, commit).await;
        match finished {
            Ok(result) => {
                if result.is_err() {
                    *slot = None;
                }
                result
            }
            Err(_) => {
                if let Some(checkout) = slot.take() {
                    checkout.discard();
                }
                Err(CommitError::Retry(StoreError::Timeout(
                    "billing settlement outcome unknown".into(),
                )))
            }
        }
    }

    /// PG can never charge these. Report them with their full content, since a
    /// legacy operation has no hold which would keep it.
    fn set_aside(&self, mut bad: BillingOps, settled: &mut Settled) {
        for op in &bad {
            tracing::error!(?op, "malformed billing operation");
        }
        self.leave_backlog(&bad);
        let ids: Vec<String> = bad.iter().map(|(op, _)| op.clone()).collect();
        self.report_unresolved(&ids, &self.receipts(&bad));
        settled.done.append(&mut bad);
    }

    /// Refresh keys which only shared a batch. Work queued behind a slow
    /// refresh merges per key, so its cost follows active keys, not requests.
    fn refresh_later(&self, ops: Vec<(String, AccumulatedBillingDelta)>) {
        if ops.is_empty() {
            return;
        }
        {
            let mut refresh = self.settlements.refresh.lock();
            for (op, delta) in ops {
                let queued = refresh.pending.entry(delta.key_id.clone()).or_default();
                queued.push((op, delta));
            }
            if std::mem::replace(&mut refresh.running, true) {
                return;
            }
        }
        let store = self.clone_handle();
        let guard = InFlightFlushGuard::acquire(&self.in_flight_flushes, &self.flush_notify);
        tokio::spawn(async move {
            let _guard = guard;
            loop {
                let next = {
                    let mut refresh = store.settlements.refresh.lock();
                    let next = refresh.next_keys();
                    refresh.running = next.is_some();
                    next
                };
                let Some((keys, ops)) = next else {
                    return;
                };
                // A task of its own: a panic must not leave `running` set.
                let part = store.clone_handle();
                let _ = tokio::spawn(async move {
                    part.apply_after_commit(&keys, &ops, current_time_ms(), None)
                        .await;
                })
                .await;
            }
        });
    }

    /// Ask PG about an operation which this process no longer holds.
    async fn look_up_outcome(
        &self,
        op: &str,
        key_id: &str,
    ) -> Result<SettlementOutcome, StoreError> {
        let error = |e: &dyn std::fmt::Display| StoreError::Database(e.to_string());
        let client = self.db.pool().get().await.map_err(|e| error(&e))?;
        // The settlement deadline no longer covers this detached read.
        let mut client = crate::db::InUse::new(client);
        let read = async {
            let tx = client.transaction().await?;
            tx.batch_execute(crate::db::LIMIT_STATEMENT_SQL).await?;
            let row = tx
                .query_one(
                    "SELECT EXISTS(SELECT 1 FROM billing_applied_ops WHERE op_id=$1 AND api_key_id=$2),
                     EXISTS(SELECT 1 FROM request_quota_holds
                            WHERE op_id=$1 AND api_key_id=$2 AND terminal_delta IS NOT NULL)",
                    &[&op, &key_id],
                )
                .await?;
            tx.commit().await?;
            Ok::<_, tokio_postgres::Error>(row)
        };
        let result = tokio::time::timeout(crate::db::LOCKED_QUERY_TIMEOUT, read)
            .await
            .map_err(|_| StoreError::Timeout("settlement receipt lookup timed out".into()))?;
        drop(client.release());
        let row = result.map_err(|e| error(&e))?;
        Ok(match (row.get(0), row.get(1)) {
            (true, _) => SettlementOutcome::Applied,
            (false, true) => SettlementOutcome::Journaled,
            (false, false) => SettlementOutcome::Unresolved,
        })
    }

    /// Flush all pending dirty billing entries (e.g. during graceful shutdown / handover).
    pub async fn drain_billing(&self) -> Result<usize, StoreError> {
        self.drain_billing_with_timeout(Duration::from_secs(15))
            .await
    }

    /// What a drain left behind: bills which the exit may lose, or only cache
    /// records which expire by themselves.
    fn drain_expired(&self, last_err: Option<StoreError>) -> StoreError {
        let staged = self.pending_overlay.iter();
        let staged: usize = staged
            .map(|ops| ops.values().filter(|op| !op.settled).count())
            .sum();
        let queued: usize = self.local_dirty_queue.iter().map(|ops| ops.len()).sum();
        let uncharged = staged.max(queued);
        StoreError::Timeout(if uncharged == 0 {
            "no bill is left to charge, only the cache refresh is not finished".into()
        } else {
            let cause = last_err.map_or_else(String::new, |err| format!(", last error: {err}"));
            format!("{uncharged} bills are NOT confirmed as charged{cause}")
        })
    }

    /// Flush all pending dirty billing entries within `timeout` (graceful handover / shutdown).
    /// Charges every batch first, then waits for the cache refreshes with the time left.
    /// Retries transient DB errors and waits for in-flight flushes/handoffs until `timeout` expires.
    /// Refunds which failed before get one more try meanwhile.
    pub async fn drain_billing_with_timeout(&self, timeout: Duration) -> Result<usize, StoreError> {
        let deadline = tokio::time::Instant::now() + timeout;
        // A task of its own, since cancelling it could spoil a pooled connection.
        let store = self.clone_handle();
        let refunding = tokio::spawn(async move { store.retry_refunds(Some(deadline)).await });
        let drained = self.drain_bills(deadline).await;
        let _ = tokio::time::timeout_at(deadline, refunding).await;
        let left = self.settlements.refunds.lock().len();
        if left > 0 {
            tracing::error!(left, "request holds are still not released");
        }
        drained
    }

    async fn drain_bills(&self, deadline: tokio::time::Instant) -> Result<usize, StoreError> {
        let mut total = 0usize;
        let mut last_err: Option<StoreError> = None;

        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return Err(self.drain_expired(last_err));
            }
            let seq_before = self.dirty_seq.load(Ordering::Acquire);
            match tokio::time::timeout(left, self.flush_detached(MAX_BATCH_OPS, true)).await {
                Ok(Ok(report)) => {
                    last_err = None;
                    total += report.flushed;
                    if report.flushed > 0 {
                        continue;
                    }
                    if self.in_flight_flushes.load(Ordering::Acquire) > 0 {
                        while self.in_flight_flushes.load(Ordering::Acquire) > 0 {
                            let notified = self.flush_notify.notified();
                            tokio::pin!(notified);
                            notified.as_mut().enable();
                            // A settlement which failed has put its bills back.
                            // They go before a refresh which is still running.
                            if self.in_flight_flushes.load(Ordering::Acquire) == 0
                                || !self.local_dirty_queue.is_empty()
                            {
                                break;
                            }
                            let wait_left =
                                deadline.saturating_duration_since(tokio::time::Instant::now());
                            if wait_left.is_zero() {
                                return Err(self.drain_expired(None));
                            }
                            // A bill which comes to the queue wakes nobody.
                            let wait = wait_left.min(Duration::from_millis(50));
                            let _ = tokio::time::timeout(wait, notified).await;
                        }
                        continue;
                    }
                    if self.local_dirty_queue.is_empty()
                        && self.in_flight_flushes.load(Ordering::Acquire) == 0
                        && self.dirty_seq.load(Ordering::Acquire) == seq_before
                    {
                        break;
                    }
                }
                Ok(Err(err)) => {
                    last_err = Some(err);
                    let wait = Duration::from_millis(50)
                        .min(deadline.saturating_duration_since(tokio::time::Instant::now()));
                    tokio::time::sleep(wait).await;
                }
                Err(_) => {
                    return Err(self.drain_expired(last_err));
                }
            }
        }
        Ok(total)
    }

    async fn flush_single_key_immediately(
        &self,
        key_id: &str,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        // clone_handle deliberately drops the request hold. Pass only the
        // completion signal for this exact staged operation to the task.
        let own = self
            .request_hold
            .as_ref()
            .map(|h| (h.op_id.clone(), h.outcome.clone()));
        let store = self.clone_handle();
        let key_owned = key_id.to_string();
        let jh = tokio::spawn(async move {
            store
                .flush_single_key_immediately_inner(&key_owned, now_ms, own)
                .await
        });
        jh.await
            .map_err(|e| StoreError::Database(format!("sync billing flush task failed: {e}")))?
    }

    async fn flush_single_key_immediately_inner(
        &self,
        key_id: &str,
        now_ms: u64,
        own: Option<(String, Receipt)>,
    ) -> Result<(), StoreError> {
        let _inflight_guard =
            InFlightFlushGuard::acquire(&self.in_flight_flushes, &self.flush_notify);
        let wait_started = std::time::Instant::now();
        let lane = self.reservation_lanes.lane(key_id);
        let ready = async {
            // Serialize same-key synchronous flushers before the turn, so one
            // hot key queues for it once. Only try to claim keys under the turn.
            let settlement = match &lane {
                Some(lane) => Some(lane.settlement.lock().await),
                None => None,
            };
            // Never hold the turn or a PG client while claiming a legacy Redis
            // journal. Reserved operations are never handed to Redis.
            let redis_claim = if own.is_none() {
                self.claim_single_key_ops_from_redis(key_id, now_ms).await
            } else {
                None
            };
            let mut keys = self.settlements.keys();
            let turn = loop {
                let mut turn = None;
                if !self.settlements.is_isolated(key_id) {
                    let guard = self.settlements.turn.lock().await;
                    let work = own.is_some()
                        || redis_claim.is_some()
                        || self.local_dirty_queue.contains_key(key_id);
                    // The batch before may have been refused because of this key.
                    if work && !self.settlements.is_isolated(key_id) {
                        pace(&guard).await;
                        turn = Some(guard);
                    }
                }
                // A split may still own our operation. Wait without the turn
                // or a client. A rollback restores the queue before waking us,
                // and a final receipt wins even if other keys are still busy.
                match keys.claim(key_id) {
                    Ok(()) => break turn,
                    Err(released) => {
                        drop(turn);
                        released.await;
                    }
                }
            };
            // Keep the journal open while the sole flusher waits for PG. Other
            // completions can join this commit.
            let checkout = if own.is_some() {
                Some(BillingCheckout::get(self.db.pool(), lane.clone()).await?)
            } else {
                None
            };
            Ok::<_, StoreError>((settlement, redis_claim, turn, checkout, keys))
        };
        let (settlement, redis_claim, turn, mut checkout, mut keys) = match &own {
            Some((_, receipt)) => {
                let mut signal = receipt.subscribe();
                let settled = async { signal.wait_for(|o| o.is_final()).await.map(|o| *o) };
                tokio::select! {
                    biased;
                    outcome = settled => {
                        let outcome = outcome
                            .map_err(|_| StoreError::Database("settlement receipt closed".into()))?;
                        tracing::debug!(target:"gateway_dispatch::settlement_joined", wait_us=wait_started.elapsed().as_micros() as u64);
                        return outcome_result(outcome, None);
                    }
                    ready = ready => ready?,
                }
            }
            None => ready.await?,
        };
        // A prior writer may already have flushed our op. Do not claim a
        // newer batch on its behalf. An empty queue alone proves nothing.
        let known = own.as_ref().map(|(_, receipt)| *receipt.borrow());
        if let Some(outcome) = known.filter(|outcome| outcome.is_final()) {
            tracing::debug!(target:"gateway_dispatch::settlement_joined", wait_us=wait_started.elapsed().as_micros() as u64);
            return outcome_result(outcome, None);
        }
        let claimed: RedisClaim = match redis_claim {
            Some((ops, lease_gen)) => (ops, vec![(key_id.to_string(), lease_gen)]),
            None => Default::default(),
        };
        let own_op = own.as_ref().map(|(op, _)| op.as_str());
        let room = MAX_BATCH_OPS.saturating_sub(claimed.0.len());
        let locals = self.take_local_ops(Some(key_id), own_op, turn.is_some(), room, &mut keys);
        let settled = if claimed.0.is_empty() && locals.is_empty() {
            drop(turn);
            Settled::default()
        } else {
            // Cap-hit / `force_sync_flush` enforces strong durability (`SET LOCAL synchronous_commit = on`).
            self.settle_claimed(claimed, locals, true, now_ms, turn, &mut checkout)
                .await
        };

        drop(keys);
        // Keys which only shared the batch must not delay this response. A
        // settlement keeps its client for its own key's refresh only.
        let (own_ops, others): (Vec<_>, Vec<_>) = settled
            .done
            .into_iter()
            .partition(|(_, delta)| delta.key_id == key_id);
        self.refresh_later(others);
        if !own_ops.is_empty() {
            self.apply_after_commit(&[key_id.to_string()], &own_ops, now_ms, checkout.take())
                .await;
        }
        drop((settlement, checkout));

        let Some((op, receipt)) = own else {
            // A key which only shared the batch is not this caller's failure.
            let failed = settled.failed.iter().any(|(_, d)| d.key_id == key_id);
            return settled.error.filter(|_| failed).map_or(Ok(()), Err);
        };
        let mut outcome = *receipt.borrow();
        if !outcome.is_final() && !settled.failed.iter().any(|(id, _)| *id == op) {
            // Pubsub retired the overlay entry, and its receipt, before us.
            outcome = self.look_up_outcome(&op, key_id).await?;
            advance(&receipt, outcome);
        }
        outcome_result(outcome, settled.error)
    }

    pub(super) fn stage_billing_overlay_impl(&self, delta: &BillingDelta) -> bool {
        if delta.api_key_id.is_empty() || is_synthetic_auth_key_id(delta.api_key_id.as_str()) {
            return false;
        }
        let now_ms = if delta.now_ms > 0 {
            delta.now_ms
        } else {
            current_time_ms()
        };
        let now_iso_str = ms_to_iso(now_ms);
        let mut acc = AccumulatedBillingDelta::from_billing_delta(delta);
        acc.last_used_at = Some(now_iso_str);
        if acc.is_empty() {
            return false;
        }
        let op_id = if let Some(hold) = &self.request_hold {
            if !hold.claim(&delta.api_key_id, delta.requests) {
                return false;
            }
            hold.op_id.clone()
        } else {
            self.next_billing_op_id()
        };

        if self.request_hold.is_some() {
            self.settlements.backlog.fetch_add(1, Ordering::AcqRel);
        }
        self.pending_overlay
            .entry(delta.api_key_id.to_string())
            .or_default()
            .insert(
                op_id.clone(),
                StagedOverlayOp {
                    delta: acc.clone(),
                    handed_off: false,
                    outcome: self.request_hold.as_ref().map(|h| h.outcome.clone()),
                    settled: false,
                },
            );
        // Synchronously enqueue into the in-process queue before HTTP response returns so
        // shutdown `drain_billing_with_timeout` never loses the delta even if `wait_inflight_drain`
        // times out while `record_billing_delta_with_stage` is still blocked in cold DB lookup.
        self.accumulate_local_dirty_with_op(&op_id, &acc);

        if let Some(mut snap_entry) = self.key_snapshots.get_mut(delta.api_key_id.as_str()) {
            let next = Self::apply_accumulated_delta_to_record(snap_entry.clone(), &acc, now_ms);
            *snap_entry = next;
        }
        true
    }

    pub(super) async fn record_billing_delta_with_stage_impl(
        &self,
        delta: BillingDelta,
        already_staged: bool,
    ) -> Result<(), StoreError> {
        if delta.api_key_id.is_empty() || is_synthetic_auth_key_id(delta.api_key_id.as_str()) {
            return Ok(());
        }
        if !already_staged {
            let _ = self.stage_billing_overlay_impl(&delta);
        }
        let now_ms = if delta.now_ms > 0 {
            delta.now_ms
        } else {
            current_time_ms()
        };

        // A reserved request always journals synchronously. A cold snapshot
        // cannot change this decision and would compete for the same pool.
        if let Some(hold) = &self.request_hold {
            if !hold.is_claimed() {
                // Wrong key or count. The hold is refunded, nothing is billed.
                tracing::error!(op_id=%hold.op_id, key_id=%delta.api_key_id, requests=delta.requests,
                    "billing delta does not match its hold");
                return Err(StoreError::Database("delta does not match its hold".into()));
            }
            return self
                .flush_single_key_immediately(&delta.api_key_id, now_ms)
                .await;
        }

        // Inspect latest snapshot (or load DB baseline + apply pending_overlay) to detect cap hits.
        // `stage_billing_overlay` already updated `pending_overlay`, `local_dirty_queue`, and
        // `key_snapshots` (if present), so never merge/enqueue `delta` a second time.
        let effective_rec = match self.key_snapshots.get(delta.api_key_id.as_str()) {
            Some(r) => Some(r.clone()),
            None => match self.load_key_by_id_from_db(delta.api_key_id.as_str()).await {
                Ok(Some(db_rec)) => {
                    let merged = self.apply_overlay_to_record(db_rec, now_ms);
                    self.key_snapshots
                        .insert(merged.id.to_string(), merged.clone());
                    Some(merged)
                }
                Ok(None) => None,
                Err(err) => {
                    // `stage_billing_overlay` already placed the delta in `local_dirty_queue`.
                    return Err(err);
                }
            },
        };

        let mut hit_cap = delta.force_sync_flush || !self.write_behind_enabled;
        if let Some(rec) = effective_rec {
            if is_record_quota_capped(&rec, now_ms) {
                hit_cap = true;
            }
        }

        if hit_cap {
            return self
                .flush_single_key_immediately(delta.api_key_id.as_str(), now_ms)
                .await;
        }

        // If state-Redis write-behind is configured, move locally staged ops to Redis inside an
        // uncancellable task preserving identical `op_id`s; if a flush/drain already claimed them,
        // do nothing so we never double-charge.
        if self.cache.state_redis_connection().is_some() {
            let store = self.clone_handle();
            let key_owned = delta.api_key_id.to_string();
            let _ = tokio::spawn(async move {
                store.handoff_local_ops_to_redis_inner(&key_owned).await;
            })
            .await;
        }
        Ok(())
    }

    async fn handoff_local_ops_to_redis_inner(&self, key_id: &str) {
        let _inflight_guard =
            InFlightFlushGuard::acquire(&self.in_flight_flushes, &self.flush_notify);
        // A legacy bill can share its key with a reserved completion. Only
        // local settlement may dequeue the latter and signal its receipt.
        let mut ops = BillingOps::new();
        self.local_dirty_queue.remove_if_mut(key_id, |_, queued| {
            ops.extend(
                queued
                    .extract_if(.., |op, _| !op.starts_with("req:"))
                    .filter(|(_, d)| !d.is_empty()),
            );
            queued.is_empty()
        });
        if ops.is_empty() {
            return;
        }
        let mut restore_guard =
            LocalOpsRestoreGuard::arm(&self.local_dirty_queue, &self.dirty_seq, ops.clone());
        let mut failed = Vec::new();
        for (op_id, acc) in ops {
            let pushed = if let Some(mut conn) = self.cache.state_redis_connection() {
                self.mark_ops_in_flight_for_commit(&[(op_id.clone(), acc.clone())]);
                let hash_key = self
                    .cache
                    .redis_key(&format!("{}{}", BILLING_DELTA_HASH_PREFIX, acc.key_id));
                let dirty_key = self.cache.redis_key(BILLING_DIRTY_SET_KEY);
                let inflight_key = self
                    .cache
                    .redis_key(&format!("{}{}", BILLING_INFLIGHT_PREFIX, acc.key_id));
                let script = accumulate_key_usage_script();
                let op_payload = encode_redis_op_payload(&acc);
                let res: Option<i32> = self
                    .cache
                    .state_redis_op(async {
                        script
                            .key(&hash_key)
                            .key(&dirty_key)
                            .key(&inflight_key)
                            .arg(acc.requests.to_string())
                            .arg(acc.quota_requests_used.to_string())
                            .arg(acc.tokens_in.to_string())
                            .arg(acc.tokens_out.to_string())
                            .arg(acc.cache_read_tokens.to_string())
                            .arg(acc.cache_creation_tokens.to_string())
                            .arg(acc.cost_usd.to_string())
                            .arg(acc.last_used_at.as_deref().unwrap_or(""))
                            .arg(&acc.key_id)
                            .arg(&op_id)
                            .arg(&op_payload)
                            .invoke_async(&mut conn)
                            .await
                    })
                    .await;
                res.is_some()
            } else {
                false
            };
            if pushed {
                self.dirty_seq.fetch_add(1, Ordering::AcqRel);
            } else {
                failed.push((op_id, acc));
            }
        }
        restore_guard.disarm();
        if !failed.is_empty() {
            self.restore_local_dirty_ops(&failed);
        }
    }
}
