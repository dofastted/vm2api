use crate::cache::{CheckedSetOutcome, GatewayCache};
use crate::config::{
    PanelAdminConfig, PanelSessionStoreMode, resolve_panel_admin_from_env,
    resolve_panel_session_store_mode_from_env,
};
use crate::crypto::hmac_sha256_hex;
#[cfg(test)]
use crate::crypto::sha256_hex;
use crate::db::StoreDatabase;
use crate::error::StoreError;
#[cfg(test)]
use crate::models::RpmChargeBackend;
use crate::models::{
    ApiKeyAuthRecord, BillingDelta, ConcurrencyPermit, KeyRecentCursor, KeyRecentRequestsPage,
    KeyUsagePeriodBucket, KeyUsagePeriodSpec, RpmCheckResult, RpmReservation,
};
use crate::traits::AuthStore;
use async_trait::async_trait;
#[cfg(test)]
use compact_str::CompactString;
use dashmap::DashMap;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

mod admission;
mod billing;
mod concurrency_rpm;
mod images;
pub use images::*;
mod lua;
mod panel_session;
mod pg;
mod quota;
mod request_quota;
pub use request_quota::SettlementOutcome;
mod self_usage;
mod slot_lease;
mod stop_refund;

use billing::StagedOverlayOp;

use panel_session::PanelSessionsCache;
pub use panel_session::{
    MASTER_API_KEY_ID, PANEL_SESSION_KEY_PREFIX, PANEL_TOKEN_PREFIX, is_synthetic_auth_key_id,
    resolve_api_key_hash_secret, resolve_master_api_key,
};
#[cfg(test)]
use panel_session::{
    PanelSessionEntry, PanelUserRow, ResolvedPanelSubject, resolve_active_panel_session_subject,
};
#[cfg(test)]
use pg::{commit_billing_ops_pg, load_api_key_pg, load_api_key_pg_with_client};
use pg::{
    ensure_billing_ops_table_pg, load_api_key_pg_with_client_schema, load_api_key_pg_with_schema,
};
pub use quota::{
    AccumulatedBillingDelta, BillingFlushReport, ClaimedBillingBatch, QuotaCheckVerdict,
    WINDOW_1D_MS, WINDOW_5H_MS, WINDOW_7D_MS, active_window_usage, check_api_key_quota,
    extract_request_quota, roll_spend_window, sort_billing_entries_by_key_id,
};
pub(crate) use quota::{current_time_ms, ms_to_iso, now_iso, parse_iso_to_ms};
use self_usage::{
    KEY_SELF_RECENT_MAX, fold_key_period_rows, query_key_recent_requests_pg,
    query_key_usage_periods_pg,
};

const APIKEY_DOMAIN_PREFIX: &str = "apikey:";
pub const APIKEY_AUTH_PREFIX: &str = "apikey:auth:v2:";
const BILLING_DIRTY_SET_KEY: &str = "billing:keyusage:dirty";
const BILLING_DELTA_HASH_PREFIX: &str = "billing:keyusage:delta:";
const BILLING_INFLIGHT_PREFIX: &str = "billing:keyusage:inflight:";
const BILLING_INFLIGHT_ZSET_KEY: &str = "billing:keyusage:inflight_zset";
const DEFAULT_API_KEY_L1_TTL_MS: u64 = 15_000;
const DEFAULT_API_KEY_L2_TTL_MS: u64 = 300_000;
const DEFAULT_API_KEY_NEG_TTL_MS: u64 = 30_000;
const DEFAULT_SLOT_TTL_SEC: u64 = 300;
const DEFAULT_INFLIGHT_LEASE_MS: u64 = 30_000;
// Keep the shared invalidation namespace. v4 rejects pre-fix v3 entries that
// could have lost pool bindings under the concurrent-settlement `xmin` race,
// and old gateways safely miss on v4 and fall back to PG during rolling upgrades.
const CACHE_SCHEMA_VERSION: u32 = 4;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct VersionedCacheEnvelope<T> {
    v: u32,
    data: T,
}

#[derive(Clone, Debug)]
pub struct AuthStoreConfig {
    pub hash_secret: Option<String>,
    /// Optional explicit Master API Key override.
    /// - `None`: resolves from `VM2API_API_KEY` / `KIN_API_KEY` env vars (matching Node `config.mjs`).
    /// - `Some("")`: explicitly disables Master Key authentication.
    /// - `Some(non_empty)`: uses the provided Master Key verbatim.
    pub master_api_key: Option<String>,
    /// Path to Node's persisted panel session registry (`data/panel-sessions.json`).
    pub panel_sessions_file: Option<PathBuf>,
    /// Optional explicit panel session store mode (`None` reads `VM2API_SESSION_STORE`, default `redis`).
    pub panel_session_store_mode: Option<PanelSessionStoreMode>,
    /// Optional explicit configured env-admin metadata (`None` reads `VM2API_ADMIN_*` / `KIN_ADMIN_*`).
    pub panel_admin: Option<PanelAdminConfig>,
    pub l1_ttl: Duration,
    pub l2_ttl: Duration,
    pub neg_ttl: Duration,
    pub slot_ttl_sec: u64,
    pub inflight_lease_ms: u64,
    pub write_behind_enabled: bool,
}

impl Default for AuthStoreConfig {
    fn default() -> Self {
        Self {
            hash_secret: None,
            master_api_key: None,
            panel_sessions_file: None,
            panel_session_store_mode: None,
            panel_admin: None,
            l1_ttl: Duration::from_millis(DEFAULT_API_KEY_L1_TTL_MS),
            l2_ttl: Duration::from_millis(DEFAULT_API_KEY_L2_TTL_MS),
            neg_ttl: Duration::from_millis(DEFAULT_API_KEY_NEG_TTL_MS),
            slot_ttl_sec: DEFAULT_SLOT_TTL_SEC,
            inflight_lease_ms: DEFAULT_INFLIGHT_LEASE_MS,
            write_behind_enabled: true,
        }
    }
}

type ReadSender<T> = tokio::sync::broadcast::Sender<Option<T>>;
type PendingReads<T> = Mutex<HashMap<String, ReadSlot<T>>>;
type ReconciledRead = (ApiKeyAuthRecord, Option<AccumulatedBillingDelta>);

struct ReadSlot<T> {
    turn: Arc<tokio::sync::Mutex<()>>,
    collecting: Option<ReadSender<T>>,
    owners: usize,
}

// Only waiters that joined BEFORE the SELECT may observe its result. Closing
// the channel on cancellation lets them make their own authoritative read.
struct PendingCheckout<'a, T> {
    reads: &'a PendingReads<T>,
    hash: &'a str,
    turn: Arc<tokio::sync::Mutex<()>>,
    tx: ReadSender<T>,
}

impl<T> PendingCheckout<'_, T> {
    // Close this cohort before the first SELECT. Later arrivals can form a
    // fresh cohort while we still own the only checkout for this hash.
    fn seal(&self) -> &ReadSender<T> {
        if let Some(slot) = self.reads.lock().get_mut(self.hash) {
            slot.collecting = None;
        }
        &self.tx
    }
}

impl<T> Drop for PendingCheckout<'_, T> {
    fn drop(&mut self) {
        let mut reads = self.reads.lock();
        // Account for concurrent drops under the registry lock. A cancelled
        // queued owner must not evict an in-flight reader or its successor.
        let Some(slot) = reads.get_mut(self.hash) else {
            return;
        };
        slot.owners -= 1;
        if slot.owners == 0 {
            reads.remove(self.hash);
        } else if slot
            .collecting
            .as_ref()
            .is_some_and(|tx| tx.same_channel(&self.tx))
        {
            slot.collecting = None;
        }
    }
}

enum Checkout<'a, T> {
    Query(Option<PendingCheckout<'a, T>>),
    Shared(Option<T>),
}

async fn join_checkout<'a, T: Clone>(
    pending: &'a PendingReads<T>,
    hash: &'a str,
    retry_budget: Duration,
) -> Result<Checkout<'a, T>, StoreError> {
    // On a cancelled owner re-elect one reader, never fan out all followers.
    let started = Instant::now();
    loop {
        let mut rx = {
            let mut reads = pending.lock();
            if reads.len() >= 256 && !reads.contains_key(hash) {
                return Ok(Checkout::Query(None));
            }
            let slot = reads.entry(hash.to_owned()).or_insert_with(|| ReadSlot {
                turn: Arc::default(),
                collecting: None,
                owners: 0,
            });
            if let Some(tx) = &slot.collecting {
                tx.subscribe()
            } else {
                let (tx, _) = tokio::sync::broadcast::channel(1);
                slot.owners += 1;
                slot.collecting = Some(tx.clone());
                return Ok(Checkout::Query(Some(PendingCheckout {
                    reads: pending,
                    hash,
                    turn: slot.turn.clone(),
                    tx,
                })));
            }
        };
        if let Ok(record) = rx.recv().await {
            return Ok(Checkout::Shared(record));
        }
        if started.elapsed() >= retry_budget {
            return Err(StoreError::Database(
                "authentication read retry budget expired".into(),
            ));
        }
    }
}

/// Concrete production `AuthStore` supporting L1 (`DashMap`) + L2 Redis + PG18,
/// rolling 5h/1d/7d windows, distributed concurrency slots, two-phase Redis Lua billing
/// write-behind (routed to `redis-state` when configured), and synchronous cap-hit
/// immediate flush + invalidation.
pub struct GatewayAuthStore {
    request_hold: Option<request_quota::RequestHold>,
    instance_id: String,
    next_op_seq: Arc<AtomicU64>,
    db: StoreDatabase,
    cache: Arc<GatewayCache>,
    hash_secret: String,
    master_api_key: Option<String>,
    panel_sessions_file: Option<PathBuf>,
    panel_session_store_mode: PanelSessionStoreMode,
    panel_admin: PanelAdminConfig,
    panel_sessions_cache: Arc<Mutex<PanelSessionsCache>>,
    l1_ttl: Duration,
    l2_ttl: Duration,
    neg_ttl: Duration,
    slot_ttl_sec: u64,
    inflight_lease_ms: u64,
    write_behind_enabled: bool,
    /// Latest known record per `key_id` (updated on auth + local billing overlays).
    key_snapshots: Arc<DashMap<String, ApiKeyAuthRecord>>,
    pending_reads: Arc<PendingReads<ApiKeyAuthRecord>>,
    pending_snapshots: Arc<PendingReads<ReconciledRead>>,
    reservation_lanes: Arc<request_quota::ReservationLanes>,
    /// Unflushed per-op local billing delta overlay per `key_id -> op_id` (for instant read-your-writes).
    pending_overlay: Arc<DashMap<String, BTreeMap<String, StagedOverlayOp>>>,
    /// Keys that have at least one local overlay op already handed off to Redis (`key_id -> Option<key_hash>`).
    handed_off_keys: Arc<DashMap<String, Option<String>>>,
    /// Per-op local dirty queue fallback when Redis is absent or transiently unavailable.
    local_dirty_queue: Arc<DashMap<String, BTreeMap<String, AccumulatedBillingDelta>>>,
    /// Keys whose Redis claim/reclaim needs recovery on the next pass (`key_id -> Option<lease_gen>`).
    pending_recover_keys: Arc<Mutex<HashMap<String, Option<String>>>>,
    /// In-process concurrency slots (`scope` -> `slot_token -> expires_at`).
    local_slots: Arc<DashMap<String, HashMap<String, Instant>>>,
    /// In-process fallback RPM buckets (`key:{id}:{bucket}` -> `(count, expires_at_ms)`).
    local_rpm: Arc<DashMap<String, (u32, u64)>>,
    /// Pending in-flight Redis dirty enqueue or DB billing flush operations so shutdown drain waits
    /// until ownership transfers or DB persistence completes.
    in_flight_flushes: Arc<AtomicUsize>,
    flush_notify: Arc<tokio::sync::Notify>,
    dirty_seq: Arc<AtomicU64>,
    overlay_retire_seq: Arc<AtomicU64>,
    auth_read_seq: Arc<AtomicU64>,
    l2_stale_until: Arc<DashMap<String, Instant>>,
    l2_all_stale_until: Arc<Mutex<Option<Instant>>>,
    billing_ops_table_ready: Arc<AtomicBool>,
    key_read_full_schema: Arc<AtomicBool>,
    quota_consistency_lock: Arc<tokio::sync::RwLock<()>>,
    post_commit_cache_lock: Arc<tokio::sync::Mutex<()>>,
    settlements: Arc<billing::Settlements>,
}

impl GatewayAuthStore {
    pub fn new(db: StoreDatabase, cache: Arc<GatewayCache>, config: AuthStoreConfig) -> Arc<Self> {
        let hash_secret = resolve_api_key_hash_secret(config.hash_secret.as_deref());
        let master_api_key = resolve_master_api_key(config.master_api_key.as_deref());
        let panel_session_store_mode = config
            .panel_session_store_mode
            .unwrap_or_else(resolve_panel_session_store_mode_from_env);
        let panel_admin = config
            .panel_admin
            .unwrap_or_else(resolve_panel_admin_from_env);
        let store = Arc::new(Self {
            request_hold: None,
            instance_id: uuid::Uuid::new_v4().simple().to_string(),
            next_op_seq: Arc::new(AtomicU64::new(1)),
            db,
            cache: Arc::clone(&cache),
            hash_secret,
            master_api_key,
            panel_sessions_file: config.panel_sessions_file,
            panel_session_store_mode,
            panel_admin,
            panel_sessions_cache: Arc::new(Mutex::new(PanelSessionsCache::default())),
            l1_ttl: config.l1_ttl,
            l2_ttl: config.l2_ttl,
            neg_ttl: config.neg_ttl,
            slot_ttl_sec: config.slot_ttl_sec.max(10),
            inflight_lease_ms: config.inflight_lease_ms.max(100),
            write_behind_enabled: config.write_behind_enabled,
            key_snapshots: Arc::new(DashMap::new()),
            pending_reads: Arc::default(),
            pending_snapshots: Arc::default(),
            reservation_lanes: Arc::default(),
            pending_overlay: Arc::new(DashMap::new()),
            handed_off_keys: Arc::new(DashMap::new()),
            local_dirty_queue: Arc::new(DashMap::new()),
            pending_recover_keys: Arc::new(Mutex::new(HashMap::new())),
            local_slots: Arc::new(DashMap::new()),
            local_rpm: Arc::new(DashMap::new()),
            in_flight_flushes: Arc::new(AtomicUsize::new(0)),
            flush_notify: Arc::new(tokio::sync::Notify::new()),
            dirty_seq: Arc::new(AtomicU64::new(0)),
            overlay_retire_seq: Arc::new(AtomicU64::new(0)),
            auth_read_seq: Arc::new(AtomicU64::new(0)),
            l2_stale_until: Arc::new(DashMap::new()),
            l2_all_stale_until: Arc::new(Mutex::new(None)),
            billing_ops_table_ready: Arc::new(AtomicBool::new(false)),
            key_read_full_schema: Arc::new(AtomicBool::new(false)),
            quota_consistency_lock: Arc::new(tokio::sync::RwLock::new(())),
            post_commit_cache_lock: Arc::new(tokio::sync::Mutex::new(())),
            settlements: Arc::default(),
        });

        // Wire cache invalidation listener so `apikey:` or `billing:` prefix invalidations
        // drop local snapshots immediately even without Redis.
        let snapshots = Arc::clone(&store.key_snapshots);
        let auth_read_seq = Arc::clone(&store.auth_read_seq);
        cache.register_listener(move |prefixes, _reason| {
            let hit = prefixes.iter().any(|p| {
                p == APIKEY_DOMAIN_PREFIX
                    || p == APIKEY_AUTH_PREFIX
                    || p.starts_with(APIKEY_DOMAIN_PREFIX)
                    || APIKEY_AUTH_PREFIX.starts_with(p.as_str())
                    || p.starts_with("billing:")
            });
            if hit {
                auth_read_seq.fetch_add(1, Ordering::AcqRel);
                snapshots.clear();
            }
        });

        // Propagate peer L2 bypasses and committed op retirements (foreign flushers).
        let weak_store = Arc::downgrade(&store);
        cache.register_remote_payload_listener(move |payload| {
            let Some(store) = weak_store.upgrade() else {
                return;
            };
            let mut changed = false;
            if payload.bypass_all_l2 {
                store.mark_all_l2_stale();
                changed = true;
            }
            for key in &payload.bypass_l2_keys {
                if let Some(hash) = key.strip_prefix(APIKEY_AUTH_PREFIX) {
                    store.mark_l2_stale(hash);
                    changed = true;
                }
            }
            let mut matching_ops: Vec<(String, AccumulatedBillingDelta)> = Vec::new();
            for (kid, op_id) in &payload.committed_billing_ops {
                if let Some(map) = store.pending_overlay.get(kid.as_str()) {
                    if let Some(op_entry) = map.get(op_id.as_str()) {
                        matching_ops.push((op_id.clone(), op_entry.delta.clone()));
                    }
                }
            }
            if !matching_ops.is_empty() {
                changed = true;
                if let Ok(_w) = store.quota_consistency_lock.try_write() {
                    store.retire_local_overlay_ops_locked(&matching_ops);
                } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let store_bg = Arc::clone(&store);
                    handle.spawn(async move {
                        store_bg.retire_local_overlay_ops(&matching_ops).await;
                    });
                }
            }
            if changed {
                store.auth_read_seq.fetch_add(1, Ordering::AcqRel);
                store.key_snapshots.clear();
            }
        });

        store
    }

    fn clone_handle(&self) -> Self {
        Self {
            // A background flusher handles many unrelated ops. It never owns a request.
            request_hold: None,
            instance_id: self.instance_id.clone(),
            next_op_seq: Arc::clone(&self.next_op_seq),
            db: self.db.clone(),
            cache: Arc::clone(&self.cache),
            hash_secret: self.hash_secret.clone(),
            master_api_key: self.master_api_key.clone(),
            panel_sessions_file: self.panel_sessions_file.clone(),
            panel_session_store_mode: self.panel_session_store_mode,
            panel_admin: self.panel_admin.clone(),
            panel_sessions_cache: Arc::clone(&self.panel_sessions_cache),
            l1_ttl: self.l1_ttl,
            l2_ttl: self.l2_ttl,
            neg_ttl: self.neg_ttl,
            slot_ttl_sec: self.slot_ttl_sec,
            inflight_lease_ms: self.inflight_lease_ms,
            write_behind_enabled: self.write_behind_enabled,
            key_snapshots: Arc::clone(&self.key_snapshots),
            pending_reads: Arc::clone(&self.pending_reads),
            pending_snapshots: Arc::clone(&self.pending_snapshots),
            reservation_lanes: Arc::clone(&self.reservation_lanes),
            pending_overlay: Arc::clone(&self.pending_overlay),
            handed_off_keys: Arc::clone(&self.handed_off_keys),
            local_dirty_queue: Arc::clone(&self.local_dirty_queue),
            pending_recover_keys: Arc::clone(&self.pending_recover_keys),
            local_slots: Arc::clone(&self.local_slots),
            local_rpm: Arc::clone(&self.local_rpm),
            in_flight_flushes: Arc::clone(&self.in_flight_flushes),
            flush_notify: Arc::clone(&self.flush_notify),
            dirty_seq: Arc::clone(&self.dirty_seq),
            overlay_retire_seq: Arc::clone(&self.overlay_retire_seq),
            auth_read_seq: Arc::clone(&self.auth_read_seq),
            l2_stale_until: Arc::clone(&self.l2_stale_until),
            l2_all_stale_until: Arc::clone(&self.l2_all_stale_until),
            billing_ops_table_ready: Arc::clone(&self.billing_ops_table_ready),
            key_read_full_schema: Arc::clone(&self.key_read_full_schema),
            quota_consistency_lock: Arc::clone(&self.quota_consistency_lock),
            post_commit_cache_lock: Arc::clone(&self.post_commit_cache_lock),
            settlements: Arc::clone(&self.settlements),
        }
    }

    fn mark_l2_stale(&self, key_hash: &str) {
        if !key_hash.is_empty() && self.cache.is_redis_configured() {
            self.l2_stale_until
                .insert(key_hash.to_string(), Instant::now() + self.l2_ttl);
        }
    }

    fn mark_all_l2_stale(&self) {
        if self.cache.is_redis_configured() {
            *self.l2_all_stale_until.lock() = Some(Instant::now() + self.l2_ttl);
        }
    }

    fn is_l2_bypassed(&self, key_hash: &str) -> bool {
        let now = Instant::now();
        {
            let mut global = self.l2_all_stale_until.lock();
            if let Some(exp) = *global {
                if exp > now {
                    return true;
                }
                *global = None;
            }
        }
        if let Some(exp) = self.l2_stale_until.get(key_hash) {
            if *exp > now {
                return true;
            }
            drop(exp);
            // A newer mark may have come in since.
            self.l2_stale_until
                .remove_if(key_hash, |_, until| *until <= now);
        }
        false
    }

    pub fn hash_api_key(&self, raw_key: &str) -> String {
        hmac_sha256_hex(self.hash_secret.as_bytes(), raw_key.as_bytes())
    }

    fn auth_wait_budget(&self) -> Duration {
        self.db
            .pool()
            .timeouts()
            .wait
            .unwrap_or_else(|| crate::db::PgPoolOptions::default().wait_timeout)
    }

    async fn checkout_auth<'a, T: Send + Sync>(
        &self,
        group: Option<&'a PendingCheckout<'_, T>>,
        lane: Option<&request_quota::Lane>,
    ) -> Result<
        (
            deadpool_postgres::Client,
            Option<tokio::sync::MutexGuard<'a, ()>>,
            bool,
        ),
        StoreError,
    > {
        let pool = self.db.pool();
        let mut timeouts = pool.timeouts();
        let start = Instant::now();
        let turn = match group {
            Some(group) => Some(
                tokio::time::timeout(self.auth_wait_budget(), group.turn.lock())
                    .await
                    .map_err(|_| {
                        StoreError::Database("authentication checkout budget expired".into())
                    })?,
            ),
            None => None,
        };
        let waited = start.elapsed();
        timeouts.wait = timeouts.wait.map(|w| w.saturating_sub(waited));
        let checkout = Instant::now();
        let (client, donated) = match lane {
            Some(lane) => lane.checkout_snapshot(pool, &timeouts).await?,
            None => (
                pool.timeout_get(&timeouts)
                    .await
                    .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?,
                false,
            ),
        };
        tracing::debug!(target:"gateway_auth::checkout",
            cohort_us=waited.as_micros() as u64, pool_us=checkout.elapsed().as_micros() as u64, donated);
        Ok((client, turn, donated))
    }

    fn overlay_key_hint(&self, hash: &str) -> Option<String> {
        self.handed_off_keys
            .iter()
            .find_map(|entry| (entry.value().as_deref() == Some(hash)).then(|| entry.key().clone()))
    }

    async fn authenticate_with_mvcc_reconcile(
        &self,
        hash: &str,
        cache_key: &str,
        now_ms: u64,
    ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
        // A regular lookup has no applied-op set. Never let its readers join
        // this group, or let arrivals after the snapshot reuse its record.
        let leader =
            match join_checkout(&self.pending_snapshots, hash, self.auth_wait_budget()).await? {
                Checkout::Query(group) => group,
                Checkout::Shared(result) => {
                    tracing::debug!(target:"gateway_auth::mvcc", shared=true);
                    return Ok(result.map(|(rec, pending)| match pending {
                        Some(delta) => Self::apply_accumulated_delta_to_record(rec, &delta, now_ms),
                        None => rec,
                    }));
                }
            };
        let (effective, to_retire) = {
            // A queued pool checkout owns no MVCC snapshot. Keeping a read
            // guard there stalls overlay retirement, sending more requests
            // through reconciliation while the pool is already busy.
            let started = Instant::now();
            // The hint only routes an idle connection. Read credentials by
            // hash and predict the operation set afresh after BEGIN.
            let lane = leader
                .as_ref()
                .and_then(|_| self.overlay_key_hint(hash))
                .and_then(|id| self.reservation_lanes.lane(&id));
            let (mut client, turn, donated) =
                self.checkout_auth(leader.as_ref(), lane.as_deref()).await?;
            let limit = crate::db::LOCKED_QUERY_TIMEOUT;
            // Only a limit which has passed ends this block with an error.
            let read = async {
                let deadline = tokio::time::Instant::now() + limit;
                let ready = ensure_billing_ops_table_pg(&client, &self.billing_ops_table_ready);
                if let Err(err) = tokio::time::timeout_at(deadline, ready).await? {
                    return Ok(Err(err));
                }
                // BEGIN does not establish the repeatable-read snapshot. Keep
                // collecting readers and let settlement retire during this RTT.
                let connected = Instant::now();
                let begin = client
                    .build_transaction()
                    .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
                    .read_only(true)
                    .start();
                let snapshot_tx = match tokio::time::timeout_at(deadline, begin).await? {
                    Ok(snapshot_tx) => snapshot_tx,
                    Err(err) => return Ok(Err(StoreError::Database(err.to_string()))),
                };
                let begun = Instant::now();
                // Somebody else's read may be stuck here. It has its own limit
                // and does not count against this connection.
                let guard = self.quota_consistency_lock.read().await;
                let locked = Instant::now();
                let tx = leader.as_ref().map(PendingCheckout::seal);
                let epoch = self.cache.invalidate_epoch();
                // Retirement waits for this guard, and new readers wait behind it.
                let read = self.load_key_by_hash_with_applied_ops(snapshot_tx, hash);
                let read = tokio::time::timeout(limit, read).await?;
                Ok::<_, tokio::time::error::Elapsed>(
                    read.map(|snapshot| (snapshot, guard, tx, epoch, [connected, begun, locked])),
                )
            }
            .await;
            let Ok(read) = read else {
                drop(deadpool_postgres::Object::take(client));
                return Err(StoreError::Database("authentication read timed out".into()));
            };
            let (snapshot, _r, tx, epoch, [connected, begun, locked]) = read?;
            if !donated
                && snapshot.is_some()
                && let Some(lane) = lane
            {
                lane.offer_snapshot(client);
            } else {
                drop(client);
            }
            drop(turn);
            let Some((rec, applied_op_ids)) = snapshot else {
                if self.cache.invalidate_epoch() == epoch {
                    self.cache.set_neg_cached(hash.to_string(), self.neg_ttl);
                }
                if let Some(tx) = tx {
                    let _ = tx.send(None);
                }
                return Ok(None);
            };
            self.cache.delete_neg_cached(hash);
            tracing::debug!(target:"gateway_auth::mvcc",
                checkout_ready_us=connected.duration_since(started).as_micros() as u64,
                begin_us=begun.duration_since(connected).as_micros() as u64,
                lock_us=locked.duration_since(begun).as_micros() as u64,
                snapshot_us=locked.elapsed().as_micros() as u64);
            let applied_set: std::collections::HashSet<&str> =
                applied_op_ids.iter().map(String::as_str).collect();
            let to_retire: Vec<(String, AccumulatedBillingDelta)> = self
                .pending_overlay
                .get(rec.id.as_str())
                .map(|map| {
                    applied_op_ids
                        .iter()
                        .filter_map(|op_id| {
                            map.get(op_id)
                                .map(|entry| (op_id.clone(), entry.delta.clone()))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let remaining_handed_off =
                self.pending_overlay
                    .get(rec.id.as_str())
                    .is_some_and(|map| {
                        map.iter().any(|(op_id, entry)| {
                            entry.handed_off && !applied_set.contains(op_id.as_str())
                        })
                    });
            if remaining_handed_off && !rec.key_hash.is_empty() {
                self.handed_off_keys
                    .entry(rec.id.to_string())
                    .and_modify(|v| {
                        if v.is_none() {
                            *v = Some(rec.key_hash.to_string());
                        }
                    });
            }
            let delta = self.pending_delta_excluding(rec.id.as_str(), &applied_set);
            if let Some(tx) = tx.filter(|tx| tx.receiver_count() > 0) {
                // Capture overlay exactly once under the retirement guard.
                // Each caller still evaluates sliding windows at its own time.
                let _ = tx.send(Some((rec.clone(), delta.clone())));
            }
            let effective = match delta {
                Some(delta) => Self::apply_accumulated_delta_to_record(rec, &delta, now_ms),
                None => rec,
            };
            self.key_snapshots
                .insert(effective.id.to_string(), effective.clone());
            (effective, to_retire)
        };
        if !to_retire.is_empty() {
            // Redis keeps the record from before the charge until the refresh
            // after the commit. Without the overlay it would show too little usage.
            self.mark_l2_stale(hash);
            self.cache.delete_l1(cache_key);
            self.retire_local_overlay_ops(&to_retire).await;
        }
        Ok(Some(effective))
    }

    async fn load_key_by_hash_with_applied_ops(
        &self,
        tx: deadpool_postgres::Transaction<'_>,
        key_hash: &str,
    ) -> Result<Option<(ApiKeyAuthRecord, Vec<String>)>, StoreError> {
        // This index can be stale after rotation. It only predicts which
        // operation IDs to pipeline, never which credential to authorize.
        let hint = self.overlay_key_hint(key_hash);
        let pending_ids = |id: &str| -> Vec<String> {
            self.pending_overlay
                .get(id)
                .map(|map| map.keys().cloned().collect())
                .unwrap_or_default()
        };
        let predicted = hint.as_deref().map(pending_ids).unwrap_or_default();
        let limit = async {
            tx.batch_execute(crate::db::LIMIT_STATEMENT_SQL)
                .await
                .map_err(|e| StoreError::Database(e.to_string()))
        };
        let ((), record, applied) = tokio::try_join!(
            biased;
            limit,
            load_api_key_pg_with_client_schema(
                &tx,
                key_hash,
                false,
                Some(&self.key_read_full_schema)
            ),
            read_applied_ops(&tx, &predicted)
        )?;
        let Some(rec) = record else {
            let _ = tx.commit().await;
            return Ok(None);
        };
        // Retirement is fenced by the caller, but new deltas may be staged
        // during either read. Recheck the ordered set on this same snapshot.
        let pending = pending_ids(rec.id.as_str());
        let hit = hint.as_deref() == Some(rec.id.as_str()) && predicted == pending;
        // A repeatable-read snapshot cannot change its answer for the
        // intersection. A rotated hash must discard every predicted result.
        let (mut applied_op_ids, missing) = if hit {
            (applied, Vec::new())
        } else if hint.as_deref() == Some(rec.id.as_str()) {
            reconcile_op_ids(&predicted, &pending, applied)
        } else {
            (Vec::new(), pending.clone())
        };
        if !missing.is_empty() {
            applied_op_ids.extend(read_applied_ops(&tx, &missing).await?);
        }
        tracing::debug!(target:"gateway_auth::ops", pipelined=hit && !pending.is_empty(),
            retry=!missing.is_empty() && !predicted.is_empty(), ops=pending.len(), queried_again=missing.len());
        tx.commit()
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        Ok(Some((rec, applied_op_ids)))
    }

    async fn load_key_by_hash_from_db(
        &self,
        key_hash: &str,
    ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
        let started = Instant::now();
        let leader = match join_checkout(&self.pending_reads, key_hash, self.auth_wait_budget())
            .await?
        {
            Checkout::Query(group) => group,
            Checkout::Shared(record) => {
                tracing::debug!(target:"gateway_auth::read", shared=true, wait_us=started.elapsed().as_micros() as u64);
                return Ok(record);
            }
        };
        let (client, turn, _) = self.checkout_auth(leader.as_ref(), None).await?;
        let tx = leader.as_ref().map(PendingCheckout::seal);
        let checked_out = Instant::now();
        let read = load_api_key_pg_with_client_schema(
            &client,
            key_hash,
            false,
            Some(&self.key_read_full_schema),
        );
        let read = tokio::time::timeout(crate::db::LOCKED_QUERY_TIMEOUT, read).await;
        let Ok(record) = read else {
            // Those who joined this read elect one of them for the next try,
            // on another connection.
            crate::db::abandon(client);
            return Err(StoreError::Database("authentication read timed out".into()));
        };
        let record = record?;
        drop(client);
        drop(turn);
        if let Some(tx) = tx
            && tx.receiver_count() != 0
        {
            // Receivers may have cancelled while PG was busy.
            let _ = tx.send(record.clone());
        }
        tracing::debug!(target:"gateway_auth::read", shared=false,
            wait_us=checked_out.duration_since(started).as_micros() as u64,
            query_us=checked_out.elapsed().as_micros() as u64);
        Ok(record)
    }

    pub async fn load_key_by_id_from_db(
        &self,
        key_id: &str,
    ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
        match &self.db {
            StoreDatabase::Postgres(pool) => {
                load_api_key_pg_with_schema(pool, key_id, true, Some(&self.key_read_full_schema))
                    .await
            }
        }
    }
}

#[async_trait]
impl AuthStore for GatewayAuthStore {
    async fn claude_session_known(&self, digest: &str, days: i32) -> Result<bool, StoreError> {
        let db = self
            .db
            .pool()
            .get()
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        db.query_opt(
            "SELECT 1 FROM claude_session_trust WHERE session_digest = $1 AND
             ($2::int = 0 OR last_success_at > statement_timestamp() - make_interval(days => $2))",
            &[&digest, &days],
        )
        .await
        .map(|row| row.is_some())
        .map_err(|e| StoreError::Database(e.to_string()))
    }

    async fn confirm_claude_session(&self, digest: &str, days: i32) -> Result<(), StoreError> {
        let db = self
            .db
            .pool()
            .get()
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        // Expiry is enforced on reads. Bound physical cleanup and never delete a
        // concurrently refreshed row or the row being confirmed by this request.
        db.execute(
            "WITH expired AS (
                DELETE FROM claude_session_trust WHERE session_digest IN (
                    SELECT session_digest FROM claude_session_trust
                    WHERE $2::int > 0 AND session_digest <> $1
                      AND last_success_at <= statement_timestamp() - make_interval(days => $2)
                    ORDER BY last_success_at LIMIT 16 FOR UPDATE SKIP LOCKED
                )
            )
            INSERT INTO claude_session_trust (session_digest) VALUES ($1)
            ON CONFLICT (session_digest) DO UPDATE SET last_success_at =
                GREATEST(claude_session_trust.last_success_at, EXCLUDED.last_success_at)",
            &[&digest, &days],
        )
        .await
        .map_err(|e| StoreError::Database(e.to_string()))?;
        Ok(())
    }

    // Unlimited in a cached snapshot does not prove unlimited in PG. Holds
    // also fence a change to a finite limit with requests already in flight.
    fn requires_request_reservation(&self, key: &ApiKeyAuthRecord) -> bool {
        key.key_mode == crate::KeyMode::Standard && !is_synthetic_auth_key_id(&key.id)
    }

    fn settlement_receipt(&self) -> Option<tokio::sync::watch::Receiver<SettlementOutcome>> {
        self.request_hold
            .as_ref()
            .map(|hold| hold.outcome.subscribe())
    }

    fn has_request_reservation(&self) -> bool {
        self.request_hold.is_some()
    }

    async fn reserve_for_dispatch(
        &self,
        key_id: &str,
        request_id: &str,
        scheduler_id: &str,
        hint_clear: bool,
    ) -> Result<Option<Arc<dyn AuthStore>>, StoreError> {
        // Finished work is never dropped, so new work has to wait instead.
        self.admit(key_id)?;
        let Some((store, db)) = self
            .prepare_dispatch(key_id, request_id, hint_clear, scheduler_id)
            .await?
        else {
            return Ok(None);
        };
        store.arm_request_impl(db, scheduler_id).await?;
        tracing::debug!(target: "gateway_dispatch::dispatch_armed", %request_id);
        Ok(Some(Arc::new(store)))
    }

    async fn reserve_request_quota(
        &self,
        key_id: &str,
        request_id: &str,
    ) -> Result<Option<Arc<dyn AuthStore>>, StoreError> {
        self.reserve_for_dispatch(key_id, request_id, request_id, false)
            .await
    }

    async fn reserve_after_admission(
        &self,
        key_id: &str,
        request_id: &str,
        hint_clear: bool,
    ) -> Result<Option<Arc<dyn AuthStore>>, StoreError> {
        self.reserve_for_dispatch(key_id, request_id, request_id, hint_clear)
            .await
    }

    async fn admit_ingress(
        &self,
        key: &ApiKeyAuthRecord,
        now_ms: u64,
        request_id: &str,
    ) -> Result<(RpmCheckResult, Option<ConcurrencyPermit>), StoreError> {
        self.admit_ingress_impl(key, now_ms, request_id).await
    }

    fn image_billing_pool(&self) -> Option<&crate::PgPool> {
        Some(self.db.pool())
    }

    async fn authenticate_api_key(
        &self,
        raw_key: &str,
    ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
        if raw_key.is_empty() {
            return Ok(None);
        }
        let now_ms = current_time_ms();

        // 0. Synthetic auth parity (`src/server.mjs` `requireAuthAsync`):
        //    Panel session tokens (`kin-panel-*` from `redis-state` -> PG `panel_sessions` ->
        //    legacy `data/panel-sessions.json`, validated fail-closed against `users` / env-admin)
        //    and Master env API key (`VM2API_API_KEY` / `KIN_API_KEY`) bypass `api_keys` cache.
        if raw_key.starts_with(PANEL_TOKEN_PREFIX) {
            if let Some(panel_rec) = self.verify_panel_session(raw_key, now_ms).await {
                return Ok(Some(panel_rec));
            }
            return Ok(self.verify_master_api_key(raw_key));
        }
        if let Some(master_rec) = self.verify_master_api_key(raw_key) {
            return Ok(Some(master_rec));
        }

        let hash = self.hash_api_key(raw_key);
        let cache_key = format!("{}{}", APIKEY_AUTH_PREFIX, hash);

        if self.has_handed_off_ops_for_hash(&hash) {
            return self
                .authenticate_with_mvcc_reconcile(&hash, &cache_key, now_ms)
                .await;
        }

        for _attempt in 0..4usize {
            let ret_before = self.overlay_retire_seq.load(Ordering::Acquire);
            let auth_before = self.auth_read_seq.load(Ordering::Acquire);
            let mut l1_ep_before = self.cache.invalidate_epoch();
            if (ret_before & 1) == 1 {
                tokio::task::yield_now().await;
                continue;
            }
            let bypass_l2 = self.is_l2_bypassed(&hash);
            let stale_before = self.l2_stale_until.get(&hash).map(|until| *until);
            let force_db = _attempt >= 2 || bypass_l2;
            let mut baseline_opt: Option<ApiKeyAuthRecord> = None;
            let mut from_db = false;

            if !force_db {
                // 1. Positive L1 cache
                if let Some(raw_json) = self.cache.get_l1_raw(&cache_key) {
                    if let Some(rec) = decode_cached_api_key(&raw_json) {
                        baseline_opt = Some(rec);
                    } else {
                        self.cache.delete_l1(&cache_key);
                    }
                }
                // 2. Bounded L1 negative cache
                if baseline_opt.is_none() && self.cache.is_neg_cached(&hash) {
                    if (self.overlay_retire_seq.load(Ordering::Acquire) & 1) == 0
                        && self.overlay_retire_seq.load(Ordering::Acquire) == ret_before
                        && self.auth_read_seq.load(Ordering::Acquire) == auth_before
                    {
                        return Ok(None);
                    }
                    tokio::task::yield_now().await;
                    continue;
                }
                // 3. L2 Redis (skipped when L2 invalidation failed and is marked stale)
                if baseline_opt.is_none() && self.cache.has_redis() && !bypass_l2 {
                    if let Some(val) = self
                        .cache
                        .get::<serde_json::Value>(
                            &cache_key,
                            &[APIKEY_DOMAIN_PREFIX, APIKEY_AUTH_PREFIX],
                            self.l1_ttl,
                        )
                        .await
                    {
                        if let Some(rec) = decode_cached_api_key_value(&val) {
                            baseline_opt = Some(rec);
                        } else {
                            let _ = self
                                .cache
                                .invalidate_key_checked(
                                    &cache_key,
                                    &[APIKEY_DOMAIN_PREFIX, APIKEY_AUTH_PREFIX],
                                )
                                .await;
                        }
                    }
                }
            }

            // 4. Authoritative DB lookup (PG18 pool)
            let mut l2_ver_before = None;
            let baseline = match baseline_opt {
                Some(rec) if rec.key_mode == crate::models::KeyMode::Standard => rec,
                _ => {
                    from_db = true;
                    // A flush may have started during L2. A bare key lookup
                    // would then be discarded immediately. Join only a new
                    // or still-open snapshot, never reuse a completed one.
                    if self.has_handed_off_ops_for_hash(&hash)
                        || self
                            .pending_snapshots
                            .lock()
                            .get(&hash)
                            .is_some_and(|slot| slot.collecting.is_some())
                    {
                        tracing::debug!(target:"gateway_auth::miss", reconcile=true);
                        break;
                    }
                    l1_ep_before = self.cache.invalidate_epoch();
                    l2_ver_before = self
                        .cache
                        .read_key_version(&cache_key, &[APIKEY_DOMAIN_PREFIX, APIKEY_AUTH_PREFIX])
                        .await;
                    let Some(rec) = self.load_key_by_hash_from_db(&hash).await? else {
                        self.cache.set_neg_cached(hash, self.neg_ttl);
                        return Ok(None);
                    };
                    self.cache.delete_neg_cached(&hash);
                    rec
                }
            };

            let effective = self.apply_overlay_to_record(baseline.clone(), now_ms);
            let ret_after = self.overlay_retire_seq.load(Ordering::Acquire);
            let auth_after = self.auth_read_seq.load(Ordering::Acquire);
            let consistent =
                (ret_after & 1) == 0 && ret_after == ret_before && auth_after == auth_before;

            if self.has_handed_off_ops_for_hash(&hash) {
                return self
                    .authenticate_with_mvcc_reconcile(&hash, &cache_key, now_ms)
                    .await;
            }
            if consistent {
                if from_db && baseline.key_mode == crate::models::KeyMode::Standard {
                    let wrapped = VersionedCacheEnvelope {
                        v: CACHE_SCHEMA_VERSION,
                        data: baseline,
                    };
                    match self
                        .cache
                        .set_checked_if_epoch_and_gen(
                            &cache_key,
                            &wrapped,
                            self.l1_ttl,
                            self.l2_ttl,
                            &[APIKEY_DOMAIN_PREFIX, APIKEY_AUTH_PREFIX],
                            l1_ep_before,
                            l2_ver_before.as_ref(),
                        )
                        .await
                    {
                        CheckedSetOutcome::Written => {
                            if self.overlay_retire_seq.load(Ordering::Acquire) == ret_before
                                && self.auth_read_seq.load(Ordering::Acquire) == auth_before
                            {
                                // A newer mark is about a charge this read may have missed.
                                self.l2_stale_until
                                    .remove_if(&hash, |_, until| Some(*until) == stale_before);
                            } else {
                                let l2_ok = self
                                    .cache
                                    .invalidate_key_checked(
                                        &cache_key,
                                        &[APIKEY_DOMAIN_PREFIX, APIKEY_AUTH_PREFIX],
                                    )
                                    .await;
                                if !l2_ok {
                                    self.mark_l2_stale(&hash);
                                    self.cache
                                        .publish_invalidation_payload(
                                            std::slice::from_ref(&cache_key),
                                            &[],
                                            std::slice::from_ref(&cache_key),
                                            false,
                                            &[],
                                            Some(&self.db),
                                        )
                                        .await;
                                }
                            }
                        }
                        CheckedSetOutcome::StaleGeneration => {}
                        CheckedSetOutcome::RedisUnavailable => {
                            self.mark_l2_stale(&hash);
                        }
                    }
                }
                self.key_snapshots
                    .insert(effective.id.to_string(), effective.clone());
                return Ok(Some(effective));
            }
            // A PG baseline that raced with a settlement needs the applied-op
            // set. Repeating bare reads here amplified hot-key pool pressure.
            if from_db {
                break;
            }
            tokio::task::yield_now().await;
        }

        // All lock-free attempts raced with concurrent overlay retirement or cache invalidation:
        // reconcile against an authoritative REPEATABLE READ PG snapshot with pending_overlay op_ids.
        return self
            .authenticate_with_mvcc_reconcile(&hash, &cache_key, now_ms)
            .await;
    }

    async fn acquire_concurrency(
        &self,
        key_id: &str,
        max: u32,
    ) -> Result<ConcurrencyPermit, StoreError> {
        self.acquire_key_and_user_concurrency(key_id, max, None, 0)
            .await
    }

    async fn acquire_key_and_user_concurrency(
        &self,
        key_id: &str,
        key_max: u32,
        user_id: Option<&str>,
        user_max: u32,
    ) -> Result<ConcurrencyPermit, StoreError> {
        #[cfg(test)]
        {
            self.acquire_key_and_user_concurrency_inner(key_id, key_max, user_id, user_max, None)
                .await
        }
        #[cfg(not(test))]
        {
            self.acquire_key_and_user_concurrency_inner(key_id, key_max, user_id, user_max)
                .await
        }
    }

    async fn check_and_incr_rpm(
        &self,
        key_id: &str,
        limit: u32,
        now_ms: u64,
    ) -> Result<RpmCheckResult, StoreError> {
        self.check_and_incr_rpm_impl(key_id, limit, now_ms).await
    }

    async fn peek_rpm_count(&self, key_id: &str, now_ms: u64) -> u32 {
        self.peek_rpm_count_impl(key_id, now_ms).await
    }

    async fn check_rpm_peek(
        &self,
        key_id: &str,
        limit: u32,
        now_ms: u64,
    ) -> Result<RpmCheckResult, StoreError> {
        self.check_rpm_peek_impl(key_id, limit, now_ms).await
    }

    async fn rollback_rpm(&self, key_id: &str, reset_at_ms: u64) {
        self.rollback_rpm_impl(key_id, reset_at_ms).await;
    }

    async fn rollback_rpm_reservation(&self, key_id: &str, reservation: RpmReservation) {
        self.rollback_rpm_reservation_impl(key_id, reservation)
            .await;
    }

    async fn active_concurrency_counts(
        &self,
        key_id: &str,
        user_id: Option<&str>,
    ) -> (usize, usize) {
        self.active_concurrency_counts_impl(key_id, user_id).await
    }

    async fn key_usage_periods(
        &self,
        key_id: &str,
        periods: &[KeyUsagePeriodSpec],
    ) -> Result<BTreeMap<String, KeyUsagePeriodBucket>, StoreError> {
        let mut sorted: Vec<KeyUsagePeriodSpec> = periods.to_vec();
        sorted.sort_by(|a, b| b.since.cmp(&a.since));
        if key_id.is_empty() || sorted.is_empty() {
            return Ok(BTreeMap::new());
        }
        let raw_rows = match &self.db {
            StoreDatabase::Postgres(pool) => {
                query_key_usage_periods_pg(pool, key_id, &sorted).await?
            }
        };
        Ok(fold_key_period_rows(&sorted, &raw_rows))
    }

    async fn key_recent_requests(
        &self,
        key_id: &str,
        limit: usize,
        before: Option<&KeyRecentCursor>,
    ) -> Result<KeyRecentRequestsPage, StoreError> {
        if key_id.is_empty() {
            return Ok(KeyRecentRequestsPage::default());
        }
        let n = limit.clamp(1, KEY_SELF_RECENT_MAX);
        match &self.db {
            StoreDatabase::Postgres(pool) => {
                query_key_recent_requests_pg(pool, key_id, n, before).await
            }
        }
    }

    async fn image_model_policies(
        &self,
    ) -> Result<(Option<serde_json::Value>, Option<serde_json::Value>), StoreError> {
        let StoreDatabase::Postgres(pool) = &self.db;
        let client = pool
            .get()
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        let row = client.query_one("SELECT (SELECT value::jsonb FROM settings WHERE key='gpt_model_policy'), (SELECT value::jsonb FROM settings WHERE key='gemini_model_policy')", &[])
            .await.map_err(|_| StoreError::Database("Cannot read image model policies".into()))?;
        Ok((row.get(0), row.get(1)))
    }

    async fn read_setting_json(&self, key: &str) -> Result<Option<serde_json::Value>, StoreError> {
        let key_s = key.trim();
        if key_s.is_empty() {
            return Ok(None);
        }
        match &self.db {
            StoreDatabase::Postgres(pool) => {
                let client = pool
                    .get()
                    .await
                    .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
                let row = client
                    .query_opt(
                        "SELECT value FROM settings WHERE key = $1::text LIMIT 1",
                        &[&key_s],
                    )
                    .await
                    .map_err(|e| StoreError::Database(e.to_string()))?;
                Ok(row.and_then(|r| {
                    let s: String = r.get(0);
                    serde_json::from_str::<serde_json::Value>(&s).ok()
                }))
            }
        }
    }

    async fn load_account_extra_json(
        &self,
        account_id: Option<&str>,
        vm_id: Option<&str>,
    ) -> Result<Option<serde_json::Value>, StoreError> {
        let aid = account_id.map(str::trim).filter(|s| !s.is_empty());
        let vid = vm_id.map(str::trim).filter(|s| !s.is_empty());
        if aid.is_none() && vid.is_none() {
            return Ok(None);
        }
        match &self.db {
            StoreDatabase::Postgres(pool) => {
                let client = pool
                    .get()
                    .await
                    .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
                // A VM may retain rows for previous organizations. Only consider the
                // current subscription and its pre-upgrade account row, in that order.
                if let (Some(key), Some(vm)) = (aid, vid)
                    && let Some((uuid, org)) = vm2_schedcfg::claude::scoped_identity(key)
                {
                    let row = client
                        .query_opt(
                            "SELECT id, vm_id, extra FROM accounts \
                             WHERE id IN ($1::text, $2::text) AND deleted_at IS NULL \
                             ORDER BY (id = $1::text) DESC LIMIT 1",
                            &[&key, &uuid],
                        )
                        .await
                        .map_err(|e| StoreError::Database(e.to_string()))?;
                    return Ok(row.and_then(|r| {
                        let raw = r.get::<_, Option<&str>>("extra")?;
                        let mut extra = serde_json::from_str::<serde_json::Value>(raw).ok()?;
                        if r.get::<_, &str>("id") == uuid {
                            let legacy = extra.as_object_mut()?;
                            let bound = r.get::<_, Option<&str>>("vm_id");
                            legacy.insert("vm_id".into(), serde_json::json!(bound));
                            if !vm2_schedcfg::claude::legacy_matches(legacy, org, vm) {
                                return None;
                            }
                        }
                        Some(extra)
                    }));
                }
                let row = if let Some(a) = aid {
                    client
                        .query_opt(
                            "SELECT extra FROM accounts WHERE id = $1::text AND deleted_at IS NULL LIMIT 1",
                            &[&a],
                        )
                        .await
                        .map_err(|e| StoreError::Database(e.to_string()))?
                } else {
                    None
                };
                let row = match row {
                    Some(r) => Some(r),
                    None => {
                        if let Some(v) = vid {
                            client
                                .query_opt(
                                    "SELECT extra FROM accounts WHERE vm_id = $1::text AND deleted_at IS NULL LIMIT 1",
                                    &[&v],
                                )
                                .await
                                .map_err(|e| StoreError::Database(e.to_string()))?
                        } else {
                            None
                        }
                    }
                };
                Ok(row.and_then(|r| {
                    let s: String = r.get(0);
                    serde_json::from_str::<serde_json::Value>(&s).ok()
                }))
            }
        }
    }

    fn stage_billing_overlay(&self, delta: &BillingDelta) -> bool {
        self.stage_billing_overlay_impl(delta)
    }

    async fn record_billing_delta(&self, delta: BillingDelta) -> Result<(), StoreError> {
        let staged = self.stage_billing_overlay(&delta);
        self.record_billing_delta_with_stage(delta, staged).await
    }

    async fn record_billing_delta_with_stage(
        &self,
        delta: BillingDelta,
        already_staged: bool,
    ) -> Result<(), StoreError> {
        self.record_billing_delta_with_stage_impl(delta, already_staged)
            .await
    }
}

// Both input sets are ordered keys from the per-key overlay BTreeMap.
fn reconcile_op_ids(
    predicted: &[String],
    pending: &[String],
    mut applied: Vec<String>,
) -> (Vec<String>, Vec<String>) {
    applied.retain(|id| pending.binary_search(id).is_ok());
    let missing = pending
        .iter()
        .filter(|id| predicted.binary_search(id).is_err())
        .cloned()
        .collect();
    (applied, missing)
}

async fn read_applied_ops(
    tx: &deadpool_postgres::Transaction<'_>,
    ids: &[String],
) -> Result<Vec<String>, StoreError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let stmt = tx
        .prepare_cached("SELECT op_id FROM billing_applied_ops WHERE op_id = ANY($1::text[])")
        .await
        .map_err(|e| StoreError::Database(e.to_string()))?;
    tx.query(&stmt, &[&ids])
        .await
        .map(|rows| rows.into_iter().map(|r| r.get(0)).collect())
        .map_err(|e| StoreError::Database(e.to_string()))
}

fn decode_cached_api_key(raw_json: &str) -> Option<ApiKeyAuthRecord> {
    let val: serde_json::Value = serde_json::from_str(raw_json).ok()?;
    decode_cached_api_key_value(&val)
}

fn decode_cached_api_key_value(val: &serde_json::Value) -> Option<ApiKeyAuthRecord> {
    if val.get("v")?.as_u64()? != u64::from(CACHE_SCHEMA_VERSION) {
        return None;
    }
    let record: ApiKeyAuthRecord = serde_json::from_value(val.get("data")?.clone()).ok()?;
    record.valid_key_policy().then_some(record)
}

#[test]
fn auth_cache_requires_v4_and_explicit_consistent_mode() {
    use serde_json::json;
    let mut data = json!(ApiKeyAuthRecord::default());
    assert!(decode_cached_api_key_value(&json!({"v":4,"data":data})).is_some());
    assert!(decode_cached_api_key_value(&json!({"v":3,"data":data})).is_none());
    assert!(decode_cached_api_key_value(&json!({"v":2,"data":data})).is_none());
    assert!(decode_cached_api_key_value(&json!({"v":1,"data":data})).is_none());
    assert!(decode_cached_api_key_value(&data).is_none());
    data.as_object_mut().unwrap().remove("key_mode");
    assert!(decode_cached_api_key_value(&json!({"v":4,"data":data})).is_none());
    for mode in ["unknown", "image_only"] {
        data["key_mode"] = json!(mode);
        assert!(decode_cached_api_key_value(&json!({"v":4,"data":data})).is_none());
    }
    let mut bad_scoped = json!(ApiKeyAuthRecord::default());
    bad_scoped["tier_policy"] = json!({"access_mode":"scoped","default_pool_id":"pool-a"});
    assert!(decode_cached_api_key_value(&json!({"v":4,"data":bad_scoped})).is_none());
}

#[cfg(test)]
#[path = "auth/tests/master_panel_auth.rs"]
mod master_panel_auth_tests;

#[cfg(test)]
#[path = "auth/tests/atomic_window.rs"]
mod atomic_window_tests;

#[cfg(test)]
#[path = "auth/tests/request_quota.rs"]
mod request_quota_tests;

#[cfg(test)]
#[tokio::test]
async fn foreign_session_trust_survives_restart_refreshes_and_expires() {
    use crate::{GatewayCacheConfig, db::test_pg::IsolatedPgSchema};
    let Some(pg) = IsolatedPgSchema::open("sessiontrust", 4).await else {
        return;
    };
    let db = pg.pool.get().await.unwrap();
    db.batch_execute("CREATE TABLE scheduler_pools (id TEXT PRIMARY KEY)")
        .await
        .unwrap();
    db.batch_execute(include_str!(
        "../../../../migrations/060_claude_session_trust.sql"
    ))
    .await
    .unwrap();
    let open = || {
        GatewayAuthStore::new(
            pg.db(),
            Arc::new(GatewayCache::new(GatewayCacheConfig::default())),
            AuthStoreConfig::default(),
        )
    };
    assert!(!open().claude_session_known("a", 0).await.unwrap());
    open().confirm_claude_session("a", 30).await.unwrap();
    assert!(open().claude_session_known("a", 30).await.unwrap());
    db.execute(
        "UPDATE claude_session_trust SET last_success_at = now() - interval '31 days'",
        &[],
    )
    .await
    .unwrap();
    assert!(!open().claude_session_known("a", 30).await.unwrap());
    assert!(open().claude_session_known("a", 0).await.unwrap());
    open().confirm_claude_session("a", 30).await.unwrap();
    assert!(open().claude_session_known("a", 30).await.unwrap());
    db.execute(
        "UPDATE claude_session_trust SET last_success_at = now() - interval '31 days'",
        &[],
    )
    .await
    .unwrap();
    open().confirm_claude_session("b", 30).await.unwrap();
    assert!(!open().claude_session_known("a", 0).await.unwrap());
    drop(db);
    pg.cleanup().await;
}
