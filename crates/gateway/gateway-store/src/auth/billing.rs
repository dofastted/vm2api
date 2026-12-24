use super::lua::{
    accumulate_key_usage_script, ack_key_usage_script, claim_key_usage_script,
    encode_redis_op_payload, parse_redis_hash_ops, reclaim_key_usage_script,
};
use super::pg::{AppliedBillingBatch, BillingCheckout, commit_billing_ops_pg, refresh_api_keys_pg};
use super::quota::is_record_quota_capped;
use super::{
    APIKEY_AUTH_PREFIX, APIKEY_DOMAIN_PREFIX, AccumulatedBillingDelta, BILLING_DELTA_HASH_PREFIX,
    BILLING_DIRTY_SET_KEY, BILLING_INFLIGHT_PREFIX, BILLING_INFLIGHT_ZSET_KEY, BillingFlushReport,
    ClaimedBillingBatch, GatewayAuthStore, WINDOW_1D_MS, WINDOW_5H_MS, WINDOW_7D_MS,
    current_time_ms, is_synthetic_auth_key_id, ms_to_iso, roll_spend_window,
    sort_billing_entries_by_key_id,
};
use crate::db::StoreDatabase;
use crate::error::StoreError;
use crate::models::{ApiKeyAuthRecord, BillingDelta};
use compact_str::CompactString;
use dashmap::DashMap;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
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
    flushed: Option<tokio::sync::watch::Sender<bool>>,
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

    /// Spawn a background billing flusher task that exits cleanly when `shutdown` becomes `true`.
    pub fn spawn_billing_flusher_with_shutdown(
        self: &Arc<Self>,
        interval: Duration,
        batch_size: usize,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        let store = Arc::clone(self);
        let tick = interval.max(Duration::from_millis(50));
        let batch = batch_size.max(1);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + tick, tick);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut recovery = tokio::time::interval(Duration::from_secs(5));
            recovery.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = recovery.tick() => {
                        if *shutdown.borrow() { break; }
                        match tokio::time::timeout(Duration::from_secs(2),store.recover_requests()).await {
                            Ok(Ok(_)) => (),
                            Ok(Err(err)) => tracing::warn!(%err,"request recovery failed"),
                            Err(_) => tracing::warn!("request recovery timed out"),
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

    pub(super) async fn claim_dirty_billing_ops_internal(
        &self,
        batch_size: usize,
    ) -> (
        ClaimedBillingBatch,
        Vec<(String, AccumulatedBillingDelta)>,
        Vec<(String, AccumulatedBillingDelta)>,
    ) {
        let limit = batch_size.clamp(1, 5_000);
        let mut merged: BTreeMap<String, AccumulatedBillingDelta> = BTreeMap::new();
        let mut redis_claims: Vec<(String, String)> = Vec::new();
        let mut local_entries: Vec<AccumulatedBillingDelta> = Vec::new();
        let mut redis_ops: Vec<(String, AccumulatedBillingDelta)> = Vec::new();
        let mut local_ops: Vec<(String, AccumulatedBillingDelta)> = Vec::new();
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
        let mut entries: Vec<AccumulatedBillingDelta> = merged.into_values().collect();
        sort_billing_entries_by_key_id(&mut entries);
        let batch = ClaimedBillingBatch {
            entries,
            redis_claims,
            local_entries,
            reclaimed: reclaimed_count,
        };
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
            self.pending_overlay.remove_if_mut(key_id, |_, map| {
                for op_id in &op_ids {
                    map.remove(*op_id);
                }
                has_remaining_handed_off = map.values().any(|entry| entry.handed_off);
                map.is_empty()
            });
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

    pub(super) async fn commit_billing_ops_to_db(
        &self,
        ops: &[(String, AccumulatedBillingDelta)],
        now_iso_str: &str,
        strong_commit: bool,
    ) -> Result<Vec<String>, StoreError> {
        self.commit_billing_with_checkout(ops, now_iso_str, strong_commit, None)
            .await
    }

    async fn commit_billing_with_checkout(
        &self,
        ops: &[(String, AccumulatedBillingDelta)],
        now_iso_str: &str,
        strong_commit: bool,
        checkout: Option<&mut BillingCheckout>,
    ) -> Result<Vec<String>, StoreError> {
        if ops.is_empty() {
            return Ok(Vec::new());
        }
        // Snapshot exact local waiters before PG. Pubsub can retire the
        // overlay before the committing task gets scheduled again.
        let receipts: Vec<_> = ops
            .iter()
            .filter_map(|(op, d)| {
                self.pending_overlay
                    .get(&d.key_id)?
                    .get(op)?
                    .flushed
                    .clone()
            })
            .collect();
        let committed = match &self.db {
            StoreDatabase::Postgres(pool) => {
                commit_billing_ops_pg(
                    pool,
                    ops,
                    now_iso_str,
                    strong_commit,
                    &self.billing_ops_table_ready,
                    checkout,
                )
                .await
            }
        }?;
        // Reserved operations always use synchronous_commit, including
        // background flushes. No notification on rollback or unknown COMMIT.
        for receipt in receipts {
            receipt.send_replace(true);
        }
        Ok(committed)
    }

    async fn refresh_api_keys_by_ids(&self, key_ids: &[String]) -> AppliedBillingBatch {
        if key_ids.is_empty() {
            return AppliedBillingBatch {
                refreshed: Vec::new(),
                refresh_failed_ids: Vec::new(),
            };
        }
        match &self.db {
            StoreDatabase::Postgres(pool) => refresh_api_keys_pg(pool, key_ids).await,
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
            Some(checkout) => checkout.refresh(self.db.pool(), committed_key_ids).await,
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

    /// Flush up to `batch_size` dirty billing deltas to PG18 (sorted `UNNEST`) inside an
    /// uncancellable background task so caller timeouts/aborts never lose claimed local deltas.
    pub async fn flush_pending_billing(
        &self,
        batch_size: usize,
    ) -> Result<BillingFlushReport, StoreError> {
        let store = self.clone_handle();
        let jh = tokio::spawn(async move { store.flush_pending_billing_inner(batch_size).await });
        jh.await
            .map_err(|e| StoreError::Database(format!("billing flush task failed: {e}")))?
    }

    async fn flush_pending_billing_inner(
        &self,
        batch_size: usize,
    ) -> Result<BillingFlushReport, StoreError> {
        let _inflight_guard =
            InFlightFlushGuard::acquire(&self.in_flight_flushes, &self.flush_notify);
        let (batch, redis_ops, local_ops) = self.claim_dirty_billing_ops_internal(batch_size).await;
        if redis_ops.is_empty() && local_ops.is_empty() {
            return Ok(BillingFlushReport {
                flushed: 0,
                failed: 0,
                reclaimed: batch.reclaimed,
            });
        }
        let mut restore_guard =
            LocalOpsRestoreGuard::arm(&self.local_dirty_queue, &self.dirty_seq, local_ops);
        let mut all_ops = redis_ops;
        if let Some(ref locals) = restore_guard.ops {
            all_ops.extend(locals.iter().cloned());
        }

        self.mark_ops_in_flight_for_commit(&all_ops);
        let now_ms = current_time_ms();
        let now_iso_str = ms_to_iso(now_ms);
        match self
            .commit_billing_ops_to_db(&all_ops, &now_iso_str, false)
            .await
        {
            Ok(committed_key_ids) => {
                // PG commit succeeded — disarm restore guard BEFORE ACK or post-commit refresh.
                restore_guard.disarm();
                if !batch.redis_claims.is_empty() {
                    let _ = self.ack_claimed_billing_entries(&batch.redis_claims).await;
                }
                let mut affected_set = std::collections::BTreeSet::new();
                for id in committed_key_ids {
                    affected_set.insert(id);
                }
                for (_, delta) in &all_ops {
                    if !delta.key_id.is_empty() {
                        affected_set.insert(delta.key_id.clone());
                    }
                }
                let refresh_ids: Vec<String> = affected_set.into_iter().collect();
                let _ = self
                    .apply_cache_and_retire_after_commit(&refresh_ids, &all_ops, now_ms, false)
                    .await;

                Ok(BillingFlushReport {
                    flushed: batch.entries.len(),
                    failed: 0,
                    reclaimed: batch.reclaimed,
                })
            }
            Err(err) => {
                if !batch.redis_claims.is_empty() {
                    let _ = self
                        .reclaim_claimed_billing_entries(&batch.redis_claims)
                        .await;
                }
                restore_guard.restore_now();
                Err(err)
            }
        }
    }

    /// Flush all pending dirty billing entries (e.g. during graceful shutdown / handover).
    pub async fn drain_billing(&self) -> Result<usize, StoreError> {
        self.drain_billing_with_timeout(Duration::from_secs(15))
            .await
    }

    /// Flush all pending dirty billing entries within `timeout` (graceful handover / shutdown).
    /// Retries transient DB errors and waits for in-flight flushes/handoffs until `timeout` expires.
    pub async fn drain_billing_with_timeout(&self, timeout: Duration) -> Result<usize, StoreError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut total = 0usize;
        let mut last_err: Option<StoreError> = None;

        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                if let Some(err) = last_err {
                    return Err(err);
                }
                return Err(StoreError::Timeout(
                    "drain_billing_with_timeout exceeded deadline".to_string(),
                ));
            }
            let seq_before = self.dirty_seq.load(Ordering::Acquire);
            match tokio::time::timeout(left, self.flush_pending_billing(200)).await {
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
                            if self.in_flight_flushes.load(Ordering::Acquire) == 0 {
                                break;
                            }
                            let wait_left =
                                deadline.saturating_duration_since(tokio::time::Instant::now());
                            if wait_left.is_zero() {
                                return Err(StoreError::Timeout(
                                    "drain_billing_with_timeout timed out waiting for in-flight flush"
                                        .to_string(),
                                ));
                            }
                            if tokio::time::timeout(wait_left, notified).await.is_err() {
                                return Err(StoreError::Timeout(
                                    "drain_billing_with_timeout timed out waiting for in-flight flush"
                                        .to_string(),
                                ));
                            }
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
                    if wait.is_zero() {
                        return Err(last_err.unwrap());
                    }
                    tokio::time::sleep(wait).await;
                }
                Err(_) => {
                    return Err(StoreError::Timeout(
                        "drain_billing_with_timeout timed out during batch flush".to_string(),
                    ));
                }
            }
        }
        Ok(total)
    }

    async fn flush_single_key_immediately(
        &self,
        key_id: &str,
        now_ms: u64,
        now_iso_str: &str,
    ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
        // clone_handle deliberately drops the request hold. Pass only the
        // completion signal for this exact staged operation to the task.
        let flushed = self
            .request_hold
            .as_ref()
            .map(|h| (h.op_id.clone(), h.flushed.subscribe()));
        let store = self.clone_handle();
        let key_owned = key_id.to_string();
        let iso_owned = now_iso_str.to_string();
        let jh = tokio::spawn(async move {
            store
                .flush_single_key_immediately_inner(&key_owned, now_ms, &iso_owned, flushed)
                .await
        });
        jh.await
            .map_err(|e| StoreError::Database(format!("sync billing flush task failed: {e}")))?
    }

    async fn flush_single_key_immediately_inner(
        &self,
        key_id: &str,
        now_ms: u64,
        now_iso_str: &str,
        mut flushed: Option<(String, tokio::sync::watch::Receiver<bool>)>,
    ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
        let _inflight_guard =
            InFlightFlushGuard::acquire(&self.in_flight_flushes, &self.flush_notify);

        // Serialize same-key synchronous flushers before taking any ops or
        // borrowing PG. Arrivals behind one commit share the next journal.
        let lane = self.reservation_lanes.lane(key_id);
        let wait_started = std::time::Instant::now();
        let settlement = if let Some(lane) = &lane {
            if let Some((_, signal)) = &mut flushed {
                tokio::select! {
                    biased;
                    done = signal.wait_for(|v| *v) => {
                        done.map_err(|_| StoreError::Database("settlement receipt closed".into()))?;
                        tracing::debug!(target:"gateway_dispatch::settlement_joined", wait_us=wait_started.elapsed().as_micros() as u64);
                        return Ok(None);
                    }
                    lock = lane.settlement.lock() => Some(lock),
                }
            } else {
                Some(lane.settlement.lock().await)
            }
        } else {
            None
        };
        let wait_us = wait_started.elapsed().as_micros() as u64;
        // A prior writer may already have flushed our op. Do not claim a
        // newer batch on its behalf. An empty queue alone proves nothing.
        if flushed.as_ref().is_some_and(|(_, signal)| *signal.borrow()) {
            tracing::debug!(target:"gateway_dispatch::settlement_joined",wait_us);
            return Ok(None);
        }
        // Keep the journal open while the sole reserved-key flusher waits for PG.
        // Other completions can join this commit without a timer. A background
        // flush can win during checkout; only its exact receipt cancels the wait.
        // Never hold a PG client while claiming a legacy Redis journal.
        let mut checkout = if let Some((_, signal)) = &mut flushed {
            tokio::select! {
                biased;
                done = signal.wait_for(|v| *v) => {
                    done.map_err(|_| StoreError::Database("settlement receipt closed".into()))?;
                    tracing::debug!(target:"gateway_dispatch::settlement_joined", wait_us=wait_started.elapsed().as_micros() as u64);
                    return Ok(None);
                }
                result = BillingCheckout::get(self.db.pool(), lane.clone()) => Some(result?),
            }
        } else {
            None
        };
        // Claim local ops FIRST under restore guard, then Redis ops, so any abort/panic/DB failure
        // restores local ops losslessly and duplicate op_ids deduplicate cleanly at PG commit.
        let mut local_ops: Vec<(String, AccumulatedBillingDelta)> = Vec::new();
        if let Some((_, op_map)) = self.local_dirty_queue.remove(key_id) {
            for (op_id, d) in op_map {
                if !d.is_empty() {
                    local_ops.push((op_id, d));
                }
            }
        }
        let mut restore_guard =
            LocalOpsRestoreGuard::arm(&self.local_dirty_queue, &self.dirty_seq, local_ops);
        // Reserved local ops already have a PG journal owner. A background
        // drain may have claimed this exact op. Keep its original payload
        // and id for PG arbitration instead of accepting an empty claim.
        let redis_claim = if flushed.is_none() {
            self.claim_single_key_ops_from_redis(key_id, now_ms).await
        } else {
            None
        };

        let mut all_ops: Vec<(String, AccumulatedBillingDelta)> = Vec::new();
        if let Some((ref rops, _)) = redis_claim {
            all_ops.extend(rops.iter().cloned());
        }
        if let Some(ref locals) = restore_guard.ops {
            all_ops.extend(locals.iter().cloned());
        }
        if let Some((op, signal)) = &flushed
            && !*signal.borrow()
            && !all_ops.iter().any(|(id, _)| id == op)
            && let Some(delta) = self
                .pending_overlay
                .get(key_id)
                .and_then(|m| m.get(op).map(|r| r.delta.clone()))
        {
            all_ops.push((op.clone(), delta));
        }
        if all_ops.is_empty() {
            restore_guard.disarm();
            return Ok(None);
        }

        self.mark_ops_in_flight_for_commit(&all_ops);
        tracing::debug!(target:"gateway_dispatch::settlement_batch",wait_us,size=all_ops.len());
        // Cap-hit / `force_sync_flush` enforces strong durability (`SET LOCAL synchronous_commit = on`).
        let committed_key_ids = match self
            .commit_billing_with_checkout(&all_ops, now_iso_str, true, checkout.as_mut())
            .await
        {
            Ok(ids) => ids,
            Err(err) => {
                if let Some((_, lease_gen)) = redis_claim {
                    let _ = self
                        .reclaim_claimed_billing_entries(&[(key_id.to_string(), lease_gen)])
                        .await;
                }
                restore_guard.restore_now();
                return Err(err);
            }
        };

        // Bound pressure on the serialized post-commit cache refresh too.
        // A reserved settlement keeps its client for the key refresh only. It
        // has no Redis claim, so no Redis wait holds that client. A failed
        // commit above restores the journal without any completion signal.
        restore_guard.disarm();
        if let Some((_, lease_gen)) = redis_claim {
            let _ = self
                .ack_claimed_billing_entries(&[(key_id.to_string(), lease_gen)])
                .await;
        }

        let mut affected_set = std::collections::BTreeSet::new();
        for id in committed_key_ids {
            affected_set.insert(id);
        }
        affected_set.insert(key_id.to_string());
        let target_ids: Vec<String> = affected_set.into_iter().collect();
        let applied = self
            .apply_after_commit(&target_ids, &all_ops, now_ms, checkout)
            .await;
        drop(settlement);

        if let Some(rec) = applied.refreshed.into_iter().next() {
            let merged = self.apply_overlay_to_record(rec, now_ms);
            return Ok(Some(merged));
        }
        Ok(None)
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

        self.pending_overlay
            .entry(delta.api_key_id.to_string())
            .or_default()
            .insert(
                op_id.clone(),
                StagedOverlayOp {
                    delta: acc.clone(),
                    handed_off: false,
                    flushed: self.request_hold.as_ref().map(|h| h.flushed.clone()),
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
        let now_iso_str = ms_to_iso(now_ms);

        // A reserved request always journals synchronously. A cold snapshot
        // cannot change this decision and would compete for the same pool.
        if self.request_hold.is_some() {
            self.flush_single_key_immediately(&delta.api_key_id, now_ms, &now_iso_str)
                .await?;
            return Ok(());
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
            self.flush_single_key_immediately(delta.api_key_id.as_str(), now_ms, &now_iso_str)
                .await?;
            return Ok(());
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
        let Some((_, op_map)) = self.local_dirty_queue.remove(key_id) else {
            return;
        };
        let ops: Vec<(String, AccumulatedBillingDelta)> =
            op_map.into_iter().filter(|(_, d)| !d.is_empty()).collect();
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
