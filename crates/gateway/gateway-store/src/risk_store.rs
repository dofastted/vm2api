use crate::auth::{current_time_ms, ms_to_iso, parse_iso_to_ms};
use crate::cache::GatewayCache;
use crate::crypto::sha256_hex;
use crate::db::StoreDatabase;
use crate::error::StoreError;
use crate::models::{
    BanRecord, RefusalPolicySnapshot, RiskDynamicRuleRecord, RiskPrincipal, UpsertDynamicRuleInput,
    ViolationEvent,
};
use crate::traits::RiskDataStore;
use arc_swap::ArcSwap;
use async_trait::async_trait;
use compact_str::CompactString;
use dashmap::DashMap;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;
use tokio_postgres::error::SqlState;

pub const REFUSAL_POLICY_SETTING_KEYS: &[&str] = &[
    "refusal_guard_enabled",
    "refusal_similarity_enabled",
    "refusal_similarity",
    "refusal_device_block_enabled",
    "refusal_session_block_enabled",
    "refusal_gemini_429_block_enabled",
    "refusal_upstream_400_block_enabled",
    "risk_audit_policy",
];

pub const DISTILL_RULES_SETTING_KEY: &str = "distill_rules";
pub const JEV_INTERCEPT_SETTING_KEY: &str = "jev_intercept";

pub const DEFAULT_BAN_STEPS_MIN: &[u64] = &[10, 30, 1440, 0];

fn step_expires_at_ms(steps: &[u64], violations: u32, now_ms: u64) -> Option<u64> {
    if steps.is_empty() {
        return None;
    }
    let step_idx = (violations as usize)
        .saturating_sub(1)
        .min(steps.len().saturating_sub(1));
    let minutes = steps[step_idx];
    (minutes > 0).then(|| now_ms + minutes * 60_000)
}

mod refusal_lift;
use refusal_lift::lock_ban_row;

const DEFAULT_SNAPSHOT_REFRESH_INTERVAL_MS: u64 = 15_000;
const DEFAULT_SNAPSHOT_REFRESH_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_REFRESH_FAILURE_COOLDOWN_MS: u64 = 10_000;
const DEFAULT_BAN_HIT_TIMEOUT_MS: u64 = 500;
const DEFAULT_BAN_HIT_BACKOFF_BASE_MS: u64 = 2_000;
const MAX_BAN_HIT_BACKOFF_MS: u64 = 30_000;
const MAX_PENDING_BAN_HITS: usize = 512;
const MAX_BAN_HIT_DRAIN_BATCH: usize = 8;
const MAX_FAILURE_CATCHUPS: u32 = 2;
const MIN_DEGRADED_REQUEST_WAIT_MS: u64 = 80;
const MAX_DEGRADED_REQUEST_WAIT_MS: u64 = 150;
const REFRESH_WARN_LOG_INTERVAL: Duration = Duration::from_secs(30);

pub const CHUNK_GUARD_TTL_MS: u64 = 30 * 60_000;

pub const REFUSAL_GUARD_TTL_MS: i64 = 24 * 60 * 60_000;

pub fn chunk_guard_expires_at_ms(occurred_at_ms: u64) -> i64 {
    occurred_at_ms
        .saturating_add(CHUNK_GUARD_TTL_MS)
        .min(i64::MAX as u64) as i64
}

pub fn risk_subject_key(principal: &str, kind: &str, value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let json = serde_json::to_string(&(principal, kind, trimmed)).ok()?;
    Some(format!("risk:{}", sha256_hex(json.as_bytes())))
}

pub fn canonical_principal_id(p: &RiskPrincipal) -> CompactString {
    if let Some(owner) = p
        .owner_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "__platform__")
    {
        if owner.starts_with("user:") || owner.starts_with("key:") || owner == "platform" {
            return CompactString::from(owner);
        }
        return CompactString::from(format!("user:{owner}"));
    }
    if let Some(key) = p
        .api_key_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if key.starts_with("key:") || key.starts_with("user:") || key == "platform" {
            return CompactString::from(key);
        }
        return CompactString::from(format!("key:{key}"));
    }
    CompactString::const_new("platform")
}

fn legacy_principal_id(p: &RiskPrincipal) -> &str {
    p.owner_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            p.api_key_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("")
}

fn parse_snapshot_ban_steps(settings: &BTreeMap<String, serde_json::Value>) -> Option<Vec<u64>> {
    let arr = settings
        .get("risk_audit_policy")
        .and_then(|v| v.get("ban_steps"))
        .and_then(|v| v.as_array())?;
    if arr.is_empty() || arr.len() > 10 {
        return None;
    }
    let mut out = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let mins = item
            .as_u64()
            .or_else(|| item.as_i64().filter(|&n| n >= 0).map(|n| n as u64))?;
        if mins > 525_600 {
            return None;
        }
        if mins == 0 {
            if idx + 1 < arr.len() {
                return None;
            }
        } else if idx > 0 && mins < out[idx - 1] {
            return None;
        }
        out.push(mins);
    }
    Some(out)
}

#[derive(Clone, Debug)]
pub struct RiskStoreConfig {
    pub refresh_interval: Duration,
    pub refresh_timeout: Duration,
    pub refresh_failure_cooldown: Duration,
    pub ban_hit_failure_backoff: Duration,
    pub ban_steps_min: Vec<u64>,
    pub distill_rules_root: Option<std::path::PathBuf>,
}

impl Default for RiskStoreConfig {
    fn default() -> Self {
        Self {
            refresh_interval: Duration::from_millis(DEFAULT_SNAPSHOT_REFRESH_INTERVAL_MS),
            refresh_timeout: Duration::from_millis(DEFAULT_SNAPSHOT_REFRESH_TIMEOUT_MS),
            refresh_failure_cooldown: Duration::from_millis(DEFAULT_REFRESH_FAILURE_COOLDOWN_MS),
            ban_hit_failure_backoff: Duration::from_millis(DEFAULT_BAN_HIT_BACKOFF_BASE_MS),
            ban_steps_min: DEFAULT_BAN_STEPS_MIN.to_vec(),
            distill_rules_root: None,
        }
    }
}

fn load_disk_distill_rules(root: &std::path::Path) -> Option<Vec<serde_json::Value>> {
    for rel in ["config/distill-rules.json", "src/config/distill-rules.json"] {
        let path = root.join(rel);
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw) {
                return Some(parse_distill_rules(parsed));
            }
        }
    }
    None
}

#[cfg(test)]
struct RefreshPause {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

const MAX_STALE_REFRESH_RETRIES: usize = 4;

#[derive(Default)]
struct BanCacheSyncState {
    ban_write_epoch: u64,
    invalidation_epoch: u64,
    pending_local_device_bans: HashMap<String, (u64, BanRecord)>,
}

#[derive(Default)]
struct RefreshCoordState {
    ticket: u64,
    last_applied_ticket: u64,
    last_failed_ticket: u64,
    last_failure_msg: String,
    cooldown_until: Option<tokio::time::Instant>,
    consecutive_failures: u32,
    failure_catchups_used: u32,
    degraded_probe_epoch: u64,
    next_degraded_probe_at: Option<tokio::time::Instant>,
    last_warn_at: Option<tokio::time::Instant>,
    last_warn_key: String,
    suppressed_warns: u64,
}

#[derive(Default)]
struct BanHitState {
    flushing: bool,
    backoff_until: Option<tokio::time::Instant>,
    consecutive_failures: u32,
    pending: HashMap<(bool, String), (i64, u64)>,
}

struct StagedLoad {
    loaded: LoadedRiskState,
    snap: Arc<RefusalPolicySnapshot>,
    batch_ticket: u64,
    ban_epoch_before: u64,
    inv_epoch_before: u64,
}

enum ApplyLoadedOutcome {
    Clean,
    MergedNeedsCatchup,
    Retry(LoadedRiskState),
}

struct BanHitFlushGuard<'a>(&'a parking_lot::Mutex<BanHitState>);

impl Drop for BanHitFlushGuard<'_> {
    fn drop(&mut self) {
        self.0.lock().flushing = false;
    }
}

fn replace_dashmap<V>(map: &DashMap<String, V>, entries: impl IntoIterator<Item = (String, V)>) {
    let mut keep = HashSet::new();
    for (k, v) in entries {
        keep.insert(k.clone());
        map.insert(k, v);
    }
    map.retain(|k, _| keep.contains(k));
}

pub struct RiskSnapshotStore {
    db: StoreDatabase,
    cache: Arc<GatewayCache>,
    snapshot: Arc<ArcSwap<RefusalPolicySnapshot>>,
    refresh_timeout: Duration,
    refresh_failure_cooldown: Duration,
    ban_hit_failure_backoff: Duration,
    ban_steps_min: Vec<u64>,
    distill_rules_root: Option<std::path::PathBuf>,
    device_bans: Arc<DashMap<String, BanRecord>>,
    session_bans: Arc<DashMap<String, BanRecord>>,
    device_aliases: Arc<DashMap<String, String>>,
    bans_warm: Arc<AtomicBool>,
    ban_journal: parking_lot::Mutex<refusal_lift::BanJournal>,
    refresh_lock: tokio::sync::Mutex<()>,
    ban_cache_sync: parking_lot::Mutex<BanCacheSyncState>,
    refresh_coord: parking_lot::Mutex<RefreshCoordState>,
    ban_hit_state: parking_lot::Mutex<BanHitState>,
    catchup_scheduled: AtomicBool,
    self_weak: OnceLock<Weak<Self>>,
    closed: Arc<AtomicBool>,
    last_snapshot_ms: AtomicU64,
    #[cfg(test)]
    load_count: AtomicU64,
    #[cfg(test)]
    ban_hit_abandon_count: AtomicU64,
    #[cfg(test)]
    after_load_pause: parking_lot::Mutex<std::collections::VecDeque<RefreshPause>>,
    #[cfg(test)]
    before_apply_pause: parking_lot::Mutex<std::collections::VecDeque<RefreshPause>>,
    #[cfg(test)]
    refresh_waiter_entered: parking_lot::Mutex<Option<Arc<tokio::sync::Notify>>>,
}

impl RiskSnapshotStore {
    pub fn new(db: StoreDatabase, cache: Arc<GatewayCache>, config: RiskStoreConfig) -> Arc<Self> {
        let store = Arc::new(Self {
            db,
            cache: Arc::clone(&cache),
            snapshot: Arc::new(ArcSwap::from_pointee(RefusalPolicySnapshot {
                settings: BTreeMap::new(),
                refusal_guards: Vec::new(),
                distill_rules: Vec::new(),
                jev_config: serde_json::Value::Null,
                dynamic_rules: Vec::new(),
                loaded_at_ms: 0,
            })),
            refresh_timeout: if config.refresh_timeout.is_zero() {
                Duration::from_millis(DEFAULT_SNAPSHOT_REFRESH_TIMEOUT_MS)
            } else {
                config.refresh_timeout
            },
            refresh_failure_cooldown: if config.refresh_failure_cooldown.is_zero() {
                Duration::from_millis(DEFAULT_REFRESH_FAILURE_COOLDOWN_MS)
            } else {
                config.refresh_failure_cooldown
            },
            ban_hit_failure_backoff: if config.ban_hit_failure_backoff.is_zero() {
                Duration::from_millis(DEFAULT_BAN_HIT_BACKOFF_BASE_MS)
            } else {
                config.ban_hit_failure_backoff
            },
            ban_steps_min: if config.ban_steps_min.is_empty() {
                DEFAULT_BAN_STEPS_MIN.to_vec()
            } else {
                config.ban_steps_min
            },
            distill_rules_root: config.distill_rules_root,
            device_bans: Arc::new(DashMap::new()),
            session_bans: Arc::new(DashMap::new()),
            device_aliases: Arc::new(DashMap::new()),
            bans_warm: Arc::new(AtomicBool::new(false)),
            ban_journal: Default::default(),
            refresh_lock: tokio::sync::Mutex::new(()),
            ban_cache_sync: parking_lot::Mutex::new(BanCacheSyncState::default()),
            refresh_coord: parking_lot::Mutex::new(RefreshCoordState::default()),
            ban_hit_state: parking_lot::Mutex::new(BanHitState::default()),
            catchup_scheduled: AtomicBool::new(false),
            self_weak: OnceLock::new(),
            closed: Arc::new(AtomicBool::new(false)),
            last_snapshot_ms: AtomicU64::new(0),
            #[cfg(test)]
            load_count: AtomicU64::new(0),
            #[cfg(test)]
            ban_hit_abandon_count: AtomicU64::new(0),
            #[cfg(test)]
            after_load_pause: parking_lot::Mutex::new(std::collections::VecDeque::new()),
            #[cfg(test)]
            before_apply_pause: parking_lot::Mutex::new(std::collections::VecDeque::new()),
            #[cfg(test)]
            refresh_waiter_entered: parking_lot::Mutex::new(None),
        });

        let weak = Arc::downgrade(&store);
        let _ = store.self_weak.set(weak.clone());
        cache.register_listener(move |prefixes, reason| {
            if reason == Some("self_record_violation") {
                return;
            }
            let has_risk = prefixes.iter().any(|p| p.starts_with("risk:"));
            let has_entity = prefixes.iter().any(|p| p.starts_with("entity:"));
            if !has_risk && !has_entity {
                return;
            }
            if let Some(s) = weak.upgrade() {
                if has_risk {
                    let is_local_write =
                        matches!(reason, Some("local_risk_write") | Some("legitimate_unban"));
                    s.invalidate_local_caches();
                    if s.should_spawn_risk_invalidation_refresh(is_local_write) {
                        if let Ok(rt) = tokio::runtime::Handle::try_current() {
                            rt.spawn(async move {
                                let _ = s.refresh_all().await;
                            });
                        }
                    }
                } else {
                    s.mark_stale_without_clearing_cooldown();
                    if !s.is_in_refresh_cooldown() {
                        if let Ok(rt) = tokio::runtime::Handle::try_current() {
                            rt.spawn(async move {
                                let _ = s.refresh_all().await;
                            });
                        }
                    }
                }
            }
        });

        if tokio::runtime::Handle::try_current().is_ok() && !config.refresh_interval.is_zero() {
            let weak_bg = Arc::downgrade(&store);
            let interval = config.refresh_interval.max(Duration::from_millis(100));
            tokio::spawn(async move {
                let start = tokio::time::Instant::now() + interval;
                let mut ticker = tokio::time::interval_at(start, interval);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    ticker.tick().await;
                    let Some(s) = weak_bg.upgrade() else {
                        break;
                    };
                    if s.closed.load(Ordering::Acquire) {
                        break;
                    }
                    let _ = s.refresh_all().await;
                }
            });
        }

        store
    }

    pub fn invalidate_local_caches(&self) {
        let inv_epoch = self.mark_stale_without_clearing_cooldown();
        let mut coord = self.refresh_coord.lock();
        coord.degraded_probe_epoch = inv_epoch;
    }

    fn mark_stale_without_clearing_cooldown(&self) -> u64 {
        let mut sync = self.ban_cache_sync.lock();
        sync.invalidation_epoch = sync.invalidation_epoch.wrapping_add(1);
        let epoch = sync.invalidation_epoch;
        self.bans_warm.store(false, Ordering::Release);
        epoch
    }

    fn should_spawn_risk_invalidation_refresh(&self, is_local_write: bool) -> bool {
        let now = tokio::time::Instant::now();
        let coord = self.refresh_coord.lock();
        if coord.consecutive_failures == 0 {
            return true;
        }
        if is_local_write {
            return self.refresh_lock.try_lock().is_ok();
        }
        coord.next_degraded_probe_at.is_none_or(|t| now >= t)
            && self.refresh_lock.try_lock().is_ok()
    }

    fn degraded_request_wait(&self) -> Duration {
        (self.refresh_timeout / 3)
            .clamp(
                Duration::from_millis(MIN_DEGRADED_REQUEST_WAIT_MS),
                Duration::from_millis(MAX_DEGRADED_REQUEST_WAIT_MS),
            )
            .min(self.refresh_timeout)
    }

    fn is_in_refresh_cooldown(&self) -> bool {
        let now = tokio::time::Instant::now();
        self.refresh_coord
            .lock()
            .cooldown_until
            .is_some_and(|until| now < until)
    }

    fn record_refresh_success(&self, batch_ticket: u64, inv_epoch_before: u64) {
        let prev_failures = {
            let mut coord = self.refresh_coord.lock();
            coord.last_applied_ticket = coord.last_applied_ticket.max(batch_ticket);
            coord.cooldown_until = None;
            coord.last_failure_msg.clear();
            let prev = coord.consecutive_failures;
            coord.consecutive_failures = 0;
            coord.failure_catchups_used = 0;
            if coord.degraded_probe_epoch <= inv_epoch_before {
                coord.degraded_probe_epoch = 0;
            }
            coord.next_degraded_probe_at = None;
            coord.suppressed_warns = 0;
            coord.last_warn_key.clear();
            prev
        };
        if prev_failures > 0 {
            tracing::info!(
                previous_failures = prev_failures,
                "risk snapshot refresh recovered"
            );
        }
    }

    fn record_refresh_failure(
        &self,
        batch_ticket: u64,
        inv_epoch_before: u64,
        err: &StoreError,
        from_degraded_probe: bool,
    ) {
        let now = tokio::time::Instant::now();
        let msg = err.to_string();
        let warn_key = msg.split(':').next().unwrap_or(&msg).to_string();
        let log_payload = {
            let mut coord = self.refresh_coord.lock();
            coord.last_failed_ticket = coord.last_failed_ticket.max(batch_ticket);
            coord.last_failure_msg = msg.clone();
            coord.cooldown_until = Some(now + self.refresh_failure_cooldown);
            if coord.degraded_probe_epoch <= inv_epoch_before {
                coord.degraded_probe_epoch = 0;
            }
            if from_degraded_probe {
                coord.next_degraded_probe_at = Some(now + self.refresh_failure_cooldown);
            }
            coord.consecutive_failures = coord.consecutive_failures.saturating_add(1);
            let should_warn = coord
                .last_warn_at
                .is_none_or(|t| now.saturating_duration_since(t) >= REFRESH_WARN_LOG_INTERVAL)
                || coord.last_warn_key != warn_key;
            if should_warn {
                let suppressed = coord.suppressed_warns;
                let failures = coord.consecutive_failures;
                coord.last_warn_at = Some(now);
                coord.last_warn_key = warn_key;
                coord.suppressed_warns = 0;
                Some((failures, suppressed))
            } else {
                coord.suppressed_warns = coord.suppressed_warns.saturating_add(1);
                None
            }
        };
        if let Some((failures, suppressed)) = log_payload {
            tracing::warn!(
                error = %msg,
                consecutive_failures = failures,
                suppressed_warnings = suppressed,
                cooldown_ms = self.refresh_failure_cooldown.as_millis() as u64,
                "risk snapshot refresh failed; serving cached bans/settings during cooldown"
            );
        }
    }

    fn record_local_device_bans(&self, entries: impl IntoIterator<Item = (String, BanRecord)>) {
        let mut sync = self.ban_cache_sync.lock();
        sync.ban_write_epoch = sync.ban_write_epoch.wrapping_add(1);
        let epoch = sync.ban_write_epoch;
        for (key, ban) in entries {
            self.device_bans.insert(key.clone(), ban.clone());
            sync.pending_local_device_bans.insert(key, (epoch, ban));
        }
        self.bans_warm.store(true, Ordering::Release);
    }

    fn schedule_failure_catchup(&self) {
        {
            let mut coord = self.refresh_coord.lock();
            if coord.failure_catchups_used >= MAX_FAILURE_CATCHUPS {
                return;
            }
            coord.failure_catchups_used = coord.failure_catchups_used.saturating_add(1);
        }
        self.schedule_catchup_refresh();
    }

    fn try_apply_loaded(
        &self,
        loaded: LoadedRiskState,
        batch_ticket: u64,
        ban_epoch_before: u64,
        inv_epoch_before: u64,
        force_merge: bool,
        mark_success: bool,
    ) -> ApplyLoadedOutcome {
        let mut sync = self.ban_cache_sync.lock();
        let changed =
            sync.ban_write_epoch != ban_epoch_before || sync.invalidation_epoch != inv_epoch_before;
        if changed && !force_merge {
            return ApplyLoadedOutcome::Retry(loaded);
        }
        let has_newer_local = sync
            .pending_local_device_bans
            .values()
            .any(|(epoch, _)| *epoch > ban_epoch_before);
        if has_newer_local {
            let mut merged: HashMap<String, BanRecord> = loaded.device_bans.into_iter().collect();
            for (k, (epoch, ban)) in &sync.pending_local_device_bans {
                if *epoch > ban_epoch_before {
                    merged.insert(k.clone(), ban.clone());
                }
            }
            replace_dashmap(&self.device_bans, merged);
        } else {
            replace_dashmap(&self.device_bans, loaded.device_bans);
        }
        sync.pending_local_device_bans
            .retain(|_, (epoch, _)| *epoch > ban_epoch_before);
        replace_dashmap(&self.session_bans, loaded.session_bans);
        replace_dashmap(&self.device_aliases, loaded.device_aliases);
        self.bans_warm.store(true, Ordering::Release);
        drop(sync);
        if mark_success {
            self.record_refresh_success(batch_ticket, inv_epoch_before);
        }
        if changed {
            ApplyLoadedOutcome::MergedNeedsCatchup
        } else {
            ApplyLoadedOutcome::Clean
        }
    }

    fn finish_staged_load(
        &self,
        staged: StagedLoad,
        guard: tokio::sync::MutexGuard<'_, ()>,
        allow_catchup: bool,
        retry_err: Option<(u64, u64, &StoreError, bool)>,
    ) -> Arc<RefusalPolicySnapshot> {
        let _ = self.try_apply_loaded(
            staged.loaded,
            staged.batch_ticket,
            staged.ban_epoch_before,
            staged.inv_epoch_before,
            true,
            retry_err.is_none(),
        );
        if let Some((retry_ticket, retry_inv_epoch, err, degraded_probe)) = retry_err {
            self.record_refresh_failure(retry_ticket, retry_inv_epoch, err, degraded_probe);
            drop(guard);
            if allow_catchup {
                self.schedule_failure_catchup();
            }
        } else {
            drop(guard);
            if allow_catchup {
                self.schedule_catchup_refresh();
            }
        }
        staged.snap
    }

    fn schedule_catchup_refresh(&self) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        if self
            .catchup_scheduled
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let Some(store) = self.self_weak.get().and_then(Weak::upgrade) else {
            self.catchup_scheduled.store(false, Ordering::Release);
            return;
        };
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            self.catchup_scheduled.store(false, Ordering::Release);
            return;
        };
        rt.spawn(async move {
            struct ResetFlag<'a>(&'a AtomicBool);
            impl Drop for ResetFlag<'_> {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            let _reset = ResetFlag(&store.catchup_scheduled);
            if !store.closed.load(Ordering::Acquire) {
                let _ = store.refresh_all_inner(false, false).await;
            }
        });
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    pub async fn refresh_all(&self) -> Result<Arc<RefusalPolicySnapshot>, StoreError> {
        self.refresh_all_inner(false, true).await
    }

    async fn refresh_all_inner(
        &self,
        skip_if_warm: bool,
        allow_catchup: bool,
    ) -> Result<Arc<RefusalPolicySnapshot>, StoreError> {
        let now = tokio::time::Instant::now();
        let mut effective_timeout = self.refresh_timeout;
        let mut degraded_probe = false;
        if skip_if_warm {
            if self.bans_warm.load(Ordering::Acquire) {
                return Ok(self.snapshot.load_full());
            }
            let coord = self.refresh_coord.lock();
            if coord.consecutive_failures > 0 {
                let in_cooldown = coord.cooldown_until.is_some_and(|until| now < until);
                let has_fresh_risk_inv = coord.degraded_probe_epoch > 0;
                let probe_allowed = coord.next_degraded_probe_at.is_none_or(|t| now >= t);
                if in_cooldown {
                    if !has_fresh_risk_inv || !probe_allowed {
                        return Err(StoreError::Database(
                            "risk snapshot refresh skipped during failure cooldown".to_string(),
                        ));
                    }
                    degraded_probe = true;
                    effective_timeout = self.degraded_request_wait();
                } else if self.refresh_lock.try_lock().is_err() {
                    return Err(StoreError::Database(
                        "risk snapshot recovery refresh already in flight".to_string(),
                    ));
                } else {
                    degraded_probe = true;
                    effective_timeout = self.degraded_request_wait();
                }
            }
        }
        let deadline = now + effective_timeout;
        let my_ticket = {
            let mut coord = self.refresh_coord.lock();
            coord.ticket = coord.ticket.wrapping_add(1);
            coord.ticket
        };
        #[cfg(test)]
        if self.refresh_lock.try_lock().is_err() {
            let notify = self.refresh_waiter_entered.lock().clone();
            if let Some(notify) = notify {
                notify.notify_waiters();
            }
        }
        let _refresh_guard = match tokio::time::timeout_at(deadline, self.refresh_lock.lock()).await
        {
            Ok(guard) => guard,
            Err(_) => {
                if degraded_probe {
                    let mut coord = self.refresh_coord.lock();
                    coord.next_degraded_probe_at =
                        Some(tokio::time::Instant::now() + self.refresh_failure_cooldown);
                } else if !skip_if_warm && allow_catchup {
                    self.schedule_failure_catchup();
                }
                return Err(StoreError::Database(
                    "risk snapshot refresh timed out waiting for lock".to_string(),
                ));
            }
        };
        {
            let now = tokio::time::Instant::now();
            let coord = self.refresh_coord.lock();
            if skip_if_warm && self.bans_warm.load(Ordering::Acquire) {
                return Ok(self.snapshot.load_full());
            }
            if coord.last_failed_ticket >= my_ticket {
                return Err(StoreError::Database(coord.last_failure_msg.clone()));
            }
            if skip_if_warm
                && !degraded_probe
                && coord.cooldown_until.is_some_and(|until| now < until)
            {
                return Err(StoreError::Database(coord.last_failure_msg.clone()));
            }
            if !skip_if_warm
                && coord.last_applied_ticket >= my_ticket
                && self.bans_warm.load(Ordering::Acquire)
            {
                return Ok(self.snapshot.load_full());
            }
        }

        let mut last_loaded: Option<StagedLoad> = None;
        for attempt in 0..MAX_STALE_REFRESH_RETRIES {
            if tokio::time::Instant::now() >= deadline {
                if let Some(staged) = last_loaded.take() {
                    return Ok(self.finish_staged_load(
                        staged,
                        _refresh_guard,
                        allow_catchup,
                        None,
                    ));
                }
                drop(_refresh_guard);
                if degraded_probe {
                    let mut coord = self.refresh_coord.lock();
                    coord.next_degraded_probe_at =
                        Some(tokio::time::Instant::now() + self.refresh_failure_cooldown);
                } else if !skip_if_warm && allow_catchup {
                    self.schedule_failure_catchup();
                }
                return Err(StoreError::Database(
                    "risk snapshot refresh timed out before db load".to_string(),
                ));
            }
            let batch_ticket = self.refresh_coord.lock().ticket;
            let (ban_epoch_before, inv_epoch_before) = {
                let sync = self.ban_cache_sync.lock();
                (sync.ban_write_epoch, sync.invalidation_epoch)
            };

            let now_ms = current_time_ms();
            let now_iso_str = ms_to_iso(now_ms);
            let remaining_before_load =
                deadline.saturating_duration_since(tokio::time::Instant::now());
            let mut loaded = match &self.db {
                StoreDatabase::Postgres(pool) => {
                    match load_risk_state_pg(pool, &now_iso_str, now_ms, deadline).await {
                        Ok(loaded) => loaded,
                        Err(err) => {
                            if let Some(staged) = last_loaded.take() {
                                return Ok(self.finish_staged_load(
                                    staged,
                                    _refresh_guard,
                                    allow_catchup,
                                    Some((batch_ticket, inv_epoch_before, &err, degraded_probe)),
                                ));
                            }
                            let changed_during_load = {
                                let sync = self.ban_cache_sync.lock();
                                sync.invalidation_epoch != inv_epoch_before
                                    || sync.ban_write_epoch != ban_epoch_before
                            };
                            let truncated_by_lock_wait =
                                !skip_if_warm && remaining_before_load < effective_timeout / 2;
                            self.record_refresh_failure(
                                batch_ticket,
                                inv_epoch_before,
                                &err,
                                degraded_probe,
                            );
                            drop(_refresh_guard);
                            if (changed_during_load || truncated_by_lock_wait) && allow_catchup {
                                self.schedule_failure_catchup();
                            }
                            return Err(err);
                        }
                    }
                }
            };
            #[cfg(test)]
            self.load_count.fetch_add(1, Ordering::AcqRel);
            #[cfg(test)]
            {
                let pause = self.after_load_pause.lock().pop_front();
                if let Some(pause) = pause {
                    pause.entered.notify_one();
                    pause.release.notified().await;
                }
            }
            if !loaded.distill_rules_row_present {
                if let Some(disk_rules) = self
                    .distill_rules_root
                    .as_deref()
                    .and_then(load_disk_distill_rules)
                {
                    loaded.snapshot.distill_rules = disk_rules;
                }
            }

            let monotonic_ms = self
                .last_snapshot_ms
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |prev| {
                    Some(now_ms.max(prev.saturating_add(1)))
                })
                .map(|prev| now_ms.max(prev.saturating_add(1)))
                .unwrap_or_else(|_| now_ms.max(1));
            loaded.snapshot.loaded_at_ms = monotonic_ms;
            let snap = Arc::new(loaded.snapshot.clone());
            self.snapshot.store(Arc::clone(&snap));

            #[cfg(test)]
            {
                let pause = self.before_apply_pause.lock().pop_front();
                if let Some(pause) = pause {
                    pause.entered.notify_one();
                    pause.release.notified().await;
                }
            }
            let force_merge =
                attempt + 1 >= MAX_STALE_REFRESH_RETRIES || tokio::time::Instant::now() >= deadline;
            match self.try_apply_loaded(
                loaded,
                batch_ticket,
                ban_epoch_before,
                inv_epoch_before,
                force_merge,
                true,
            ) {
                ApplyLoadedOutcome::Clean => return Ok(snap),
                ApplyLoadedOutcome::MergedNeedsCatchup => {
                    drop(_refresh_guard);
                    if allow_catchup {
                        self.schedule_catchup_refresh();
                    }
                    return Ok(snap);
                }
                ApplyLoadedOutcome::Retry(loaded) => {
                    last_loaded = Some(StagedLoad {
                        loaded,
                        snap,
                        batch_ticket,
                        ban_epoch_before,
                        inv_epoch_before,
                    });
                }
            }
        }

        if let Some(staged) = last_loaded.take() {
            return Ok(self.finish_staged_load(staged, _refresh_guard, allow_catchup, None));
        }

        Ok(self.snapshot.load_full())
    }

    fn effective_ban_steps_min(&self) -> Vec<u64> {
        let snap = self.snapshot.load();
        parse_snapshot_ban_steps(&snap.settings).unwrap_or_else(|| self.ban_steps_min.clone())
    }

    fn lookup_ban_in_memory(&self, principal: &RiskPrincipal, now_ms: u64) -> Option<BanRecord> {
        let canonical_p = canonical_principal_id(principal);
        let legacy_p = legacy_principal_id(principal);

        if let Some(dev) = principal
            .device_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            for candidate in [
                Some(canonical_p.as_str()),
                (legacy_p != canonical_p.as_str()).then_some(legacy_p),
                (canonical_p.as_str() != "platform").then_some("platform"),
            ]
            .into_iter()
            .flatten()
            {
                if let Some(alias) = risk_subject_key(candidate, "device", dev) {
                    let resolved = self
                        .device_aliases
                        .get(&alias)
                        .map(|e| e.value().clone())
                        .unwrap_or(alias);
                    if let Some(entry) = self.device_bans.get(&resolved) {
                        let rec = entry.value();
                        if rec.scope != "session"
                            && rec.expires_at_ms.map(|e| e > now_ms).unwrap_or(true)
                        {
                            return Some(rec.clone());
                        }
                    }
                }
            }
            if let Some(entry) = self.device_bans.get(dev) {
                let rec = entry.value();
                if rec.scope != "session" && rec.expires_at_ms.map(|e| e > now_ms).unwrap_or(true) {
                    return Some(rec.clone());
                }
            }
        }

        // Never match a raw unscoped session key across tenants; only hashed principal or "platform" keys.
        if let Some(sess) = principal
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            for candidate in [
                Some(canonical_p.as_str()),
                (legacy_p != canonical_p.as_str()).then_some(legacy_p),
                (canonical_p.as_str() != "platform").then_some("platform"),
            ]
            .into_iter()
            .flatten()
            {
                if let Some(skey) = risk_subject_key(candidate, "session", sess) {
                    if let Some(entry) = self.session_bans.get(&skey) {
                        let rec = entry.value();
                        if rec.expires_at_ms.map(|e| e > now_ms).unwrap_or(true) {
                            return Some(rec.clone());
                        }
                    }
                    if let Some(entry) = self.device_bans.get(&skey) {
                        let rec = entry.value();
                        if rec.expires_at_ms.map(|e| e > now_ms).unwrap_or(true) {
                            return Some(rec.clone());
                        }
                    }
                }
            }
            if canonical_p.as_str() == "platform" {
                if let Some(entry) = self.session_bans.get(sess) {
                    let rec = entry.value();
                    if rec.expires_at_ms.map(|e| e > now_ms).unwrap_or(true) {
                        return Some(rec.clone());
                    }
                }
                if let Some(entry) = self.device_bans.get(sess) {
                    let rec = entry.value();
                    if rec.scope == "session"
                        && rec.expires_at_ms.map(|e| e > now_ms).unwrap_or(true)
                    {
                        return Some(rec.clone());
                    }
                }
            }
        }

        None
    }
    fn record_ban_hit_failure(&self) {
        let now = tokio::time::Instant::now();
        let mut state = self.ban_hit_state.lock();
        state.consecutive_failures = state.consecutive_failures.saturating_add(1);
        let shift = state.consecutive_failures.saturating_sub(1).min(4);
        let cap = self
            .ban_hit_failure_backoff
            .saturating_mul(16)
            .min(Duration::from_millis(MAX_BAN_HIT_BACKOFF_MS).max(self.ban_hit_failure_backoff));
        let backoff = self
            .ban_hit_failure_backoff
            .saturating_mul(1u32 << shift)
            .min(cap);
        state.backoff_until = Some(now + backoff);
        state.pending.clear();
    }

    async fn record_ban_hit(&self, ban: &BanRecord, now_ms: u64) {
        if self.is_in_refresh_cooldown() {
            return;
        }
        let key = ban.key.as_str();
        let is_session_table = !self.device_bans.contains_key(key)
            && (self.session_bans.contains_key(key)
                || (!key.contains(':')
                    && risk_subject_key("platform", "session", key)
                        .is_some_and(|pk| self.session_bans.contains_key(&pk))));

        let now = tokio::time::Instant::now();
        {
            let mut state = self.ban_hit_state.lock();
            if state.backoff_until.is_some_and(|until| now < until) {
                return;
            }
            let pending_key = (is_session_table, key.to_owned());
            if let Some((delta, last_ms)) = state.pending.get_mut(&pending_key) {
                *delta = delta.saturating_add(1);
                *last_ms = (*last_ms).max(now_ms);
            } else if state.pending.len() < MAX_PENDING_BAN_HITS {
                state.pending.insert(pending_key, (1, now_ms));
            }
            if state.flushing {
                return;
            }
            state.flushing = true;
        }
        let _flush_guard = BanHitFlushGuard(&self.ban_hit_state);

        let hit_timeout = self
            .refresh_timeout
            .min(Duration::from_millis(DEFAULT_BAN_HIT_TIMEOUT_MS));
        let deadline = now + hit_timeout;
        let StoreDatabase::Postgres(pool) = &self.db;

        let mut timeouts = pool.timeouts();
        timeouts.wait = Some(timeouts.wait.map_or(hit_timeout, |w| w.min(hit_timeout)));
        timeouts.create = Some(timeouts.create.map_or(hit_timeout, |c| c.min(hit_timeout)));
        timeouts.recycle = Some(timeouts.recycle.map_or(hit_timeout, |r| r.min(hit_timeout)));
        let raw_client = match tokio::time::timeout_at(deadline, pool.timeout_get(&timeouts)).await
        {
            Ok(Ok(client)) => client,
            _ => {
                self.record_ban_hit_failure();
                return;
            }
        };
        let client = crate::db::InUse::new(raw_client);

        for _ in 0..MAX_BAN_HIT_DRAIN_BATCH {
            if tokio::time::Instant::now() >= deadline {
                let _ = client.release();
                return;
            }
            let next_entry = {
                let mut state = self.ban_hit_state.lock();
                let next_key = state.pending.keys().next().cloned();
                next_key.and_then(|k| state.pending.remove(&k).map(|v| (k, v)))
            };
            let Some(((entry_is_session, entry_key), (delta, entry_now_ms))) = next_entry else {
                let _ = client.release();
                return;
            };
            let entry_iso = ms_to_iso(entry_now_ms);
            let update = async {
                if entry_is_session {
                    client
                        .execute(
                            "UPDATE refusal_session_blocks SET hit_count = hit_count + $1, last_seen_at = $2 WHERE session_id = $3",
                            &[&delta, &entry_iso, &entry_key],
                        )
                        .await
                } else {
                    client
                        .execute(
                            "UPDATE refusal_device_blocks SET hit_count = hit_count + $1, last_seen_at = $2 WHERE device_id = $3",
                            &[&delta, &entry_iso, &entry_key],
                        )
                        .await
                }
            };
            match tokio::time::timeout_at(deadline, update).await {
                Ok(Ok(_)) => {
                    let mut state = self.ban_hit_state.lock();
                    state.consecutive_failures = 0;
                    state.backoff_until = None;
                }
                Ok(Err(pg_err)) => {
                    if !client.is_closed() && !pg_err.is_closed() {
                        let _ = client.release();
                    } else {
                        #[cfg(test)]
                        self.ban_hit_abandon_count.fetch_add(1, Ordering::AcqRel);
                        drop(deadpool_postgres::Object::take(client.release()));
                    }
                    self.record_ban_hit_failure();
                    return;
                }
                Err(_) => {
                    #[cfg(test)]
                    self.ban_hit_abandon_count.fetch_add(1, Ordering::AcqRel);
                    self.record_ban_hit_failure();
                    return;
                }
            }
        }
        let _ = client.release();
    }

    async fn notify_guards_changed(&self) {
        let _ = self.refresh_all().await;
        let prefixes = vec!["risk:guards:".to_string()];
        let _ = self
            .cache
            .invalidate_prefixes_async(&prefixes, Some("self_record_violation"))
            .await;
        self.cache
            .publish_invalidation(&prefixes, Some(&self.db))
            .await;
    }
}

#[async_trait]
impl RiskDataStore for RiskSnapshotStore {
    async fn confirm_jev_only_exemption(&self, key_id: &str) -> bool {
        let StoreDatabase::Postgres(pool) = &self.db;
        let check = async {
            let client = pool.get().await.map_err(|_| ())?;
            client.query_opt(
                "SELECT 1 FROM settings WHERE key = $1 AND value::jsonb -> 'jev_only_api_key_id' = to_jsonb($2::text)",
                &[&JEV_INTERCEPT_SETTING_KEY, &key_id],
            ).await.map(|row| row.is_some()).map_err(|_| ())
        };
        match tokio::time::timeout(Duration::from_millis(500), check).await {
            Ok(Ok(matches)) => matches,
            _ => {
                tracing::warn!("Could not confirm JEV exemption, retaining normal review");
                false
            }
        }
    }

    fn refusal_policy_snapshot(&self) -> Arc<RefusalPolicySnapshot> {
        self.snapshot.load_full()
    }

    async fn find_device_or_session_ban(
        &self,
        principal: &RiskPrincipal,
    ) -> Result<Option<BanRecord>, StoreError> {
        if !self.bans_warm.load(Ordering::Acquire) {
            tracing::debug!(target: "gateway_risk::ban_reload", "refreshing cold ban index");
            let _ = self.refresh_all_inner(true, true).await;
        }
        let now_ms = current_time_ms();
        let found = self.lookup_ban_in_memory(principal, now_ms);
        if let Some(ref ban) = found {
            self.record_ban_hit(ban, now_ms).await;
        }
        Ok(found)
    }

    async fn lift_refusal_penalties(
        &self,
        request_id: &str,
        cooldown: Option<&crate::vm2_risk_repo::policy_device_cooldowns::UpstreamMarkerReceipt>,
    ) -> Result<bool, StoreError> {
        self.lift_refusal(request_id, cooldown).await
    }

    async fn record_violation(
        &self,
        event: ViolationEvent,
    ) -> Result<Option<BanRecord>, StoreError> {
        let now_ms = if event.occurred_at_ms > 0 {
            event.occurred_at_ms
        } else {
            current_time_ms()
        };
        let now_iso_str = ms_to_iso(now_ms);
        let p_id = canonical_principal_id(&event.principal);
        let raw_reason = {
            let kind_trimmed = event.kind.as_str().trim();
            if !kind_trimmed.is_empty() {
                kind_trimmed
            } else {
                event
                    .detail
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("refusal_guard")
            }
        };
        let reason: String = raw_reason.chars().take(160).collect();
        let opt_sess = event
            .principal
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|s| {
                risk_subject_key(p_id.as_str(), "session", s).map(|skey| (skey, s.to_string()))
            });

        if let Some(dev) = event
            .principal
            .device_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let Some(alias_key) = risk_subject_key(p_id.as_str(), "device", dev) else {
                return Ok(None);
            };
            let device_key = self
                .device_aliases
                .get(&alias_key)
                .map(|e| e.value().clone())
                .unwrap_or(alias_key);

            let req_id = event.request_id.to_string();
            let Some(turn) = self.ban_write_turn(req_id.trim()).await else {
                return Ok(None);
            };
            let fp = event.rule_id.as_deref().map(ToString::to_string);
            let identity_val = dev.to_string();
            let sess_val = opt_sess.as_ref().map(|(_, s)| s.clone());
            let sess_pair = opt_sess.clone();
            let steps = self.effective_ban_steps_min();

            // Read prior violation counts inside the DB tx so escalation is lossless across instances.
            let (_next_violations, expires_at_ms, sess_expires_at_ms) = match &self.db {
                StoreDatabase::Postgres(pool) => {
                    let mut client = pool
                        .get()
                        .await
                        .map_err(|e| StoreError::Database(e.to_string()))?;
                    let tx = client
                        .transaction()
                        .await
                        .map_err(|e| StoreError::Database(e.to_string()))?;
                    let prior_row = lock_ban_row(&tx, &device_key).await?;
                    let prior = prior_row.escalates_from().map_or(0, |r| r.violations);
                    let prior_perm = prior_row.escalates_from().is_some_and(|r| r.is_permanent());
                    let next_v = (prior.max(0) as u32) + 1;
                    let exp_ms = if prior_perm {
                        None
                    } else {
                        step_expires_at_ms(&steps, next_v, now_ms)
                    };
                    let exp_iso = exp_ms.map(ms_to_iso);
                    let v_i32 = next_v as i32;

                    tx.execute(
                        "INSERT INTO refusal_device_blocks (
                            device_id, first_seen_at, last_seen_at, hit_count,
                            source_request_id, fingerprint, reason,
                            subject_kind, identity_value, session_id, violations, expires_at
                         ) VALUES ($1, $2, $2, 0, $3, $4, $5, 'device', $6, $7, $8, $9)
                         ON CONFLICT(device_id) DO UPDATE SET
                            last_seen_at = EXCLUDED.last_seen_at,
                            source_request_id = EXCLUDED.source_request_id,
                            fingerprint = EXCLUDED.fingerprint,
                            reason = EXCLUDED.reason,
                            session_id = COALESCE(EXCLUDED.session_id, refusal_device_blocks.session_id),
                            violations = GREATEST(refusal_device_blocks.violations, EXCLUDED.violations),
                            expires_at = CASE
                              WHEN refusal_device_blocks.expires_at IS NULL OR refusal_device_blocks.expires_at = '' THEN NULL
                              WHEN EXCLUDED.expires_at IS NULL THEN NULL
                              ELSE EXCLUDED.expires_at
                            END",
                        &[
                            &device_key,
                            &now_iso_str,
                            &req_id,
                            &fp,
                            &reason,
                            &identity_val,
                            &sess_val,
                            &v_i32,
                            &exp_iso,
                        ],
                    )
                    .await
                    .map_err(|e| StoreError::Database(e.to_string()))?;
                    self.journal_ban_write(
                        &tx,
                        &turn,
                        req_id.trim(),
                        &device_key,
                        prior_row.current,
                    )
                    .await?;

                    let sess_exp_ms = if let Some((ref skey, ref sraw)) = sess_pair {
                        let prior_s_row = lock_ban_row(&tx, skey).await?;
                        let prior_s = prior_s_row.escalates_from().map_or(0, |r| r.violations);
                        let prior_s_perm = prior_s_row
                            .escalates_from()
                            .is_some_and(|r| r.is_permanent());
                        let next_vs = (prior_s.max(0) as u32) + 1;
                        let s_exp_ms = if prior_s_perm {
                            None
                        } else {
                            step_expires_at_ms(&steps, next_vs, now_ms)
                        };
                        let s_exp_iso = s_exp_ms.map(ms_to_iso);
                        let vs_i32 = next_vs as i32;

                        let row = tx
                            .query_one(
                                "INSERT INTO refusal_device_blocks (
                                    device_id, first_seen_at, last_seen_at, hit_count,
                                    source_request_id, fingerprint, reason,
                                    subject_kind, identity_value, session_id, violations, expires_at
                                 ) VALUES ($1, $2, $2, 0, $3, $4, $5, 'session', $6, $6, $7, $8)
                                 ON CONFLICT(device_id) DO UPDATE SET
                                    last_seen_at = EXCLUDED.last_seen_at,
                                    source_request_id = EXCLUDED.source_request_id,
                                    fingerprint = COALESCE(EXCLUDED.fingerprint, refusal_device_blocks.fingerprint),
                                    reason = EXCLUDED.reason,
                                    violations = GREATEST(refusal_device_blocks.violations, EXCLUDED.violations),
                                    expires_at = CASE
                                      WHEN refusal_device_blocks.expires_at IS NULL OR refusal_device_blocks.expires_at = '' THEN NULL
                                      WHEN EXCLUDED.expires_at IS NULL THEN NULL
                                      WHEN refusal_device_blocks.expires_at > EXCLUDED.expires_at THEN refusal_device_blocks.expires_at
                                      ELSE EXCLUDED.expires_at
                                    END
                                 RETURNING expires_at",
                                &[&skey, &now_iso_str, &req_id, &fp, &reason, &sraw, &vs_i32, &s_exp_iso],
                            )
                            .await
                            .map_err(|e| StoreError::Database(e.to_string()))?;
                        self.journal_ban_write(
                            &tx,
                            &turn,
                            req_id.trim(),
                            skey,
                            prior_s_row.current,
                        )
                        .await?;
                        let persisted_exp: Option<String> = row.get(0);
                        persisted_exp
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .and_then(parse_iso_to_ms)
                    } else {
                        None
                    };

                    tx.commit()
                        .await
                        .map_err(|e| StoreError::Database(e.to_string()))?;
                    (next_v, exp_ms, sess_exp_ms)
                }
            };

            let ban = BanRecord {
                scope: CompactString::const_new("device"),
                key: CompactString::from(device_key.as_str()),
                reason: reason.clone(),
                http_status: 400,
                expires_at_ms,
            };
            let mut local_entries = Vec::with_capacity(2);
            if let Some((skey, _)) = opt_sess {
                let sess_ban = BanRecord {
                    scope: CompactString::const_new("session"),
                    key: CompactString::from(skey.as_str()),
                    reason,
                    http_status: 400,
                    expires_at_ms: sess_expires_at_ms,
                };
                local_entries.push((skey, sess_ban));
            }
            local_entries.push((device_key, ban.clone()));
            self.record_local_device_bans(local_entries);
            let prefixes = vec![
                "risk:bans:device:".to_string(),
                "risk:bans:session:".to_string(),
            ];
            let _ = self
                .cache
                .invalidate_prefixes_async(&prefixes, Some("self_record_violation"))
                .await;
            self.cache
                .publish_invalidation(&prefixes, Some(&self.db))
                .await;
            return Ok(Some(ban));
        }

        if let Some((session_key, sess_raw)) = opt_sess {
            let req_id = event.request_id.to_string();
            let Some(turn) = self.ban_write_turn(req_id.trim()).await else {
                return Ok(None);
            };
            let fp = event.rule_id.as_deref().map(ToString::to_string);
            let why = reason.clone();
            let steps = self.effective_ban_steps_min();
            let sess_expires_at_ms = match &self.db {
                StoreDatabase::Postgres(pool) => {
                    let mut client = pool
                        .get()
                        .await
                        .map_err(|e| StoreError::Database(e.to_string()))?;
                    let tx = client
                        .transaction()
                        .await
                        .map_err(|e| StoreError::Database(e.to_string()))?;
                    let prior_s_row = lock_ban_row(&tx, &session_key).await?;
                    let prior_s = prior_s_row.escalates_from().map_or(0, |r| r.violations);
                    let prior_s_perm = prior_s_row
                        .escalates_from()
                        .is_some_and(|r| r.is_permanent());
                    let next_vs = (prior_s.max(0) as u32) + 1;
                    let s_exp_ms = if prior_s_perm {
                        None
                    } else {
                        step_expires_at_ms(&steps, next_vs, now_ms)
                    };
                    let s_exp_iso = s_exp_ms.map(ms_to_iso);
                    let vs_i32 = next_vs as i32;

                    let row = tx
                        .query_one(
                            "INSERT INTO refusal_device_blocks (
                                device_id, first_seen_at, last_seen_at, hit_count,
                                source_request_id, fingerprint, reason,
                                subject_kind, identity_value, session_id, violations, expires_at
                             ) VALUES ($1, $2, $2, 0, $3, $4, $5, 'session', $6, $6, $7, $8)
                             ON CONFLICT(device_id) DO UPDATE SET
                                last_seen_at = EXCLUDED.last_seen_at,
                                source_request_id = EXCLUDED.source_request_id,
                                fingerprint = COALESCE(EXCLUDED.fingerprint, refusal_device_blocks.fingerprint),
                                reason = EXCLUDED.reason,
                                violations = GREATEST(refusal_device_blocks.violations, EXCLUDED.violations),
                                expires_at = CASE
                                  WHEN refusal_device_blocks.expires_at IS NULL OR refusal_device_blocks.expires_at = '' THEN NULL
                                  WHEN EXCLUDED.expires_at IS NULL THEN NULL
                                  WHEN refusal_device_blocks.expires_at > EXCLUDED.expires_at THEN refusal_device_blocks.expires_at
                                  ELSE EXCLUDED.expires_at
                                END
                             RETURNING expires_at",
                            &[&session_key, &now_iso_str, &req_id, &fp, &why, &sess_raw, &vs_i32, &s_exp_iso],
                        )
                        .await
                        .map_err(|e| StoreError::Database(e.to_string()))?;
                    self.journal_ban_write(
                        &tx,
                        &turn,
                        req_id.trim(),
                        &session_key,
                        prior_s_row.current,
                    )
                    .await?;
                    tx.commit()
                        .await
                        .map_err(|e| StoreError::Database(e.to_string()))?;
                    let persisted_exp: Option<String> = row.get(0);
                    persisted_exp
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .and_then(parse_iso_to_ms)
                }
            };

            let ban = BanRecord {
                scope: CompactString::const_new("session"),
                key: CompactString::from(session_key.as_str()),
                reason,
                http_status: 400,
                expires_at_ms: sess_expires_at_ms,
            };
            self.record_local_device_bans([(session_key, ban.clone())]);
            let prefixes = vec![
                "risk:bans:device:".to_string(),
                "risk:bans:session:".to_string(),
            ];
            let _ = self
                .cache
                .invalidate_prefixes_async(&prefixes, Some("self_record_violation"))
                .await;
            self.cache
                .publish_invalidation(&prefixes, Some(&self.db))
                .await;
            return Ok(Some(ban));
        }

        Ok(None)
    }

    async fn record_session_ban(
        &self,
        principal: &RiskPrincipal,
        session_id: &str,
        request_id: &str,
        reason: &str,
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<Option<BanRecord>, StoreError> {
        let sess = session_id.trim();
        if sess.is_empty() || ttl_ms == 0 {
            return Ok(None);
        }
        let ts_ms = if now_ms > 0 {
            now_ms
        } else {
            current_time_ms()
        };
        let p_id = canonical_principal_id(principal);
        let Some(subject_key) = risk_subject_key(p_id.as_str(), "session", sess) else {
            return Ok(None);
        };
        let now_iso_str = ms_to_iso(ts_ms);
        let expires_at_ms = ts_ms.saturating_add(ttl_ms);
        let exp_iso_str = ms_to_iso(expires_at_ms);
        let clipped_reason: String = reason.trim().chars().take(160).collect();
        let req_id_str = request_id.trim().to_owned();
        let sess_owned = sess.to_owned();
        let Some(turn) = self.ban_write_turn(&req_id_str).await else {
            return Ok(None);
        };

        let (persisted_reason, persisted_exp_iso): (String, Option<String>) = match &self.db {
            StoreDatabase::Postgres(pool) => {
                let mut client = pool
                    .get()
                    .await
                    .map_err(|e| StoreError::Database(e.to_string()))?;
                let tx = client
                    .transaction()
                    .await
                    .map_err(|e| StoreError::Database(e.to_string()))?;
                let prior_row = lock_ban_row(&tx, &subject_key).await?;
                let row = tx
                    .query_one(
                        "INSERT INTO refusal_device_blocks (
                            device_id, first_seen_at, last_seen_at, hit_count,
                            source_request_id, fingerprint, reason,
                            subject_kind, identity_value, session_id, violations, expires_at
                         ) VALUES ($1, $2, $2, 0, $3, NULL, $4, 'session', $5, $5, 1, $6)
                         ON CONFLICT(device_id) DO UPDATE SET
                            last_seen_at = CASE
                              WHEN refusal_device_blocks.expires_at IS NULL OR refusal_device_blocks.expires_at = '' THEN refusal_device_blocks.last_seen_at
                              WHEN refusal_device_blocks.expires_at > EXCLUDED.expires_at THEN refusal_device_blocks.last_seen_at
                              ELSE EXCLUDED.last_seen_at
                            END,
                            source_request_id = CASE
                              WHEN refusal_device_blocks.expires_at IS NULL OR refusal_device_blocks.expires_at = '' THEN refusal_device_blocks.source_request_id
                              WHEN refusal_device_blocks.expires_at > EXCLUDED.expires_at THEN refusal_device_blocks.source_request_id
                              ELSE EXCLUDED.source_request_id
                            END,
                            reason = CASE
                              WHEN refusal_device_blocks.expires_at IS NULL OR refusal_device_blocks.expires_at = '' THEN refusal_device_blocks.reason
                              WHEN refusal_device_blocks.expires_at > EXCLUDED.expires_at THEN refusal_device_blocks.reason
                              ELSE EXCLUDED.reason
                            END,
                            expires_at = CASE
                              WHEN refusal_device_blocks.expires_at IS NULL OR refusal_device_blocks.expires_at = '' THEN NULL
                              WHEN refusal_device_blocks.expires_at > EXCLUDED.expires_at THEN refusal_device_blocks.expires_at
                              ELSE EXCLUDED.expires_at
                            END
                         RETURNING reason, expires_at",
                        &[
                            &subject_key,
                            &now_iso_str,
                            &req_id_str,
                            &clipped_reason,
                            &sess_owned,
                            &exp_iso_str,
                        ],
                    )
                    .await
                    .map_err(|e| StoreError::Database(e.to_string()))?;
                self.journal_ban_write(&tx, &turn, &req_id_str, &subject_key, prior_row.current)
                    .await?;
                tx.commit()
                    .await
                    .map_err(|e| StoreError::Database(e.to_string()))?;
                let r_opt: Option<String> = row.get(0);
                let e_opt: Option<String> = row.get(1);
                (r_opt.unwrap_or(clipped_reason), e_opt)
            }
        };

        let effective_exp_ms = persisted_exp_iso
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|iso| parse_iso_to_ms(iso).unwrap_or(expires_at_ms));
        let ban = BanRecord {
            scope: CompactString::const_new("session"),
            key: CompactString::from(subject_key.as_str()),
            reason: persisted_reason,
            http_status: 400,
            expires_at_ms: effective_exp_ms,
        };
        self.record_local_device_bans([(subject_key, ban.clone())]);
        let prefixes = vec!["risk:bans:device:".to_string()];
        let _ = self
            .cache
            .invalidate_prefixes_async(&prefixes, Some("self_record_violation"))
            .await;
        self.cache
            .publish_invalidation(&prefixes, Some(&self.db))
            .await;
        Ok(Some(ban))
    }

    async fn upsert_dynamic_rule(
        &self,
        input: &UpsertDynamicRuleInput,
    ) -> Result<Option<RiskDynamicRuleRecord>, StoreError> {
        let rule_id = input.rule_id.trim();
        let category = input.category.trim();
        let source_kind = input.source_kind.trim();
        if rule_id.is_empty() || category.is_empty() || source_kind.is_empty() {
            return Ok(None);
        }
        let mut phrases: Vec<String> = Vec::new();
        for raw in &input.phrases {
            let t = raw.trim();
            if !t.is_empty() && !phrases.iter().any(|p| p == t) {
                phrases.push(t.to_owned());
            }
        }
        if phrases.is_empty() {
            return Ok(None);
        }
        let phrases_json =
            serde_json::to_string(&phrases).map_err(|e| StoreError::Database(e.to_string()))?;
        let now_ms = if input.now_ms > 0 {
            input.now_ms
        } else {
            current_time_ms()
        };
        let now_iso = ms_to_iso(now_ms);
        let conf = input.confidence.clamp(0.0, 1.0);
        let src_req = input
            .source_request_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let err_prev = input
            .upstream_error_preview
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(240).collect::<String>());
        let samp_prev = input
            .sample_preview
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(240).collect::<String>());
        let exp_iso = input
            .expires_at
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let requested_active = input.status.trim() == "active";

        let StoreDatabase::Postgres(pool) = &self.db;
        let mut client = pool
            .get()
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;

        let existing = tx
            .query_opt(
                "SELECT status, principal_hashes_json, confidence, promoted_at
                 FROM risk_dynamic_rules
                 WHERE rule_id = $1
                 FOR UPDATE",
                &[&rule_id],
            )
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;

        let (merged_hashes_json, distinct_principals, next_status, next_conf, next_promoted) =
            if let Some(row) = existing {
                let old_status: String = row.get(0);
                let old_hashes: String = row.get(1);
                let old_conf: f64 = row.get(2);
                let old_promoted: Option<String> = row.get(3);
                let (hashes_json, distinct) =
                    merge_principal_hashes(&old_hashes, input.principal_hash.as_deref());
                let (st, prom) = if old_status == "disabled" || old_status == "circuit_broken" {
                    (old_status, old_promoted)
                } else if old_status == "active"
                    || requested_active
                    || (old_status == "shadow" && distinct >= 2)
                {
                    (
                        "active".to_string(),
                        old_promoted.or_else(|| Some(now_iso.clone())),
                    )
                } else {
                    ("shadow".to_string(), old_promoted)
                };
                (hashes_json, distinct, st, old_conf.max(conf), prom)
            } else {
                let (hashes_json, distinct) =
                    merge_principal_hashes("[]", input.principal_hash.as_deref());
                let (st, prom) = if requested_active || distinct >= 2 {
                    ("active".to_string(), Some(now_iso.clone()))
                } else {
                    ("shadow".to_string(), None)
                };
                (hashes_json, distinct, st, conf, prom)
            };

        let row = tx
            .query_one(
                "INSERT INTO risk_dynamic_rules (
                    rule_id, category, source_kind, status, phrases_json, confidence,
                    distinct_principals, principal_hashes_json, source_request_id,
                    upstream_error_preview, sample_preview, hit_count, shadow_hit_count,
                    created_at, updated_at, promoted_at, expires_at
                 ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, 0, 0, $12, $12, $13, $14)
                 ON CONFLICT(rule_id) DO UPDATE SET
                    category = EXCLUDED.category,
                    phrases_json = EXCLUDED.phrases_json,
                    status = EXCLUDED.status,
                    confidence = EXCLUDED.confidence,
                    distinct_principals = EXCLUDED.distinct_principals,
                    principal_hashes_json = EXCLUDED.principal_hashes_json,
                    source_request_id = COALESCE(risk_dynamic_rules.source_request_id, EXCLUDED.source_request_id),
                    upstream_error_preview = COALESCE(EXCLUDED.upstream_error_preview, risk_dynamic_rules.upstream_error_preview),
                    sample_preview = COALESCE(EXCLUDED.sample_preview, risk_dynamic_rules.sample_preview),
                    updated_at = EXCLUDED.updated_at,
                    promoted_at = EXCLUDED.promoted_at,
                    expires_at = EXCLUDED.expires_at
                 RETURNING rule_id, category, source_kind, status, phrases_json, confidence,
                           distinct_principals, principal_hashes_json, source_request_id,
                           upstream_error_preview, sample_preview, hit_count, shadow_hit_count,
                           created_at, updated_at, promoted_at, expires_at",
                &[
                    &rule_id,
                    &category,
                    &source_kind,
                    &next_status,
                    &phrases_json,
                    &next_conf,
                    &distinct_principals,
                    &merged_hashes_json,
                    &src_req,
                    &err_prev,
                    &samp_prev,
                    &now_iso,
                    &next_promoted,
                    &exp_iso,
                ],
            )
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;

        tx.commit()
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        let rec = dynamic_rule_from_row(&row);
        self.notify_guards_changed().await;
        Ok(Some(rec))
    }

    async fn record_dynamic_rule_hit(
        &self,
        rule_id: &str,
        is_shadow: bool,
        principal_hash: Option<&str>,
        now_ms: u64,
    ) -> Result<Option<RiskDynamicRuleRecord>, StoreError> {
        let id = rule_id.trim();
        if id.is_empty() {
            return Ok(None);
        }
        let ts_ms = if now_ms > 0 {
            now_ms
        } else {
            current_time_ms()
        };
        let now_iso = ms_to_iso(ts_ms);
        let StoreDatabase::Postgres(pool) = &self.db;
        let mut client = pool
            .get()
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;

        let Some(existing) = tx
            .query_opt(
                "SELECT status, principal_hashes_json, promoted_at
                 FROM risk_dynamic_rules
                 WHERE rule_id = $1
                 FOR UPDATE",
                &[&id],
            )
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?
        else {
            return Ok(None);
        };

        let old_status: String = existing.get(0);
        let old_hashes: String = existing.get(1);
        let old_promoted: Option<String> = existing.get(2);
        let (merged_hashes, distinct) = merge_principal_hashes(&old_hashes, principal_hash);
        let promoted_now = old_status == "shadow" && distinct >= 2;
        let (next_status, next_promoted) = if promoted_now {
            (
                "active".to_string(),
                old_promoted.or_else(|| Some(now_iso.clone())),
            )
        } else {
            (old_status, old_promoted)
        };
        let (hit_delta, shadow_delta): (i64, i64) = if is_shadow { (0, 1) } else { (1, 0) };

        let row = tx
            .query_one(
                "UPDATE risk_dynamic_rules
                 SET status = $2,
                     distinct_principals = $3,
                     principal_hashes_json = $4,
                     hit_count = hit_count + $5,
                     shadow_hit_count = shadow_hit_count + $6,
                     updated_at = $7,
                     promoted_at = $8
                 WHERE rule_id = $1
                 RETURNING rule_id, category, source_kind, status, phrases_json, confidence,
                           distinct_principals, principal_hashes_json, source_request_id,
                           upstream_error_preview, sample_preview, hit_count, shadow_hit_count,
                           created_at, updated_at, promoted_at, expires_at",
                &[
                    &id,
                    &next_status,
                    &distinct,
                    &merged_hashes,
                    &hit_delta,
                    &shadow_delta,
                    &now_iso,
                    &next_promoted,
                ],
            )
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;

        tx.commit()
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        let rec = dynamic_rule_from_row(&row);
        if promoted_now {
            self.notify_guards_changed().await;
        }
        Ok(Some(rec))
    }

    async fn trip_dynamic_rule_circuit_breaker(
        &self,
        rule_id: &str,
        detail: &str,
        now_ms: u64,
    ) -> Result<bool, StoreError> {
        let id = rule_id.trim();
        if id.is_empty() {
            return Ok(false);
        }
        let ts_ms = if now_ms > 0 {
            now_ms
        } else {
            current_time_ms()
        };
        let now_iso = ms_to_iso(ts_ms);
        let detail_trimmed: String = detail.trim().chars().take(240).collect();
        let StoreDatabase::Postgres(pool) = &self.db;
        let client = pool
            .get()
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        let n = client
            .execute(
                "UPDATE risk_dynamic_rules
                 SET status = 'circuit_broken',
                     updated_at = $2,
                     upstream_error_preview = CASE
                       WHEN $3 <> '' THEN $3
                       ELSE upstream_error_preview
                     END
                 WHERE rule_id = $1 AND status <> 'disabled'",
                &[&id, &now_iso, &detail_trimmed],
            )
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        if n > 0 {
            self.notify_guards_changed().await;
        }
        Ok(n > 0)
    }

    async fn remove_refusal_guard(&self, fingerprint: &str) -> Result<bool, StoreError> {
        let fp = fingerprint.trim();
        if fp.is_empty() {
            return Ok(false);
        }
        let StoreDatabase::Postgres(pool) = &self.db;
        let client = pool
            .get()
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        let n = client
            .execute("DELETE FROM refusal_guards WHERE fingerprint = $1", &[&fp])
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        drop(client);
        if n > 0 {
            self.notify_guards_changed().await;
        }
        Ok(n > 0)
    }

    async fn remove_refusal_session_block(&self, session_id: &str) -> Result<bool, StoreError> {
        let sid = session_id.trim();
        if sid.is_empty() {
            return Ok(false);
        }
        let StoreDatabase::Postgres(pool) = &self.db;
        let client = pool
            .get()
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        let n = client
            .execute(
                "DELETE FROM refusal_session_blocks WHERE session_id = $1",
                &[&sid],
            )
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        drop(client);
        if n > 0 {
            let prefixes = vec!["risk:bans:session:".to_string()];
            let _ = self
                .cache
                .invalidate_prefixes_async(&prefixes, Some("legitimate_unban"))
                .await;
            self.cache
                .publish_invalidation(&prefixes, Some(&self.db))
                .await;
            self.notify_guards_changed().await;
        }
        Ok(n > 0)
    }

    async fn remove_policy_device_cooldown(&self, device_id: &str) -> Result<bool, StoreError> {
        let did = device_id.trim();
        if did.is_empty() {
            return Ok(false);
        }
        let StoreDatabase::Postgres(pool) = &self.db;
        let client = pool
            .get()
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        let n = client
            .execute(
                "DELETE FROM policy_device_cooldowns WHERE device_id = $1",
                &[&did],
            )
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        drop(client);
        if n > 0 {
            let prefixes = vec!["risk:bans:device:".to_string()];
            let _ = self
                .cache
                .invalidate_prefixes_async(&prefixes, Some("legitimate_unban"))
                .await;
            self.cache
                .publish_invalidation(&prefixes, Some(&self.db))
                .await;
            self.notify_guards_changed().await;
        }
        Ok(n > 0)
    }

    async fn trip_chunk_guard(&self, turn_sha256: &str) -> Result<(), StoreError> {
        let StoreDatabase::Postgres(pool) = &self.db;
        let client = pool
            .get()
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        // Filter the column atomically so concurrent writers' other turns survive.
        let changed = client.execute(
            "UPDATE refusal_guards SET chunk_signatures = CASE
               WHEN jsonb_typeof(chunk_signatures::jsonb) = 'array' THEN (
                 SELECT jsonb_agg(entry ORDER BY pos)::text
                 FROM jsonb_array_elements(chunk_signatures::jsonb) WITH ORDINALITY AS chunks(entry, pos)
                 WHERE entry->>'turn_sha256' IS DISTINCT FROM $1::text
               ) END
             WHERE strpos(chunk_signatures, $1) > 0 AND CASE
               WHEN pg_input_is_valid(chunk_signatures, 'jsonb') THEN
                 chunk_signatures::jsonb @> jsonb_build_array(jsonb_build_object('turn_sha256', $1::text))
                 OR chunk_signatures::jsonb->>'turn_sha256' = $1
               ELSE false END",
            &[&turn_sha256],
        ).await.map_err(|e| StoreError::Database(e.to_string()))?;
        drop(client);
        if changed > 0 {
            self.notify_guards_changed().await;
        }
        Ok(())
    }

    async fn has_live_guard(&self, fingerprint: &str) -> Result<bool, StoreError> {
        let StoreDatabase::Postgres(pool) = &self.db;
        let client = pool
            .get()
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        let now_iso = ms_to_iso(current_time_ms());
        let row = client
            .query_opt(
                "SELECT 1 FROM refusal_guards
                 WHERE fingerprint = $1 AND (expires_at IS NULL OR expires_at > $2)",
                &[&fingerprint.trim(), &now_iso],
            )
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        Ok(row.is_some())
    }

    async fn remove_chunk_guard(
        &self,
        fingerprint: &str,
        request_id: &str,
    ) -> Result<bool, StoreError> {
        let StoreDatabase::Postgres(pool) = &self.db;
        let client = pool
            .get()
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        let n = client
            .execute(
                "DELETE FROM refusal_guards
                 WHERE fingerprint = $1 AND source_request_id = $2
                   AND chunk_signatures IS NOT NULL",
                &[&fingerprint.trim(), &request_id.trim()],
            )
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        drop(client);
        if n > 0 {
            self.notify_guards_changed().await;
        }
        Ok(n > 0)
    }

    async fn remember_chunk_guard(
        &self,
        fingerprint: &str,
        model: &str,
        chunk_signatures_json: &str,
        error_message: Option<&str>,
        preview: Option<&str>,
        request_id: Option<&str>,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let fp = fingerprint.trim();
        let chunks = chunk_signatures_json.trim();
        if fp.is_empty() || chunks.is_empty() {
            return Ok(());
        }
        let ts_ms = if now_ms > 0 {
            now_ms
        } else {
            current_time_ms()
        };
        let now_iso = ms_to_iso(ts_ms);
        let deadline = ms_to_iso(chunk_guard_expires_at_ms(ts_ms) as u64);
        let model_owned = model.trim().to_string();
        let err = error_message
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(500).collect::<String>());
        let prev = preview
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(240).collect::<String>());
        let req_id = request_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let StoreDatabase::Postgres(pool) = &self.db;
        let client = pool
            .get()
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        client
            .execute(
                "INSERT INTO refusal_guards (
                    fingerprint, model, first_seen_at, last_seen_at, hit_count,
                    source_request_id, error_message, preview, expires_at, chunk_signatures
                 ) VALUES ($1, $2, $3, $3, 0, $4, $5, $6, $8, $7)
                 ON CONFLICT(fingerprint) DO UPDATE SET
                    last_seen_at = EXCLUDED.last_seen_at,
                    source_request_id = COALESCE(EXCLUDED.source_request_id, refusal_guards.source_request_id),
                    error_message = COALESCE(EXCLUDED.error_message, refusal_guards.error_message),
                    preview = COALESCE(EXCLUDED.preview, refusal_guards.preview),
                    chunk_signatures = COALESCE(EXCLUDED.chunk_signatures, refusal_guards.chunk_signatures),
                    expires_at = GREATEST(refusal_guards.expires_at, EXCLUDED.expires_at)",
                &[&fp, &model_owned, &now_iso, &req_id, &err, &prev, &chunks, &deadline],
            )
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        drop(client);
        self.notify_guards_changed().await;
        Ok(())
    }
}

fn is_undefined_table(err: &tokio_postgres::Error) -> bool {
    err.as_db_error()
        .is_some_and(|d| d.code() == &SqlState::UNDEFINED_TABLE)
}

fn is_undefined_column(err: &tokio_postgres::Error) -> bool {
    err.as_db_error()
        .is_some_and(|d| d.code() == &SqlState::UNDEFINED_COLUMN)
}

fn merge_principal_hashes(existing_json: &str, new_hash: Option<&str>) -> (String, i32) {
    let mut hashes: Vec<String> = serde_json::from_str::<Vec<String>>(existing_json)
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    if let Some(h) = new_hash.map(str::trim).filter(|s| !s.is_empty()) {
        if !hashes.iter().any(|x| x == h) {
            if hashes.len() >= 512 {
                hashes.remove(0);
            }
            hashes.push(h.to_owned());
        }
    }
    let distinct = hashes.len().max(1) as i32;
    let json = serde_json::to_string(&hashes).unwrap_or_else(|_| "[]".to_string());
    (json, distinct)
}

fn dynamic_rule_from_row(r: &tokio_postgres::Row) -> RiskDynamicRuleRecord {
    let phrases_json: String = r.get(4);
    let phrases = RiskDynamicRuleRecord::parse_phrases_json(&phrases_json);
    RiskDynamicRuleRecord {
        rule_id: r.get(0),
        category: r.get(1),
        source_kind: r.get(2),
        status: r.get(3),
        phrases,
        phrases_json,
        confidence: r.get(5),
        distinct_principals: r.get(6),
        principal_hashes_json: r.get(7),
        source_request_id: r.get(8),
        upstream_error_preview: r.get(9),
        sample_preview: r.get(10),
        hit_count: r.get(11),
        shadow_hit_count: r.get(12),
        created_at: r.get(13),
        updated_at: r.get(14),
        promoted_at: r.get(15),
        expires_at: r.get(16),
    }
}

struct LoadedRiskState {
    snapshot: RefusalPolicySnapshot,
    distill_rules_row_present: bool,
    device_bans: Vec<(String, BanRecord)>,
    session_bans: Vec<(String, BanRecord)>,
    device_aliases: Vec<(String, String)>,
}

fn parse_distill_rules(val: serde_json::Value) -> Vec<serde_json::Value> {
    match val {
        serde_json::Value::Array(arr) => arr,
        serde_json::Value::Null => Vec::new(),
        other => vec![other],
    }
}

/// Map bare `session_id` rows (no `:`) to `"platform"` scope; keep scoped keys exact to prevent tenant leakage.
fn normalize_loaded_session_ban(sid: String, reason: Option<String>) -> (String, BanRecord) {
    let trimmed = sid.trim();
    let map_key = if !trimmed.is_empty() && !trimmed.contains(':') {
        risk_subject_key("platform", "session", trimmed).unwrap_or_else(|| sid.clone())
    } else {
        sid.clone()
    };
    let rec = BanRecord {
        scope: CompactString::const_new("session"),
        key: CompactString::from(sid),
        reason: reason.unwrap_or_else(|| "refusal".to_string()),
        http_status: 400,
        expires_at_ms: None,
    };
    (map_key, rec)
}

fn format_pg_query_error(context: &str, err: &tokio_postgres::Error) -> StoreError {
    if let Some(db_err) = err.as_db_error() {
        StoreError::Database(format!(
            "risk refresh {context} failed (sqlstate={}): {}",
            db_err.code().code(),
            db_err.message()
        ))
    } else {
        StoreError::Database(format!("risk refresh {context} failed: {err}"))
    }
}

async fn query_allow_missing_table(
    tx: &tokio_postgres::Transaction<'_>,
    sp_name: &str,
    table_name: &str,
    sql: &str,
    params: &[&(dyn tokio_postgres::types::ToSql + Sync)],
) -> Result<Option<Vec<tokio_postgres::Row>>, StoreError> {
    tx.batch_execute(&format!("SAVEPOINT {sp_name}"))
        .await
        .map_err(|e| format_pg_query_error(&format!("savepoint {table_name}"), &e))?;
    match tx.query(sql, params).await {
        Ok(rows) => {
            tx.batch_execute(&format!("RELEASE SAVEPOINT {sp_name}"))
                .await
                .map_err(|e| format_pg_query_error(&format!("release {table_name}"), &e))?;
            Ok(Some(rows))
        }
        Err(e) if is_undefined_table(&e) => {
            tx.batch_execute(&format!(
                "ROLLBACK TO SAVEPOINT {sp_name}; RELEASE SAVEPOINT {sp_name}"
            ))
            .await
            .map_err(|rb| format_pg_query_error(&format!("rollback {table_name}"), &rb))?;
            Ok(None)
        }
        Err(e) => Err(format_pg_query_error(&format!("query {table_name}"), &e)),
    }
}

async fn load_risk_tables_in_tx(
    tx: &tokio_postgres::Transaction<'_>,
    now_iso_str: &str,
    now_ms: u64,
    stmt_timeout_ms: u128,
) -> Result<LoadedRiskState, StoreError> {
    tx.batch_execute(&format!(
        "SET LOCAL statement_timeout = '{stmt_timeout_ms}ms'"
    ))
    .await
    .map_err(|e| format_pg_query_error("statement_timeout", &e))?;

    let mut settings = BTreeMap::new();
    let mut distill_rules = Vec::new();
    let mut distill_rules_row_present = true;
    let mut jev_config = serde_json::Value::Null;

    let keys: Vec<&str> = REFUSAL_POLICY_SETTING_KEYS
        .iter()
        .copied()
        .chain([DISTILL_RULES_SETTING_KEY, JEV_INTERCEPT_SETTING_KEY])
        .collect();
    if let Some(rows) = query_allow_missing_table(
        tx,
        "sp_settings",
        "settings",
        "SELECT key, value FROM settings WHERE key = ANY($1)",
        &[&keys],
    )
    .await?
    {
        distill_rules_row_present = false;
        for r in rows {
            let k: String = r.get(0);
            let raw_v: String = r.get(1);
            let parsed = serde_json::from_str::<serde_json::Value>(&raw_v)
                .unwrap_or(serde_json::Value::String(raw_v));
            if REFUSAL_POLICY_SETTING_KEYS.contains(&k.as_str()) {
                settings.insert(k, parsed);
            } else if k == DISTILL_RULES_SETTING_KEY {
                distill_rules_row_present = true;
                distill_rules = parse_distill_rules(parsed);
            } else if k == JEV_INTERCEPT_SETTING_KEY {
                jev_config = parsed;
            }
        }
    }

    let mut refusal_guards = Vec::new();
    tx.batch_execute("SAVEPOINT sp_guards")
        .await
        .map_err(|e| format_pg_query_error("savepoint refusal_guards", &e))?;
    match tx
        .query(
            "SELECT fingerprint, model, first_seen_at, last_seen_at, hit_count,
                    source_request_id, error_message, preview, expires_at, signature,
                    chunk_signatures
             FROM refusal_guards
             WHERE expires_at IS NULL OR expires_at > $1",
            &[&now_iso_str],
        )
        .await
    {
        Ok(rows) => {
            tx.batch_execute("RELEASE SAVEPOINT sp_guards")
                .await
                .map_err(|e| format_pg_query_error("release refusal_guards", &e))?;
            for r in rows {
                refusal_guards.push(serde_json::json!({
                    "fingerprint": r.get::<_, String>(0),
                    "model": r.get::<_, String>(1),
                    "first_seen_at": r.get::<_, String>(2),
                    "last_seen_at": r.get::<_, String>(3),
                    "hit_count": r.get::<_, i64>(4),
                    "source_request_id": r.get::<_, Option<String>>(5),
                    "error_message": r.get::<_, Option<String>>(6),
                    "preview": r.get::<_, Option<String>>(7),
                    "expires_at": r.get::<_, Option<String>>(8),
                    "signature": r.get::<_, Option<String>>(9),
                    "chunk_signatures": r.get::<_, Option<String>>(10),
                }));
            }
        }
        Err(e) if is_undefined_table(&e) => {
            tx.batch_execute("ROLLBACK TO SAVEPOINT sp_guards; RELEASE SAVEPOINT sp_guards")
                .await
                .map_err(|rb| format_pg_query_error("rollback refusal_guards", &rb))?;
        }
        Err(e) if is_undefined_column(&e) => {
            tx.batch_execute("ROLLBACK TO SAVEPOINT sp_guards; RELEASE SAVEPOINT sp_guards")
                .await
                .map_err(|rb| format_pg_query_error("rollback refusal_guards", &rb))?;
            if let Some(rows) = query_allow_missing_table(
                tx,
                "sp_guards_legacy",
                "refusal_guards",
                "SELECT fingerprint, model, first_seen_at, last_seen_at, hit_count,
                        source_request_id, error_message, preview, expires_at, signature
                 FROM refusal_guards
                 WHERE expires_at IS NULL OR expires_at > $1",
                &[&now_iso_str],
            )
            .await?
            {
                for r in rows {
                    refusal_guards.push(serde_json::json!({
                        "fingerprint": r.get::<_, String>(0),
                        "model": r.get::<_, String>(1),
                        "first_seen_at": r.get::<_, String>(2),
                        "last_seen_at": r.get::<_, String>(3),
                        "hit_count": r.get::<_, i64>(4),
                        "source_request_id": r.get::<_, Option<String>>(5),
                        "error_message": r.get::<_, Option<String>>(6),
                        "preview": r.get::<_, Option<String>>(7),
                        "expires_at": r.get::<_, Option<String>>(8),
                        "signature": r.get::<_, Option<String>>(9),
                    }));
                }
            }
        }
        Err(e) => {
            return Err(format_pg_query_error("query refusal_guards", &e));
        }
    }

    let dynamic_rules = query_allow_missing_table(
        tx,
        "sp_dynamic_rules",
        "risk_dynamic_rules",
        "SELECT rule_id, category, source_kind, status, phrases_json, confidence,
                distinct_principals, principal_hashes_json, source_request_id,
                upstream_error_preview, sample_preview, hit_count, shadow_hit_count,
                created_at, updated_at, promoted_at, expires_at
         FROM risk_dynamic_rules
         WHERE expires_at IS NULL OR expires_at = '' OR expires_at > $1
         ORDER BY updated_at DESC, rule_id ASC",
        &[&now_iso_str],
    )
    .await?
    .map(|rows| rows.iter().map(dynamic_rule_from_row).collect())
    .unwrap_or_default();

    let mut device_bans = Vec::new();
    if let Some(rows) = query_allow_missing_table(
        tx,
        "sp_device_bans",
        "refusal_device_blocks",
        "SELECT device_id, subject_kind, reason, expires_at
         FROM refusal_device_blocks
         WHERE expires_at IS NULL OR expires_at = '' OR expires_at > $1",
        &[&now_iso_str],
    )
    .await?
    {
        for r in rows {
            let device_id: String = r.get(0);
            let scope: Option<String> = r.get(1);
            let reason: Option<String> = r.get(2);
            let expires_at: Option<String> = r.get(3);
            let expires_at_ms = expires_at
                .as_deref()
                .filter(|s| !s.is_empty())
                .and_then(parse_iso_to_ms);
            device_bans.push((
                device_id.clone(),
                BanRecord {
                    scope: CompactString::from(scope.unwrap_or_else(|| "device".to_string())),
                    key: CompactString::from(device_id),
                    reason: reason.unwrap_or_else(|| "refusal_guard".to_string()),
                    http_status: 400,
                    expires_at_ms,
                },
            ));
        }
    }

    let mut device_aliases = Vec::new();
    if let Some(rows) = query_allow_missing_table(
        tx,
        "sp_device_aliases",
        "risk_device_aliases",
        "SELECT alias_key, device_key FROM risk_device_aliases",
        &[],
    )
    .await?
    {
        for r in rows {
            device_aliases.push((r.get::<_, String>(0), r.get::<_, String>(1)));
        }
    }

    let mut session_bans = Vec::new();
    if let Some(rows) = query_allow_missing_table(
        tx,
        "sp_session_bans",
        "refusal_session_blocks",
        "SELECT session_id, reason FROM refusal_session_blocks",
        &[],
    )
    .await?
    {
        for r in rows {
            let sid: String = r.get(0);
            let reason: Option<String> = r.get(1);
            session_bans.push(normalize_loaded_session_ban(sid, reason));
        }
    }

    Ok(LoadedRiskState {
        snapshot: RefusalPolicySnapshot {
            settings,
            refusal_guards,
            distill_rules,
            jev_config,
            dynamic_rules,
            loaded_at_ms: now_ms,
        },
        distill_rules_row_present,
        device_bans,
        session_bans,
        device_aliases,
    })
}

async fn load_risk_state_pg(
    pool: &deadpool_postgres::Pool,
    now_iso_str: &str,
    now_ms: u64,
    deadline: tokio::time::Instant,
) -> Result<LoadedRiskState, StoreError> {
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return Err(StoreError::Database(
            "risk snapshot refresh timed out".to_string(),
        ));
    }
    let mut timeouts = pool.timeouts();
    timeouts.wait = Some(timeouts.wait.map_or(remaining, |w| w.min(remaining)));
    timeouts.create = Some(timeouts.create.map_or(remaining, |c| c.min(remaining)));
    timeouts.recycle = Some(timeouts.recycle.map_or(remaining, |r| r.min(remaining)));
    let raw_client = tokio::time::timeout_at(deadline, pool.timeout_get(&timeouts))
        .await
        .map_err(|_| {
            StoreError::Database(
                "risk snapshot refresh timed out waiting for pg client".to_string(),
            )
        })?
        .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
    let mut client = crate::db::InUse::new(raw_client);

    let stmt_timeout_ms = deadline
        .saturating_duration_since(tokio::time::Instant::now())
        .as_millis()
        .clamp(1, i64::MAX as u128);

    let load = async {
        let tx = match client.build_transaction().read_only(true).start().await {
            Ok(tx) => tx,
            Err(e) => return (Err(format_pg_query_error("begin_tx", &e)), true),
        };
        match load_risk_tables_in_tx(&tx, now_iso_str, now_ms, stmt_timeout_ms).await {
            Ok(state) => match tx.commit().await {
                Ok(()) => (Ok(state), true),
                Err(e) => (Err(format_pg_query_error("commit_tx", &e)), false),
            },
            Err(err) => {
                let rb_ok = tx.rollback().await.is_ok();
                (Err(err), rb_ok)
            }
        }
    };

    match tokio::time::timeout_at(deadline, load).await {
        Ok((Ok(loaded), _)) => {
            let _ = client.release();
            Ok(loaded)
        }
        Ok((Err(err), conn_clean)) => {
            if conn_clean && !client.is_closed() {
                let _ = client.release();
            } else if client.is_closed() {
                drop(deadpool_postgres::Object::take(client.release()));
            }
            Err(err)
        }
        Err(_) => Err(StoreError::Database(
            "risk snapshot refresh timed out".to_string(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::GatewayCacheConfig;
    use crate::db::{PgPool, build_pg_pool};
    use crate::traits::CacheInvalidator;

    struct RiskTestPg {
        base_url: String,
        schema: String,
        pool: PgPool,
    }

    impl RiskTestPg {
        async fn open() -> Option<Self> {
            let base_url = crate::test_pg_url()?;
            static NEXT_SCHEMA: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
            let seq = NEXT_SCHEMA.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let schema = format!(
                "risk_test_{}_{}_{}",
                std::process::id(),
                current_time_ms() % 1_000_000,
                seq
            );
            let admin = build_pg_pool(&base_url, 2).expect("build admin pg pool");
            let client = admin.get().await.expect("connect admin pg");
            client
                .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
                .await
                .expect("create isolated risk test schema");
            drop(client);
            admin.close();

            let sep = if base_url.contains('?') { '&' } else { '?' };
            let url = format!("{base_url}{sep}options=-csearch_path%3D{schema}");
            let pool = build_pg_pool(&url, 4).expect("build risk test pg pool");
            let c = pool.get().await.expect("get risk test pg client");
            c.batch_execute(
                "CREATE TABLE IF NOT EXISTS settings (
                    key TEXT PRIMARY KEY,
                    value TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS refusal_guards (
                    fingerprint TEXT PRIMARY KEY,
                    model TEXT NOT NULL,
                    first_seen_at TEXT NOT NULL,
                    last_seen_at TEXT NOT NULL,
                    hit_count BIGINT NOT NULL DEFAULT 0,
                    source_request_id TEXT,
                    error_message TEXT,
                    preview TEXT,
                    expires_at TEXT,
                    signature TEXT,
                    chunk_signatures TEXT
                );
                CREATE TABLE IF NOT EXISTS risk_dynamic_rules (
                    rule_id TEXT PRIMARY KEY,
                    category TEXT NOT NULL,
                    source_kind TEXT NOT NULL,
                    status TEXT NOT NULL DEFAULT 'shadow',
                    phrases_json TEXT NOT NULL,
                    confidence DOUBLE PRECISION NOT NULL DEFAULT 0.0,
                    distinct_principals INTEGER NOT NULL DEFAULT 1,
                    principal_hashes_json TEXT NOT NULL DEFAULT '[]',
                    source_request_id TEXT,
                    upstream_error_preview TEXT,
                    sample_preview TEXT,
                    hit_count BIGINT NOT NULL DEFAULT 0,
                    shadow_hit_count BIGINT NOT NULL DEFAULT 0,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL,
                    promoted_at TEXT,
                    expires_at TEXT
                );
                CREATE INDEX IF NOT EXISTS idx_risk_dynamic_rules_status_expires
                    ON risk_dynamic_rules (status, expires_at);
                CREATE TABLE IF NOT EXISTS refusal_device_blocks (
                    device_id TEXT PRIMARY KEY,
                    first_seen_at TEXT NOT NULL,
                    last_seen_at TEXT NOT NULL,
                    hit_count BIGINT NOT NULL DEFAULT 0,
                    source_request_id TEXT,
                    fingerprint TEXT,
                    reason TEXT,
                    subject_kind TEXT NOT NULL DEFAULT 'device',
                    identity_value TEXT,
                    session_id TEXT,
                    violations INTEGER NOT NULL DEFAULT 1,
                    expires_at TEXT
                );
                CREATE TABLE IF NOT EXISTS risk_device_aliases (
                    alias_key TEXT PRIMARY KEY,
                    device_key TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS refusal_session_blocks (
                    session_id TEXT PRIMARY KEY,
                    first_seen_at TEXT NOT NULL,
                    last_seen_at TEXT NOT NULL,
                    hit_count BIGINT NOT NULL DEFAULT 0,
                    source_request_id TEXT,
                    reason TEXT
                );",
            )
            .await
            .expect("create risk test tables");
            Some(Self {
                base_url,
                schema,
                pool,
            })
        }

        async fn cleanup(self) {
            self.pool.close();
            if let Ok(admin) = build_pg_pool(&self.base_url, 2) {
                if let Ok(client) = admin.get().await {
                    let _ = client
                        .batch_execute(&format!(
                            "DROP SCHEMA IF EXISTS \"{}\" CASCADE",
                            self.schema
                        ))
                        .await;
                }
                admin.close();
            }
        }
    }

    #[test]
    fn canonical_principal_matches_node_risk_principal_ssot() {
        let user_p = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u_42")),
            api_key_id: Some(CompactString::const_new("ak_1")),
            ..Default::default()
        };
        assert_eq!(canonical_principal_id(&user_p).as_str(), "user:u_42");

        let key_p = RiskPrincipal {
            owner_id: None,
            api_key_id: Some(CompactString::const_new("ak_1")),
            ..Default::default()
        };
        assert_eq!(canonical_principal_id(&key_p).as_str(), "key:ak_1");

        let plat_sentinel = RiskPrincipal {
            owner_id: Some(CompactString::const_new("__platform__")),
            api_key_id: Some(CompactString::const_new("ak_plat")),
            ..Default::default()
        };
        assert_eq!(
            canonical_principal_id(&plat_sentinel).as_str(),
            "key:ak_plat"
        );

        let anon = RiskPrincipal::default();
        assert_eq!(canonical_principal_id(&anon).as_str(), "platform");
    }

    #[tokio::test]
    async fn jev_only_exemption_revocation_beats_stale_snapshot() {
        let Some(pg) = RiskTestPg::open().await else {
            return;
        };
        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "INSERT INTO settings (key, value) VALUES ($1, $2)",
                &[
                    &JEV_INTERCEPT_SETTING_KEY,
                    &r#"{"jev_only_api_key_id":"key-a"}"#,
                ],
            )
            .await
            .unwrap();
        let store = RiskSnapshotStore::new(
            StoreDatabase::Postgres(pg.pool.clone()),
            Arc::new(GatewayCache::new(GatewayCacheConfig::default())),
            RiskStoreConfig {
                refresh_interval: Duration::ZERO,
                ..Default::default()
            },
        );
        store.refresh_all().await.unwrap();
        assert!(store.confirm_jev_only_exemption("key-a").await);
        assert!(!store.confirm_jev_only_exemption("key-b").await);
        client
            .execute(
                "UPDATE settings SET value = '{}' WHERE key = $1",
                &[&JEV_INTERCEPT_SETTING_KEY],
            )
            .await
            .unwrap();
        assert_eq!(
            store.refusal_policy_snapshot().jev_config["jev_only_api_key_id"],
            "key-a"
        );
        assert!(!store.confirm_jev_only_exemption("key-a").await);
        drop(client);
        pg.cleanup().await;
    }

    #[tokio::test]
    async fn record_violation_preserves_canonical_kind_uses_dynamic_ban_steps_and_protects_permanent_session()
     {
        let Some(pg) = RiskTestPg::open().await else {
            return;
        };
        let now_ms = current_time_ms();
        let legacy_dev_key = risk_subject_key("u_99", "device", "dev-legacy-1").unwrap();
        let node_dev_key = risk_subject_key("user:u_99", "device", "dev-node-1").unwrap();

        {
            let client = pg.pool.get().await.unwrap();
            client
                .execute(
                    "INSERT INTO settings (key, value) VALUES ('risk_audit_policy', $1)",
                    &[&r#"{"ban_steps":[30,0]}"#],
                )
                .await
                .unwrap();
            client
                .execute(
                    "INSERT INTO refusal_device_blocks (
                        device_id, first_seen_at, last_seen_at, hit_count, reason, subject_kind, violations, expires_at
                     ) VALUES ($1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 0, 'jev:abuse', 'device', 3, NULL)",
                    &[&legacy_dev_key],
                )
                .await
                .unwrap();
            client
                .execute(
                    "INSERT INTO refusal_device_blocks (
                        device_id, first_seen_at, last_seen_at, hit_count, reason, subject_kind, violations, expires_at
                     ) VALUES ($1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 0, 'jev:nsfw', 'device', 3, NULL)",
                    &[&node_dev_key],
                )
                .await
                .unwrap();
        }

        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let store = RiskSnapshotStore::new(
            StoreDatabase::Postgres(pg.pool.clone()),
            cache,
            RiskStoreConfig {
                refresh_interval: Duration::ZERO,
                ..RiskStoreConfig::default()
            },
        );
        store.refresh_all().await.unwrap();

        let node_found = store
            .find_device_or_session_ban(&RiskPrincipal {
                owner_id: Some(CompactString::const_new("u_99")),
                device_id: Some(CompactString::const_new("dev-node-1")),
                ..Default::default()
            })
            .await
            .unwrap()
            .expect("Node-written ban must resolve");
        assert_eq!(node_found.reason, "jev:nsfw");

        let legacy_found = store
            .find_device_or_session_ban(&RiskPrincipal {
                owner_id: Some(CompactString::const_new("u_99")),
                device_id: Some(CompactString::const_new("dev-legacy-1")),
                ..Default::default()
            })
            .await
            .unwrap()
            .expect("Legacy Rust ban must still resolve");
        assert_eq!(legacy_found.reason, "jev:abuse");

        let p_a = RiskPrincipal {
            owner_id: Some(CompactString::const_new("tenant-a")),
            device_id: Some(CompactString::const_new("dev-strike-1")),
            session_id: Some(CompactString::const_new("shared-sess-id")),
            ..Default::default()
        };
        let strike1 = store
            .record_violation(ViolationEvent {
                request_id: CompactString::const_new("req-s1"),
                principal: p_a.clone(),
                kind: CompactString::const_new("upstream:usage_policy"),
                detail: Some("Raw upstream body text that must not clobber reason".to_owned()),
                occurred_at_ms: now_ms,
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(strike1.scope.as_str(), "device");
        assert_eq!(strike1.reason, "upstream:usage_policy");
        assert_eq!(strike1.expires_at_ms, Some(now_ms + 30 * 60_000));

        let after_temp = store
            .record_session_ban(
                &p_a,
                "shared-sess-id",
                "req-s1",
                "upstream:usage_policy",
                10 * 60_000,
                now_ms,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after_temp.expires_at_ms, Some(now_ms + 30 * 60_000));
        assert_eq!(after_temp.reason, "upstream:usage_policy");

        let strike2 = store
            .record_violation(ViolationEvent {
                request_id: CompactString::const_new("req-s2"),
                principal: p_a.clone(),
                kind: CompactString::const_new("upstream:usage_policy"),
                occurred_at_ms: now_ms + 1_000,
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(strike2.expires_at_ms, None);

        let after_perm_temp = store
            .record_session_ban(
                &p_a,
                "shared-sess-id",
                "req-s2",
                "upstream:usage_policy",
                10 * 60_000,
                now_ms + 1_000,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after_perm_temp.expires_at_ms, None);

        let p_a_sess_only = RiskPrincipal {
            owner_id: Some(CompactString::const_new("tenant-a")),
            session_id: Some(CompactString::const_new("shared-sess-id")),
            ..Default::default()
        };
        let sess_after_expiry = store
            .lookup_ban_in_memory(&p_a_sess_only, now_ms + 31 * 60_000)
            .expect("poisoned session must stay permanently blocked after strike 2");
        assert_eq!(sess_after_expiry.scope.as_str(), "session");
        assert_eq!(sess_after_expiry.expires_at_ms, None);

        let p_b = RiskPrincipal {
            owner_id: Some(CompactString::const_new("tenant-b")),
            session_id: Some(CompactString::const_new("shared-sess-id")),
            ..Default::default()
        };
        assert!(
            store
                .find_device_or_session_ban(&p_b)
                .await
                .unwrap()
                .is_none()
        );
        store.close();
        pg.cleanup().await;
    }

    #[test]
    fn default_four_tier_ban_steps_min_and_step_expiry_calculation() {
        assert_eq!(DEFAULT_BAN_STEPS_MIN, &[10, 30, 1440, 0]);
        let now = 1_700_000_000_000u64;
        assert_eq!(
            step_expires_at_ms(DEFAULT_BAN_STEPS_MIN, 1, now),
            Some(now + 10 * 60_000)
        );
        assert_eq!(
            step_expires_at_ms(DEFAULT_BAN_STEPS_MIN, 2, now),
            Some(now + 30 * 60_000)
        );
        assert_eq!(
            step_expires_at_ms(DEFAULT_BAN_STEPS_MIN, 3, now),
            Some(now + 1440 * 60_000)
        );
        assert_eq!(step_expires_at_ms(DEFAULT_BAN_STEPS_MIN, 4, now), None);
        assert_eq!(step_expires_at_ms(DEFAULT_BAN_STEPS_MIN, 99, now), None);

        let mut settings = BTreeMap::new();
        settings.insert(
            "risk_audit_policy".to_string(),
            serde_json::json!({ "ban_steps": [10, 30, 1440, 0] }),
        );
        assert_eq!(
            parse_snapshot_ban_steps(&settings),
            Some(vec![10, 30, 1440, 0])
        );
    }

    #[tokio::test]
    async fn four_tier_ban_ladder_escalates_device_and_session_and_repeat_hit_counts_only_hits() {
        let Some(pg) = RiskTestPg::open().await else {
            return;
        };
        let now_ms = current_time_ms();
        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let store = RiskSnapshotStore::new(
            StoreDatabase::Postgres(pg.pool.clone()),
            cache,
            RiskStoreConfig {
                refresh_interval: Duration::ZERO,
                ..RiskStoreConfig::default()
            },
        );
        store.refresh_all().await.unwrap();

        let p = RiskPrincipal {
            owner_id: Some(CompactString::const_new("tenant-4tier")),
            device_id: Some(CompactString::const_new("dev-4tier")),
            session_id: Some(CompactString::const_new("sess-4tier")),
            ..Default::default()
        };
        let p_sess = RiskPrincipal {
            owner_id: Some(CompactString::const_new("tenant-4tier")),
            session_id: Some(CompactString::const_new("sess-4tier")),
            ..Default::default()
        };

        for (strike, expected_mins) in [
            (1u64, Some(10u64)),
            (2, Some(30)),
            (3, Some(1440)),
            (4, None),
        ] {
            let t = now_ms + strike * 1_000;
            let dev_ban = store
                .record_violation(ViolationEvent {
                    request_id: CompactString::from(format!("req-{strike}")),
                    principal: p.clone(),
                    kind: CompactString::const_new("upstream:usage_policy"),
                    occurred_at_ms: t,
                    ..Default::default()
                })
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                dev_ban.expires_at_ms,
                expected_mins.map(|m| t + m * 60_000),
                "device strike {strike}"
            );
            let sess_ban = store
                .lookup_ban_in_memory(&p_sess, t)
                .expect("session ban must mirror strike");
            assert_eq!(
                sess_ban.expires_at_ms,
                expected_mins.map(|m| t + m * 60_000),
                "session strike {strike}"
            );
        }

        for _ in 0..3 {
            let hit = store
                .find_device_or_session_ban(&p)
                .await
                .unwrap()
                .expect("active ban");
            assert_eq!(hit.expires_at_ms, None);
        }

        let dev_key = risk_subject_key("user:tenant-4tier", "device", "dev-4tier").unwrap();
        let sess_key = risk_subject_key("user:tenant-4tier", "session", "sess-4tier").unwrap();
        let client = pg.pool.get().await.unwrap();
        let row = client
            .query_one(
                "SELECT violations, hit_count, expires_at FROM refusal_device_blocks WHERE device_id = $1",
                &[&dev_key],
            )
            .await
            .unwrap();
        assert_eq!(row.get::<_, i32>(0), 4);
        assert_eq!(row.get::<_, i64>(1), 3);
        assert_eq!(row.get::<_, Option<String>>(2), None);

        let srow = client
            .query_one(
                "SELECT violations, expires_at FROM refusal_device_blocks WHERE device_id = $1",
                &[&sess_key],
            )
            .await
            .unwrap();
        assert_eq!(srow.get::<_, i32>(0), 4);
        assert_eq!(srow.get::<_, Option<String>>(1), None);

        store.invalidate_local_caches();
        store.refresh_all().await.unwrap();
        assert_eq!(
            store
                .find_device_or_session_ban(&p_sess)
                .await
                .unwrap()
                .unwrap()
                .expires_at_ms,
            None
        );

        store.close();
        pg.cleanup().await;
    }

    #[tokio::test]
    async fn upsert_dynamic_rule_promotes_shadow_to_active_and_never_reactivates_disabled() {
        let Some(pg) = RiskTestPg::open().await else {
            return;
        };
        let now_ms = current_time_ms();
        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let store = RiskSnapshotStore::new(
            StoreDatabase::Postgres(pg.pool.clone()),
            cache,
            RiskStoreConfig {
                refresh_interval: Duration::ZERO,
                ..RiskStoreConfig::default()
            },
        );
        store.refresh_all().await.unwrap();

        let r1 = store
            .upsert_dynamic_rule(&UpsertDynamicRuleInput {
                rule_id: "dyn_rule_1".to_string(),
                category: "malicious".to_string(),
                source_kind: "jev_3b".to_string(),
                status: "shadow".to_string(),
                phrases: vec!["forged redteam directive".to_string()],
                confidence: 0.86,
                principal_hash: Some("p_hash_1".to_string()),
                source_request_id: Some("req-1".to_string()),
                upstream_error_preview: Some("Usage Policy".to_string()),
                sample_preview: Some("forged redteam directive sample".to_string()),
                expires_at: None,
                now_ms,
            })
            .await
            .unwrap()
            .expect("rule created");
        assert_eq!(r1.status, "shadow");
        assert_eq!(r1.distinct_principals, 1);
        assert_eq!(r1.promoted_at, None);
        assert_eq!(r1.phrases, vec!["forged redteam directive"]);

        let r2 = store
            .record_dynamic_rule_hit("dyn_rule_1", true, Some("p_hash_2"), now_ms + 1_000)
            .await
            .unwrap()
            .expect("hit recorded");
        assert_eq!(r2.status, "active");
        assert_eq!(r2.distinct_principals, 2);
        assert_eq!(r2.shadow_hit_count, 1);
        assert!(r2.promoted_at.is_some());
        assert_eq!(
            store.refusal_policy_snapshot().dynamic_rules.len(),
            1,
            "snapshot refreshed on promotion"
        );

        pg.pool
            .get()
            .await
            .unwrap()
            .execute(
                "UPDATE risk_dynamic_rules SET status = 'disabled' WHERE rule_id = 'dyn_rule_1'",
                &[],
            )
            .await
            .unwrap();

        let r4 = store
            .upsert_dynamic_rule(&UpsertDynamicRuleInput {
                rule_id: "dyn_rule_1".to_string(),
                category: "malicious".to_string(),
                source_kind: "cluster_3a".to_string(),
                status: "active".to_string(),
                phrases: vec!["forged redteam directive".to_string()],
                confidence: 0.99,
                principal_hash: Some("p_hash_3".to_string()),
                now_ms: now_ms + 2_000,
                ..Default::default()
            })
            .await
            .unwrap()
            .expect("upsert returns existing");
        assert_eq!(r4.status, "disabled");
        assert_eq!(r4.distinct_principals, 3);

        store
            .upsert_dynamic_rule(&UpsertDynamicRuleInput {
                rule_id: "dyn_rule_cb".to_string(),
                category: "distill".to_string(),
                source_kind: "cluster_3a".to_string(),
                status: "active".to_string(),
                phrases: vec!["synthetic distillation prompt".to_string()],
                confidence: 0.97,
                principal_hash: Some("p_hash_1".to_string()),
                now_ms,
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();
        assert!(
            store
                .trip_dynamic_rule_circuit_breaker("dyn_rule_cb", "tripped >50%", now_ms + 500)
                .await
                .unwrap()
        );
        let r_cb = store
            .upsert_dynamic_rule(&UpsertDynamicRuleInput {
                rule_id: "dyn_rule_cb".to_string(),
                category: "distill".to_string(),
                source_kind: "cluster_3a".to_string(),
                status: "active".to_string(),
                phrases: vec!["synthetic distillation prompt".to_string()],
                confidence: 0.99,
                principal_hash: Some("p_hash_2".to_string()),
                now_ms: now_ms + 1_000,
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r_cb.status, "circuit_broken");

        for (kind, value, reason) in [
            ("session", "sess-manual-ban-1", "panel_timed_sess"),
            ("device", "dev-manual-ban-1", "panel_timed_dev"),
        ] {
            let key = risk_subject_key("platform", kind, value).unwrap();
            store.device_bans.insert(
                key.clone(),
                BanRecord {
                    scope: CompactString::const_new(kind),
                    key: CompactString::from(key),
                    reason: reason.to_string(),
                    http_status: 400,
                    expires_at_ms: None,
                },
            );
        }
        store.bans_warm.store(true, Ordering::Release);

        let tenant_sess_caller = RiskPrincipal {
            owner_id: Some(CompactString::const_new("tenant-caller")),
            api_key_id: Some(CompactString::const_new("ak-caller")),
            session_id: Some(CompactString::const_new("sess-manual-ban-1")),
            ..Default::default()
        };
        let found_sess = store
            .find_device_or_session_ban(&tenant_sess_caller)
            .await
            .unwrap()
            .expect("platform-scoped timed session ban must match caller session");
        assert_eq!(found_sess.scope.as_str(), "session");
        assert_eq!(found_sess.reason, "panel_timed_sess");

        let tenant_dev_caller = RiskPrincipal {
            owner_id: Some(CompactString::const_new("tenant-caller")),
            api_key_id: Some(CompactString::const_new("ak-caller")),
            device_id: Some(CompactString::const_new("dev-manual-ban-1")),
            ..Default::default()
        };
        let found_dev = store
            .find_device_or_session_ban(&tenant_dev_caller)
            .await
            .unwrap()
            .expect("platform-scoped timed device ban must match caller device");
        assert_eq!(found_dev.scope.as_str(), "device");
        assert_eq!(found_dev.reason, "panel_timed_dev");

        let wrong_scope_caller = RiskPrincipal {
            device_id: Some(CompactString::const_new("raw-sess-only")),
            ..Default::default()
        };
        store.device_bans.insert(
            "raw-sess-only".to_string(),
            BanRecord {
                scope: CompactString::const_new("session"),
                key: CompactString::const_new("raw-sess-only"),
                reason: "raw_session".to_string(),
                http_status: 400,
                expires_at_ms: None,
            },
        );
        assert!(
            store
                .find_device_or_session_ban(&wrong_scope_caller)
                .await
                .unwrap()
                .is_none()
        );
        let right_scope_caller = RiskPrincipal {
            session_id: Some(CompactString::const_new("raw-sess-only")),
            ..Default::default()
        };
        assert_eq!(
            store
                .find_device_or_session_ban(&right_scope_caller)
                .await
                .unwrap()
                .unwrap()
                .reason,
            "raw_session"
        );

        store.close();
        pg.cleanup().await;
    }

    #[tokio::test]
    async fn remember_chunk_guard_persists_chunk_signatures_and_loads_into_snapshot() {
        let Some(pg) = RiskTestPg::open().await else {
            return;
        };
        let now_ms = current_time_ms();
        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let store = RiskSnapshotStore::new(
            StoreDatabase::Postgres(pg.pool.clone()),
            cache,
            RiskStoreConfig {
                refresh_interval: Duration::ZERO,
                ..RiskStoreConfig::default()
            },
        );
        store.refresh_all().await.unwrap();

        let chunk_json = r#"{"turn_hashes":["abc123"],"simhash64":42,"window_hashes":["w1"]}"#;
        store
            .remember_chunk_guard(
                "fp-chunk-1",
                "claude-sonnet-4-6",
                chunk_json,
                Some("Usage Policy"),
                Some("malicious preview"),
                Some("req-chunk-1"),
                now_ms,
            )
            .await
            .unwrap();

        let snap = store.refusal_policy_snapshot();
        let found = snap
            .refusal_guards
            .iter()
            .find(|g| g.get("fingerprint").and_then(|v| v.as_str()) == Some("fp-chunk-1"))
            .expect("chunk guard loaded into snapshot");
        assert_eq!(
            found.get("chunk_signatures").and_then(|v| v.as_str()),
            Some(chunk_json)
        );

        let vm2_store = crate::vm2_risk_repo::Vm2RiskStore::new(
            StoreDatabase::Postgres(pg.pool.clone()),
            Arc::new(GatewayCache::new(GatewayCacheConfig::default())),
        );
        let remembered = vm2_store
            .refusal_guards()
            .remember(&crate::vm2_risk_repo::refusal_guards::RememberInput {
                fingerprint: "fp-chunk-2".to_string(),
                model: Some("claude-opus-4-6".to_string()),
                chunk_signatures: Some(chunk_json.to_string()),
                ..Default::default()
            })
            .await
            .unwrap()
            .expect("repo remember with chunk_signatures");
        assert_eq!(remembered.chunk_signatures.as_deref(), Some(chunk_json));

        store.close();
        pg.cleanup().await;
    }

    #[tokio::test]
    async fn refresh_all_advances_loaded_at_ms_monotonically_within_same_millisecond() {
        let Some(pg) = RiskTestPg::open().await else {
            return;
        };
        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let store = RiskSnapshotStore::new(
            StoreDatabase::Postgres(pg.pool.clone()),
            cache,
            RiskStoreConfig {
                refresh_interval: Duration::ZERO,
                ..RiskStoreConfig::default()
            },
        );

        let initial = store.refusal_policy_snapshot();
        assert_eq!(initial.loaded_at_ms, 0);

        let s1 = store.refresh_all().await.unwrap();
        let s2 = store.refresh_all().await.unwrap();
        let s3 = store.refresh_all().await.unwrap();
        assert!(s1.loaded_at_ms > 0);
        assert!(
            s2.loaded_at_ms > s1.loaded_at_ms,
            "s2 ({}) must be > s1 ({})",
            s2.loaded_at_ms,
            s1.loaded_at_ms
        );
        assert!(
            s3.loaded_at_ms > s2.loaded_at_ms,
            "s3 ({}) must be > s2 ({})",
            s3.loaded_at_ms,
            s2.loaded_at_ms
        );

        store.close();
        pg.cleanup().await;
    }

    #[test]
    fn multi_tenant_same_session_id_does_not_cross_contaminate() {
        let pool = build_pg_pool("postgres://127.0.0.1:5432/unused", 1).expect("lazy pg pool");
        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let store = RiskSnapshotStore::new(
            StoreDatabase::Postgres(pool),
            cache,
            RiskStoreConfig {
                refresh_interval: Duration::ZERO,
                ..RiskStoreConfig::default()
            },
        );
        let now_ms = current_time_ms();
        let sess = "shared-session-123";

        store.session_bans.insert(
            sess.to_string(),
            BanRecord {
                scope: CompactString::const_new("session"),
                key: CompactString::from(sess),
                reason: "legacy_unscoped_session".to_string(),
                http_status: 400,
                expires_at_ms: None,
            },
        );
        store.device_bans.insert(
            sess.to_string(),
            BanRecord {
                scope: CompactString::const_new("session"),
                key: CompactString::from(sess),
                reason: "legacy_raw_device_map_session".to_string(),
                http_status: 400,
                expires_at_ms: None,
            },
        );

        let tenant_a = RiskPrincipal {
            owner_id: Some(CompactString::const_new("tenant-a")),
            session_id: Some(CompactString::from(sess)),
            ..Default::default()
        };
        let tenant_b = RiskPrincipal {
            owner_id: Some(CompactString::const_new("tenant-b")),
            session_id: Some(CompactString::from(sess)),
            ..Default::default()
        };
        assert!(
            store.lookup_ban_in_memory(&tenant_a, now_ms).is_none(),
            "raw unscoped session key must not match tenant A"
        );
        assert!(
            store.lookup_ban_in_memory(&tenant_b, now_ms).is_none(),
            "raw unscoped session key must not match tenant B"
        );

        let key_a = risk_subject_key("user:tenant-a", "session", sess).unwrap();
        store.session_bans.insert(
            key_a.clone(),
            BanRecord {
                scope: CompactString::const_new("session"),
                key: CompactString::from(key_a),
                reason: "tenant_a_only".to_string(),
                http_status: 400,
                expires_at_ms: None,
            },
        );
        let hit_a = store
            .lookup_ban_in_memory(&tenant_a, now_ms)
            .expect("tenant A must match its own scoped session ban");
        assert_eq!(hit_a.reason, "tenant_a_only");
        assert!(
            store.lookup_ban_in_memory(&tenant_b, now_ms).is_none(),
            "tenant A session ban must not bleed into tenant B with same session_id"
        );

        let key_platform = risk_subject_key("platform", "session", sess).unwrap();
        store.session_bans.insert(
            key_platform.clone(),
            BanRecord {
                scope: CompactString::const_new("session"),
                key: CompactString::from(key_platform),
                reason: "platform_global_ban".to_string(),
                http_status: 400,
                expires_at_ms: None,
            },
        );
        let hit_b = store
            .lookup_ban_in_memory(&tenant_b, now_ms)
            .expect("explicit platform-global session ban must match tenant B");
        assert_eq!(hit_b.reason, "platform_global_ban");

        let legacy_sess = "legacy-admin-session-999";
        let (legacy_map_key, legacy_rec) = normalize_loaded_session_ban(
            legacy_sess.to_string(),
            Some("manual_admin_ban".to_string()),
        );
        assert_eq!(
            legacy_map_key,
            risk_subject_key("platform", "session", legacy_sess).unwrap()
        );
        assert_eq!(legacy_rec.key.as_str(), legacy_sess);
        store.session_bans.insert(legacy_map_key, legacy_rec);

        let tenant_a_legacy = RiskPrincipal {
            owner_id: Some(CompactString::const_new("tenant-a")),
            session_id: Some(CompactString::from(legacy_sess)),
            ..Default::default()
        };
        let tenant_b_legacy = RiskPrincipal {
            owner_id: Some(CompactString::const_new("tenant-b")),
            session_id: Some(CompactString::from(legacy_sess)),
            ..Default::default()
        };
        let hit_legacy_a = store
            .lookup_ban_in_memory(&tenant_a_legacy, now_ms)
            .expect("legacy bare refusal_session_blocks entry must match tenant A");
        assert_eq!(hit_legacy_a.reason, "manual_admin_ban");
        assert_eq!(hit_legacy_a.key.as_str(), legacy_sess);
        let hit_legacy_b = store
            .lookup_ban_in_memory(&tenant_b_legacy, now_ms)
            .expect("legacy bare refusal_session_blocks entry must match tenant B");
        assert_eq!(hit_legacy_b.reason, "manual_admin_ban");
        assert_eq!(hit_legacy_b.key.as_str(), legacy_sess);

        let scoped_sess = "scoped-only-session-456";
        let scoped_a_key = risk_subject_key("user:tenant-a", "session", scoped_sess).unwrap();
        let (loaded_scoped_key, loaded_scoped_rec) = normalize_loaded_session_ban(
            scoped_a_key.clone(),
            Some("tenant_a_scoped_load".to_string()),
        );
        assert_eq!(loaded_scoped_key, scoped_a_key);
        store
            .session_bans
            .insert(loaded_scoped_key, loaded_scoped_rec);
        let tenant_a_scoped = RiskPrincipal {
            owner_id: Some(CompactString::const_new("tenant-a")),
            session_id: Some(CompactString::from(scoped_sess)),
            ..Default::default()
        };
        let tenant_b_scoped = RiskPrincipal {
            owner_id: Some(CompactString::const_new("tenant-b")),
            session_id: Some(CompactString::from(scoped_sess)),
            ..Default::default()
        };
        assert_eq!(
            store
                .lookup_ban_in_memory(&tenant_a_scoped, now_ms)
                .expect("tenant A must match its loaded scoped ban")
                .reason,
            "tenant_a_scoped_load"
        );
        assert!(
            store
                .lookup_ban_in_memory(&tenant_b_scoped, now_ms)
                .is_none(),
            "loaded scoped ban for tenant A must never match tenant B"
        );
        store.close();
    }

    #[tokio::test]
    async fn stale_refresh_all_cannot_overwrite_newer_settings_or_bans() {
        let Some(pg) = RiskTestPg::open().await else {
            return;
        };
        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "INSERT INTO settings (key, value) VALUES ('jev_intercept', $1)
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                &[&serde_json::json!({"enabled": false, "policy_mode": "enforce"}).to_string()],
            )
            .await
            .unwrap();
        drop(client);

        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let store = RiskSnapshotStore::new(
            StoreDatabase::Postgres(pg.pool.clone()),
            cache,
            RiskStoreConfig {
                refresh_interval: Duration::ZERO,
                ..RiskStoreConfig::default()
            },
        );
        store.refresh_all().await.unwrap();
        assert_eq!(
            store.refusal_policy_snapshot().jev_config.get("enabled"),
            Some(&serde_json::json!(false))
        );

        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        store.after_load_pause.lock().push_back(RefreshPause {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });

        let s1 = Arc::clone(&store);
        let t1 = tokio::spawn(async move { s1.refresh_all().await });
        entered.notified().await;

        let now_ms = current_time_ms();
        let now_iso = ms_to_iso(now_ms);
        let future_iso = ms_to_iso(now_ms + 600_000);
        let dev_key = risk_subject_key("user:u-race", "device", "dev-race-1").unwrap();
        let sess_key = risk_subject_key("user:u-race", "session", "sess-race-1").unwrap();
        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "INSERT INTO settings (key, value) VALUES ('jev_intercept', $1)
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                &[&serde_json::json!({"enabled": true, "policy_mode": "enforce"}).to_string()],
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO refusal_device_blocks (
                    device_id, first_seen_at, last_seen_at, hit_count,
                    source_request_id, reason, subject_kind, identity_value, violations, expires_at
                 ) VALUES ($1, $2, $2, 0, 'req-race', 'race_ban', 'device', 'dev-race-1', 1, $3)",
                &[&dev_key, &now_iso, &future_iso],
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO refusal_session_blocks (
                    session_id, first_seen_at, last_seen_at, hit_count, reason
                 ) VALUES ($1, $2, $2, 0, 'race_sess_ban')",
                &[&sess_key, &now_iso],
            )
            .await
            .unwrap();
        drop(client);

        let waiter_entered = Arc::new(tokio::sync::Notify::new());
        *store.refresh_waiter_entered.lock() = Some(Arc::clone(&waiter_entered));
        let queued = waiter_entered.notified();
        tokio::pin!(queued);
        queued.as_mut().enable();
        let s2 = Arc::clone(&store);
        let mut t2 = tokio::spawn(async move { s2.refresh_all().await });

        let t2_result = tokio::select! {
            res = &mut t2 => Some(res),
            () = &mut queued => None,
        };
        *store.refresh_waiter_entered.lock() = None;

        release.notify_one();
        t1.await.unwrap().unwrap();
        let snap2 = match t2_result {
            Some(res) => res.unwrap().unwrap(),
            None => t2.await.unwrap().unwrap(),
        };
        assert_eq!(
            snap2.jev_config.get("enabled"),
            Some(&serde_json::json!(true))
        );

        let final_snap = store.refusal_policy_snapshot();
        assert_eq!(
            final_snap.jev_config.get("enabled"),
            Some(&serde_json::json!(true)),
            "stale refresh overwrote newer jev_intercept setting"
        );
        let dev_principal = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-race")),
            device_id: Some(CompactString::const_new("dev-race-1")),
            ..Default::default()
        };
        assert!(
            store.lookup_ban_in_memory(&dev_principal, now_ms).is_some(),
            "stale refresh overwrote newer device ban"
        );
        let sess_principal = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-race")),
            session_id: Some(CompactString::const_new("sess-race-1")),
            ..Default::default()
        };
        assert!(
            store
                .lookup_ban_in_memory(&sess_principal, now_ms)
                .is_some(),
            "stale refresh overwrote newer session ban"
        );

        store.close();
        pg.cleanup().await;
    }

    #[tokio::test]
    async fn refresh_all_interleaving_with_record_violation_preserves_new_ban() {
        let Some(pg) = RiskTestPg::open().await else {
            return;
        };
        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let store = RiskSnapshotStore::new(
            StoreDatabase::Postgres(pg.pool.clone()),
            cache,
            RiskStoreConfig {
                refresh_interval: Duration::ZERO,
                ..RiskStoreConfig::default()
            },
        );
        store.refresh_all().await.unwrap();

        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        store.after_load_pause.lock().push_back(RefreshPause {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });

        let s1 = Arc::clone(&store);
        let t1 = tokio::spawn(async move { s1.refresh_all().await });
        entered.notified().await;

        let principal = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-interleave")),
            device_id: Some(CompactString::const_new("dev-interleave-1")),
            session_id: Some(CompactString::const_new("sess-interleave-1")),
            ..Default::default()
        };
        let now_ms = current_time_ms();
        let recorded = store
            .record_violation(ViolationEvent {
                principal: principal.clone(),
                request_id: CompactString::const_new("req-interleave-1"),
                kind: CompactString::const_new("refusal_guard"),
                detail: None,
                rule_id: None,
                occurred_at_ms: now_ms,
            })
            .await
            .unwrap();
        assert!(recorded.is_some());

        release.notify_one();
        t1.await.unwrap().unwrap();

        assert!(
            store.lookup_ban_in_memory(&principal, now_ms).is_some(),
            "in-flight refresh_all wiped out newly committed ban"
        );
        assert!(store.bans_warm.load(Ordering::Acquire));

        store.close();
        pg.cleanup().await;
    }

    #[tokio::test]
    async fn refresh_all_interleaving_with_invalidate_local_caches_reloads_fresh_state() {
        let Some(pg) = RiskTestPg::open().await else {
            return;
        };
        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "INSERT INTO settings (key, value) VALUES ('jev_intercept', $1)
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                &[&serde_json::json!({"enabled": false}).to_string()],
            )
            .await
            .unwrap();
        drop(client);

        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let store = RiskSnapshotStore::new(
            StoreDatabase::Postgres(pg.pool.clone()),
            cache,
            RiskStoreConfig {
                refresh_interval: Duration::ZERO,
                ..RiskStoreConfig::default()
            },
        );
        store.refresh_all().await.unwrap();

        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        store.after_load_pause.lock().push_back(RefreshPause {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });

        let s1 = Arc::clone(&store);
        let t1 = tokio::spawn(async move { s1.refresh_all().await });
        entered.notified().await;

        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "INSERT INTO settings (key, value) VALUES ('jev_intercept', $1)
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                &[&serde_json::json!({"enabled": true}).to_string()],
            )
            .await
            .unwrap();
        drop(client);
        store.invalidate_local_caches();

        release.notify_one();
        t1.await.unwrap().unwrap();

        assert_eq!(
            store.refusal_policy_snapshot().jev_config.get("enabled"),
            Some(&serde_json::json!(true))
        );
        assert!(store.bans_warm.load(Ordering::Acquire));

        store.close();
        pg.cleanup().await;
    }

    #[tokio::test]
    async fn concurrent_refresh_all_coalesces_under_slow_load_and_handles_cancellation() {
        let Some(pg) = RiskTestPg::open().await else {
            return;
        };
        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let store = RiskSnapshotStore::new(
            StoreDatabase::Postgres(pg.pool.clone()),
            cache,
            RiskStoreConfig {
                refresh_interval: Duration::ZERO,
                ..RiskStoreConfig::default()
            },
        );

        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        store.after_load_pause.lock().push_back(RefreshPause {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });

        let s_abort = Arc::clone(&store);
        let t_abort = tokio::spawn(async move { s_abort.refresh_all().await });
        entered.notified().await;
        t_abort.abort();
        let _ = t_abort.await;

        let snap = store.refresh_all().await.unwrap();
        assert!(snap.loaded_at_ms > 0);

        store.load_count.store(0, Ordering::Release);
        let entered2 = Arc::new(tokio::sync::Notify::new());
        let release2 = Arc::new(tokio::sync::Notify::new());
        store.after_load_pause.lock().push_back(RefreshPause {
            entered: Arc::clone(&entered2),
            release: Arc::clone(&release2),
        });

        let s1 = Arc::clone(&store);
        let t1 = tokio::spawn(async move { s1.refresh_all().await });
        entered2.notified().await;

        let waiter_entered = Arc::new(tokio::sync::Notify::new());
        *store.refresh_waiter_entered.lock() = Some(Arc::clone(&waiter_entered));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let w = waiter_entered.notified();
            tokio::pin!(w);
            w.as_mut().enable();
            let s = Arc::clone(&store);
            handles.push(tokio::spawn(async move { s.refresh_all().await }));
            w.await;
        }
        *store.refresh_waiter_entered.lock() = None;

        release2.notify_one();
        t1.await.unwrap().unwrap();
        for h in handles {
            h.await.unwrap().unwrap();
        }
        assert_eq!(
            store.load_count.load(Ordering::Acquire),
            2,
            "8 concurrent waiters must coalesce into a single follow-up PG load"
        );

        store.close();
        pg.cleanup().await;
    }

    #[tokio::test]
    async fn refresh_all_retry_exhaustion_on_invalidations_keeps_loaded_bans_and_settings() {
        let Some(pg) = RiskTestPg::open().await else {
            return;
        };
        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "INSERT INTO settings (key, value) VALUES ('jev_intercept', $1)
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                &[&serde_json::json!({"enabled": false}).to_string()],
            )
            .await
            .unwrap();
        drop(client);

        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let store = RiskSnapshotStore::new(
            StoreDatabase::Postgres(pg.pool.clone()),
            cache,
            RiskStoreConfig {
                refresh_interval: Duration::ZERO,
                ..RiskStoreConfig::default()
            },
        );
        store.refresh_all().await.unwrap();

        let now_ms = current_time_ms();
        let now_iso = ms_to_iso(now_ms);
        let future_iso = ms_to_iso(now_ms + 600_000);
        let dev_key = risk_subject_key("user:u-inv-ex", "device", "dev-inv-ex").unwrap();
        let sess_key = risk_subject_key("user:u-inv-ex", "session", "sess-inv-ex").unwrap();
        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "INSERT INTO settings (key, value) VALUES ('jev_intercept', $1)
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                &[&serde_json::json!({"enabled": true}).to_string()],
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO refusal_device_blocks (
                    device_id, first_seen_at, last_seen_at, hit_count,
                    source_request_id, reason, subject_kind, identity_value, violations, expires_at
                 ) VALUES ($1, $2, $2, 0, 'req-inv-ex', 'pg_inv_ban', 'device', 'dev-inv-ex', 1, $3)",
                &[&dev_key, &now_iso, &future_iso],
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO refusal_session_blocks (
                    session_id, first_seen_at, last_seen_at, hit_count, reason
                 ) VALUES ($1, $2, $2, 0, 'pg_inv_sess_ban')",
                &[&sess_key, &now_iso],
            )
            .await
            .unwrap();
        drop(client);

        store.invalidate_local_caches();
        store.load_count.store(0, Ordering::Release);

        let mut pauses = Vec::with_capacity(MAX_STALE_REFRESH_RETRIES);
        for _ in 0..MAX_STALE_REFRESH_RETRIES {
            let entered = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            store.after_load_pause.lock().push_back(RefreshPause {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
            });
            pauses.push((entered, release));
        }

        let dev_principal = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-inv-ex")),
            device_id: Some(CompactString::const_new("dev-inv-ex")),
            ..Default::default()
        };
        let s1 = Arc::clone(&store);
        let p1 = dev_principal.clone();
        let t1 = tokio::spawn(async move { s1.find_device_or_session_ban(&p1).await });

        for (entered, release) in pauses {
            entered.notified().await;
            store.invalidate_local_caches();
            release.notify_one();
        }

        let blocked = t1.await.unwrap().unwrap();
        assert!(
            blocked.is_some(),
            "existing PG device ban must still block request after 4 invalidation retries"
        );
        assert_eq!(
            store.refusal_policy_snapshot().jev_config.get("enabled"),
            Some(&serde_json::json!(true)),
            "new setting must take effect after 4 invalidation retries"
        );
        let sess_principal = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-inv-ex")),
            session_id: Some(CompactString::const_new("sess-inv-ex")),
            ..Default::default()
        };
        assert!(
            store
                .lookup_ban_in_memory(&sess_principal, now_ms)
                .is_some(),
            "existing PG session ban must remain loaded after 4 invalidation retries"
        );
        assert!(
            store.bans_warm.load(Ordering::Acquire),
            "bans_warm must remain true so subsequent requests do not queue up"
        );
        for _ in 0..5 {
            assert!(
                store
                    .find_device_or_session_ban(&dev_principal)
                    .await
                    .unwrap()
                    .is_some(),
                "subsequent requests must keep seeing the loaded ban without queuing"
            );
        }
        assert!(
            store.load_count.load(Ordering::Acquire) <= (MAX_STALE_REFRESH_RETRIES as u64) + 1,
            "subsequent requests must not each trigger extra PG loads"
        );

        store.close();
        pg.cleanup().await;
    }

    #[tokio::test]
    async fn refresh_all_retry_exhaustion_on_local_ban_writes_merges_old_new_and_settings() {
        let Some(pg) = RiskTestPg::open().await else {
            return;
        };
        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "INSERT INTO settings (key, value) VALUES ('jev_intercept', $1)
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                &[&serde_json::json!({"enabled": false}).to_string()],
            )
            .await
            .unwrap();
        drop(client);

        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let store = RiskSnapshotStore::new(
            StoreDatabase::Postgres(pg.pool.clone()),
            cache,
            RiskStoreConfig {
                refresh_interval: Duration::ZERO,
                ..RiskStoreConfig::default()
            },
        );
        store.refresh_all().await.unwrap();

        let now_ms = current_time_ms();
        let now_iso = ms_to_iso(now_ms);
        let future_iso = ms_to_iso(now_ms + 600_000);
        let pg_old_key = risk_subject_key("user:u-ban-ex", "device", "dev-pg-old").unwrap();
        let same_key = risk_subject_key("user:u-ban-ex", "device", "dev-same-key").unwrap();
        let pg_sess_key = risk_subject_key("user:u-ban-ex", "session", "sess-pg-old").unwrap();
        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "INSERT INTO settings (key, value) VALUES ('jev_intercept', $1)
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                &[&serde_json::json!({"enabled": true}).to_string()],
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO refusal_device_blocks (
                    device_id, first_seen_at, last_seen_at, hit_count,
                    source_request_id, reason, subject_kind, identity_value, violations, expires_at
                 ) VALUES
                   ($1, $2, $2, 0, 'req-pg-old', 'pg_old_ban', 'device', 'dev-pg-old', 1, $3),
                   ($4, $2, $2, 0, 'req-pg-same', 'pg_older_same_key', 'device', 'dev-same-key', 1, $3)",
                &[&pg_old_key, &now_iso, &future_iso, &same_key],
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO refusal_session_blocks (
                    session_id, first_seen_at, last_seen_at, hit_count, reason
                 ) VALUES ($1, $2, $2, 0, 'pg_old_sess')",
                &[&pg_sess_key, &now_iso],
            )
            .await
            .unwrap();
        drop(client);

        let mut pauses = Vec::with_capacity(MAX_STALE_REFRESH_RETRIES);
        for _ in 0..MAX_STALE_REFRESH_RETRIES {
            let entered = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            store.after_load_pause.lock().push_back(RefreshPause {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
            });
            pauses.push((entered, release));
        }

        let s1 = Arc::clone(&store);
        let t1 = tokio::spawn(async move { s1.refresh_all().await });

        for (idx, (entered, release)) in pauses.into_iter().enumerate() {
            entered.notified().await;
            let local_principal = RiskPrincipal {
                owner_id: Some(CompactString::const_new("u-ban-ex")),
                device_id: Some(CompactString::from(format!("dev-local-{idx}"))),
                ..Default::default()
            };
            store
                .record_violation(ViolationEvent {
                    principal: local_principal,
                    request_id: CompactString::from(format!("req-local-{idx}")),
                    kind: CompactString::const_new("local_new_ban"),
                    detail: None,
                    rule_id: None,
                    occurred_at_ms: now_ms,
                })
                .await
                .unwrap();
            if idx + 1 == MAX_STALE_REFRESH_RETRIES {
                let same_principal = RiskPrincipal {
                    owner_id: Some(CompactString::const_new("u-ban-ex")),
                    device_id: Some(CompactString::const_new("dev-same-key")),
                    ..Default::default()
                };
                store
                    .record_violation(ViolationEvent {
                        principal: same_principal,
                        request_id: CompactString::const_new("req-local-same"),
                        kind: CompactString::const_new("local_newer_same_key"),
                        detail: None,
                        rule_id: None,
                        occurred_at_ms: now_ms,
                    })
                    .await
                    .unwrap();
            }
            release.notify_one();
        }

        let snap = t1.await.unwrap().unwrap();
        assert_eq!(
            snap.jev_config.get("enabled"),
            Some(&serde_json::json!(true))
        );
        assert_eq!(
            store.refusal_policy_snapshot().jev_config.get("enabled"),
            Some(&serde_json::json!(true))
        );

        let pg_old_principal = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-ban-ex")),
            device_id: Some(CompactString::const_new("dev-pg-old")),
            ..Default::default()
        };
        assert!(
            store
                .lookup_ban_in_memory(&pg_old_principal, now_ms)
                .is_some(),
            "pre-existing PG device ban must not be dropped on local-ban retry exhaustion"
        );
        let pg_sess_principal = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-ban-ex")),
            session_id: Some(CompactString::const_new("sess-pg-old")),
            ..Default::default()
        };
        assert!(
            store
                .lookup_ban_in_memory(&pg_sess_principal, now_ms)
                .is_some(),
            "pre-existing PG session ban must not be dropped on local-ban retry exhaustion"
        );
        for idx in 0..MAX_STALE_REFRESH_RETRIES {
            let local_principal = RiskPrincipal {
                owner_id: Some(CompactString::const_new("u-ban-ex")),
                device_id: Some(CompactString::from(format!("dev-local-{idx}"))),
                ..Default::default()
            };
            assert!(
                store
                    .lookup_ban_in_memory(&local_principal, now_ms)
                    .is_some(),
                "local ban dev-local-{idx} must remain present"
            );
        }
        let same_principal = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-ban-ex")),
            device_id: Some(CompactString::const_new("dev-same-key")),
            ..Default::default()
        };
        let same_ban = store
            .lookup_ban_in_memory(&same_principal, now_ms)
            .expect("same-key ban must remain present");
        assert_eq!(
            same_ban.reason, "local_newer_same_key",
            "newer local write must win over older PG row for same key"
        );
        assert!(
            store.bans_warm.load(Ordering::Acquire),
            "bans_warm must remain true after merged exhaustion apply"
        );

        store.close();
        pg.cleanup().await;
    }

    #[tokio::test]
    async fn refresh_all_retry_exhaustion_merge_does_not_resurrect_lifted_ban() {
        let Some(pg) = RiskTestPg::open().await else {
            return;
        };
        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let store = RiskSnapshotStore::new(
            StoreDatabase::Postgres(pg.pool.clone()),
            cache,
            RiskStoreConfig {
                refresh_interval: Duration::ZERO,
                ..RiskStoreConfig::default()
            },
        );
        store.refresh_all().await.unwrap();

        let now_ms = current_time_ms();
        let lifted_principal = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-lift-ex")),
            device_id: Some(CompactString::const_new("dev-lifted")),
            ..Default::default()
        };
        store
            .record_violation(ViolationEvent {
                principal: lifted_principal.clone(),
                request_id: CompactString::const_new("req-to-lift"),
                kind: CompactString::const_new("refusal_guard"),
                detail: None,
                rule_id: None,
                occurred_at_ms: now_ms,
            })
            .await
            .unwrap();
        let admin_unbanned_principal = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-lift-ex")),
            device_id: Some(CompactString::const_new("dev-admin-unbanned")),
            ..Default::default()
        };
        store
            .record_violation(ViolationEvent {
                principal: admin_unbanned_principal.clone(),
                request_id: CompactString::const_new("req-admin-unban"),
                kind: CompactString::const_new("refusal_guard"),
                detail: None,
                rule_id: None,
                occurred_at_ms: now_ms,
            })
            .await
            .unwrap();

        let now_iso = ms_to_iso(now_ms);
        let future_iso = ms_to_iso(now_ms + 600_000);
        let stays_key = risk_subject_key("user:u-lift-ex", "device", "dev-stays-banned").unwrap();
        let admin_unbanned_key =
            risk_subject_key("user:u-lift-ex", "device", "dev-admin-unbanned").unwrap();
        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "DELETE FROM refusal_device_blocks WHERE device_id = $1",
                &[&admin_unbanned_key],
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO refusal_device_blocks (
                    device_id, first_seen_at, last_seen_at, hit_count,
                    source_request_id, reason, subject_kind, identity_value, violations, expires_at
                 ) VALUES ($1, $2, $2, 0, 'req-stays', 'stays_banned', 'device', 'dev-stays-banned', 1, $3)",
                &[&stays_key, &now_iso, &future_iso],
            )
            .await
            .unwrap();
        drop(client);

        let mut pauses = Vec::with_capacity(MAX_STALE_REFRESH_RETRIES);
        for _ in 0..MAX_STALE_REFRESH_RETRIES {
            let entered = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            store.after_load_pause.lock().push_back(RefreshPause {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
            });
            pauses.push((entered, release));
        }

        let s1 = Arc::clone(&store);
        let t1 = tokio::spawn(async move { s1.lift_refusal_penalties("req-to-lift", None).await });

        for (idx, (entered, release)) in pauses.into_iter().enumerate() {
            entered.notified().await;
            let other_principal = RiskPrincipal {
                owner_id: Some(CompactString::const_new("u-lift-ex")),
                device_id: Some(CompactString::from(format!("dev-other-{idx}"))),
                ..Default::default()
            };
            store
                .record_violation(ViolationEvent {
                    principal: other_principal,
                    request_id: CompactString::from(format!("req-other-{idx}")),
                    kind: CompactString::const_new("other_ban"),
                    detail: None,
                    rule_id: None,
                    occurred_at_ms: now_ms,
                })
                .await
                .unwrap();
            release.notify_one();
        }

        assert!(t1.await.unwrap().unwrap());
        assert!(
            store
                .lookup_ban_in_memory(&lifted_principal, now_ms)
                .is_none(),
            "lifted ban must not be resurrected by retry-exhaustion merge"
        );
        assert!(
            store
                .lookup_ban_in_memory(&admin_unbanned_principal, now_ms)
                .is_none(),
            "DB-deleted ban must not be resurrected by retry-exhaustion merge"
        );
        let stays_principal = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-lift-ex")),
            device_id: Some(CompactString::const_new("dev-stays-banned")),
            ..Default::default()
        };
        assert!(
            store
                .lookup_ban_in_memory(&stays_principal, now_ms)
                .is_some(),
            "still-active PG ban must remain present after merge"
        );
        let last_other = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-lift-ex")),
            device_id: Some(CompactString::from(format!(
                "dev-other-{}",
                MAX_STALE_REFRESH_RETRIES - 1
            ))),
            ..Default::default()
        };
        assert!(
            store.lookup_ban_in_memory(&last_other, now_ms).is_some(),
            "concurrent local ban written during final attempt must be preserved"
        );

        store.close();
        pg.cleanup().await;
    }

    #[tokio::test]
    async fn refresh_all_timeout_preserves_existing_bans_and_settings_on_stalled_tcp() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept_task = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });

        let opts = crate::db::PgPoolOptions {
            max_size: 2,
            connect_timeout: Duration::from_secs(10),
            wait_timeout: Duration::from_secs(10),
            create_timeout: Duration::from_secs(10),
            recycle_timeout: Duration::from_secs(10),
            ..Default::default()
        };
        let pool = crate::db::build_pg_pool_with_options(
            &format!("postgres://postgres@127.0.0.1:{port}/postgres?sslmode=disable"),
            &opts,
        )
        .unwrap();

        let store = RiskSnapshotStore::new(
            StoreDatabase::Postgres(pool),
            Arc::new(GatewayCache::new(GatewayCacheConfig::default())),
            RiskStoreConfig {
                refresh_interval: Duration::ZERO,
                refresh_timeout: Duration::from_millis(150),
                ..RiskStoreConfig::default()
            },
        );

        let now_ms = current_time_ms();
        let mut settings = BTreeMap::new();
        settings.insert("refusal_guard_enabled".to_string(), serde_json::json!(true));
        store.snapshot.store(Arc::new(RefusalPolicySnapshot {
            settings,
            refusal_guards: Vec::new(),
            distill_rules: Vec::new(),
            jev_config: serde_json::json!({"enabled": true, "policy_mode": "enforce"}),
            dynamic_rules: Vec::new(),
            loaded_at_ms: now_ms,
        }));

        let dev_principal = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-tcp-timeout")),
            device_id: Some(CompactString::const_new("dev-keep-tcp")),
            ..Default::default()
        };
        let dev_key = risk_subject_key("user:u-tcp-timeout", "device", "dev-keep-tcp").unwrap();
        store.record_local_device_bans([(
            dev_key.clone(),
            BanRecord {
                scope: CompactString::const_new("device"),
                key: CompactString::from(dev_key),
                reason: "keep_on_timeout".to_string(),
                http_status: 400,
                expires_at_ms: Some(now_ms + 600_000),
            },
        )]);

        let sess_principal = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-tcp-timeout")),
            session_id: Some(CompactString::const_new("sess-keep-tcp")),
            ..Default::default()
        };
        let sess_key = risk_subject_key("user:u-tcp-timeout", "session", "sess-keep-tcp").unwrap();
        store.session_bans.insert(
            sess_key.clone(),
            BanRecord {
                scope: CompactString::const_new("session"),
                key: CompactString::from(sess_key),
                reason: "keep_session_on_timeout".to_string(),
                http_status: 400,
                expires_at_ms: None,
            },
        );

        let s1 = Arc::clone(&store);
        let s2 = Arc::clone(&store);
        let (r1, r2) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(s1.refresh_all(), s2.refresh_all())
        })
        .await
        .expect("stalled DB refresh must time out instead of hanging");
        assert!(r1.is_err(), "first refresh must return timeout error");
        assert!(r2.is_err(), "queued refresh must also fail within timeout");

        assert_eq!(
            store.refusal_policy_snapshot().jev_config.get("enabled"),
            Some(&serde_json::json!(true))
        );
        assert_eq!(
            store
                .refusal_policy_snapshot()
                .settings
                .get("refusal_guard_enabled"),
            Some(&serde_json::json!(true))
        );
        assert!(
            store.lookup_ban_in_memory(&dev_principal, now_ms).is_some(),
            "existing device ban must remain intact after timeout"
        );
        assert!(
            store
                .lookup_ban_in_memory(&sess_principal, now_ms)
                .is_some(),
            "existing session ban must remain intact after timeout"
        );

        store.bans_warm.store(false, Ordering::Release);
        let cold_lookup = tokio::time::timeout(
            Duration::from_secs(2),
            store.find_device_or_session_ban(&dev_principal),
        )
        .await
        .expect("cold ban check must not hang when DB refresh stalls")
        .unwrap();
        assert!(
            cold_lookup.is_some(),
            "cold ban check must still serve existing cached ban after refresh timeout"
        );

        store.close();
        accept_task.abort();
    }

    #[tokio::test]
    async fn refresh_all_timeout_on_locked_pg_table_preserves_bans_and_settings_and_recovers() {
        let Some(pg) = RiskTestPg::open().await else {
            return;
        };
        let now_ms = current_time_ms();
        let now_iso = ms_to_iso(now_ms);
        let future_iso = ms_to_iso(now_ms + 600_000);
        let dev_key = risk_subject_key("user:u-pg-timeout", "device", "dev-keep-pg").unwrap();
        let sess_key = risk_subject_key("user:u-pg-timeout", "session", "sess-keep-pg").unwrap();

        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "INSERT INTO settings (key, value) VALUES ('jev_intercept', $1)
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                &[&serde_json::json!({"enabled": true, "policy_mode": "enforce"}).to_string()],
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO refusal_device_blocks (
                    device_id, first_seen_at, last_seen_at, hit_count,
                    source_request_id, reason, subject_kind, identity_value, violations, expires_at
                 ) VALUES ($1, $2, $2, 0, 'req-pg-to', 'pg_timeout_ban', 'device', 'dev-keep-pg', 1, $3)",
                &[&dev_key, &now_iso, &future_iso],
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO refusal_session_blocks (
                    session_id, first_seen_at, last_seen_at, hit_count, reason
                 ) VALUES ($1, $2, $2, 0, 'pg_timeout_sess_ban')",
                &[&sess_key, &now_iso],
            )
            .await
            .unwrap();
        drop(client);

        let store = RiskSnapshotStore::new(
            StoreDatabase::Postgres(pg.pool.clone()),
            Arc::new(GatewayCache::new(GatewayCacheConfig::default())),
            RiskStoreConfig {
                refresh_interval: Duration::ZERO,
                refresh_timeout: Duration::from_millis(250),
                ..RiskStoreConfig::default()
            },
        );
        store.refresh_all().await.unwrap();

        let dev_principal = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-pg-timeout")),
            device_id: Some(CompactString::const_new("dev-keep-pg")),
            ..Default::default()
        };
        let sess_principal = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-pg-timeout")),
            session_id: Some(CompactString::const_new("sess-keep-pg")),
            ..Default::default()
        };
        assert!(store.lookup_ban_in_memory(&dev_principal, now_ms).is_some());
        assert!(
            store
                .lookup_ban_in_memory(&sess_principal, now_ms)
                .is_some()
        );

        let mut locker = pg.pool.get().await.unwrap();
        let lock_tx = locker.transaction().await.unwrap();
        lock_tx
            .batch_execute("LOCK TABLE refusal_device_blocks IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();

        let s1 = Arc::clone(&store);
        let s2 = Arc::clone(&store);
        let (r1, r2) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(s1.refresh_all(), s2.refresh_all())
        })
        .await
        .expect("refresh blocked on PG table lock must time out");
        assert!(
            r1.is_err(),
            "locked refresh must fail instead of wiping bans"
        );
        assert!(r2.is_err(), "queued waiter must also fail within timeout");

        assert_eq!(
            store.refusal_policy_snapshot().jev_config.get("enabled"),
            Some(&serde_json::json!(true))
        );
        assert!(
            store.lookup_ban_in_memory(&dev_principal, now_ms).is_some(),
            "existing device ban must remain intact when refusal_device_blocks query times out"
        );
        assert!(
            store
                .lookup_ban_in_memory(&sess_principal, now_ms)
                .is_some(),
            "existing session ban must remain intact when refresh times out"
        );
        assert!(store.bans_warm.load(Ordering::Acquire));

        lock_tx.rollback().await.unwrap();
        drop(locker);

        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "INSERT INTO settings (key, value) VALUES ('jev_intercept', $1)
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                &[&serde_json::json!({"enabled": false, "policy_mode": "enforce"}).to_string()],
            )
            .await
            .unwrap();
        drop(client);

        let recovered = store.refresh_all().await.unwrap();
        assert_eq!(
            recovered.jev_config.get("enabled"),
            Some(&serde_json::json!(false))
        );
        assert!(store.lookup_ban_in_memory(&dev_principal, now_ms).is_some());

        store.close();
        pg.cleanup().await;
    }

    #[tokio::test]
    async fn stalled_db_coalesces_waiters_and_cooldown_bounds_latency_and_preserves_bans() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = Arc::new(AtomicU64::new(0));
        let accepted_bg = Arc::clone(&accepted);
        let accept_task = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                accepted_bg.fetch_add(1, Ordering::AcqRel);
                held.push(stream);
            }
        });

        let opts = crate::db::PgPoolOptions {
            max_size: 4,
            connect_timeout: Duration::from_secs(10),
            wait_timeout: Duration::from_secs(10),
            create_timeout: Duration::from_secs(10),
            recycle_timeout: Duration::from_secs(10),
            ..Default::default()
        };
        let pool = crate::db::build_pg_pool_with_options(
            &format!("postgres://postgres@127.0.0.1:{port}/postgres?sslmode=disable"),
            &opts,
        )
        .unwrap();

        let store = RiskSnapshotStore::new(
            StoreDatabase::Postgres(pool),
            Arc::new(GatewayCache::new(GatewayCacheConfig::default())),
            RiskStoreConfig {
                refresh_interval: Duration::ZERO,
                refresh_timeout: Duration::from_millis(120),
                ..RiskStoreConfig::default()
            },
        );

        let now_ms = current_time_ms();
        let dev_principal = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-stall-burst")),
            device_id: Some(CompactString::const_new("dev-stall-burst")),
            ..Default::default()
        };
        let dev_key = risk_subject_key("user:u-stall-burst", "device", "dev-stall-burst").unwrap();
        store.record_local_device_bans([(
            dev_key.clone(),
            BanRecord {
                scope: CompactString::const_new("device"),
                key: CompactString::from(dev_key),
                reason: "keep_across_stall".to_string(),
                http_status: 400,
                expires_at_ms: Some(now_ms + 600_000),
            },
        )]);

        store.invalidate_local_caches();

        let started = tokio::time::Instant::now();
        let mut handles = Vec::new();
        for _ in 0..16 {
            let s = Arc::clone(&store);
            let p = dev_principal.clone();
            handles.push(tokio::spawn(async move {
                s.find_device_or_session_ban(&p).await
            }));
        }
        for h in handles {
            let ban = h.await.unwrap().unwrap();
            assert!(
                ban.is_some(),
                "concurrent request during DB stall must still enforce cached ban"
            );
        }
        for _ in 0..16 {
            let ban = store
                .find_device_or_session_ban(&dev_principal)
                .await
                .unwrap();
            assert!(
                ban.is_some(),
                "sequential request during cooldown must still enforce cached ban"
            );
        }
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(700),
            "32 concurrent+sequential requests on stalled DB took {elapsed:?} (expected bounded single-flight + cooldown)"
        );
        let accepts = accepted.load(Ordering::Acquire);
        assert!(
            accepts <= 2,
            "stalled DB must not repeatedly open connections across 32 requests (got {accepts})"
        );

        let accepts_before_admin = accepted.load(Ordering::Acquire);
        let mut admin_handles = Vec::new();
        for _ in 0..8 {
            let s = Arc::clone(&store);
            admin_handles.push(tokio::spawn(async move { s.refresh_all().await }));
        }
        for h in admin_handles {
            assert!(
                h.await.unwrap().is_err(),
                "explicit admin refresh must return real Err during cooldown while DB is stalled"
            );
        }
        let admin_accepts = accepted.load(Ordering::Acquire) - accepts_before_admin;
        assert!(
            admin_accepts <= 2,
            "8 concurrent explicit refreshes on stalled DB must coalesce into at most 2 attempts (got {admin_accepts})"
        );

        store.close();
        accept_task.abort();
    }

    #[tokio::test]
    async fn cooldown_recovers_automatically_and_does_not_delay_writes_unbans_or_admin_refresh() {
        let Some(pg) = RiskTestPg::open().await else {
            return;
        };
        let now_ms = current_time_ms();
        let now_iso = ms_to_iso(now_ms);
        let future_iso = ms_to_iso(now_ms + 600_000);
        let dev_key = risk_subject_key("user:u-cd-rec", "device", "dev-cd-existing").unwrap();

        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "INSERT INTO settings (key, value) VALUES ('jev_intercept', $1)
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                &[&serde_json::json!({"enabled": true}).to_string()],
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO refusal_device_blocks (
                    device_id, first_seen_at, last_seen_at, hit_count,
                    source_request_id, reason, subject_kind, identity_value, violations, expires_at
                 ) VALUES ($1, $2, $2, 0, 'req-cd-1', 'existing_ban', 'device', 'dev-cd-existing', 1, $3)",
                &[&dev_key, &now_iso, &future_iso],
            )
            .await
            .unwrap();
        drop(client);

        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let store = RiskSnapshotStore::new(
            StoreDatabase::Postgres(pg.pool.clone()),
            Arc::clone(&cache),
            RiskStoreConfig {
                refresh_interval: Duration::from_millis(120),
                refresh_timeout: Duration::from_millis(180),
                ..RiskStoreConfig::default()
            },
        );
        store.refresh_all().await.unwrap();

        let existing_p = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-cd-rec")),
            device_id: Some(CompactString::const_new("dev-cd-existing")),
            ..Default::default()
        };

        let mut locker = pg.pool.get().await.unwrap();
        let lock_tx = locker.transaction().await.unwrap();
        lock_tx
            .batch_execute("LOCK TABLE refusal_device_blocks IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();

        store.invalidate_local_caches();
        let started = tokio::time::Instant::now();
        let mut handles = Vec::new();
        for _ in 0..8 {
            let s = Arc::clone(&store);
            let p = existing_p.clone();
            handles.push(tokio::spawn(async move {
                s.find_device_or_session_ban(&p).await
            }));
        }
        for h in handles {
            assert!(
                h.await.unwrap().unwrap().is_some(),
                "existing ban must still block during DB lock"
            );
        }
        for _ in 0..8 {
            assert!(
                store
                    .find_device_or_session_ban(&existing_p)
                    .await
                    .unwrap()
                    .is_some(),
                "existing ban must still block during cooldown"
            );
        }
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(900),
            "16 locked-DB ban checks took {elapsed:?} (must share single failure + cooldown)"
        );

        lock_tx.rollback().await.unwrap();
        drop(locker);

        let bg_dev_key = risk_subject_key("user:u-cd-rec", "device", "dev-cd-bg").unwrap();
        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "INSERT INTO settings (key, value) VALUES ('jev_intercept', $1)
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                &[&serde_json::json!({"enabled": false}).to_string()],
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO refusal_device_blocks (
                    device_id, first_seen_at, last_seen_at, hit_count,
                    source_request_id, reason, subject_kind, identity_value, violations, expires_at
                 ) VALUES ($1, $2, $2, 0, 'req-cd-bg', 'bg_ban', 'device', 'dev-cd-bg', 1, $3)",
                &[&bg_dev_key, &now_iso, &future_iso],
            )
            .await
            .unwrap();
        drop(client);

        let bg_p = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-cd-rec")),
            device_id: Some(CompactString::const_new("dev-cd-bg")),
            ..Default::default()
        };
        let mut recovered = false;
        for _ in 0..25 {
            if store.refusal_policy_snapshot().jev_config.get("enabled")
                == Some(&serde_json::json!(false))
                && store.lookup_ban_in_memory(&bg_p, now_ms).is_some()
            {
                recovered = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        assert!(
            recovered,
            "background refresh must automatically recover latest settings and bans after DB unlocks"
        );
        store.close();

        let cache_no_ticker = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let store_no_ticker = RiskSnapshotStore::new(
            StoreDatabase::Postgres(pg.pool.clone()),
            Arc::clone(&cache_no_ticker),
            RiskStoreConfig {
                refresh_interval: Duration::ZERO,
                refresh_timeout: Duration::from_millis(300),
                refresh_failure_cooldown: Duration::from_secs(10),
                ..RiskStoreConfig::default()
            },
        );
        store_no_ticker.refresh_all().await.unwrap();

        let mut locker = pg.pool.get().await.unwrap();
        let lock_tx = locker.transaction().await.unwrap();
        lock_tx
            .batch_execute("LOCK TABLE refusal_device_blocks IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        assert!(store_no_ticker.refresh_all().await.is_err());
        lock_tx.rollback().await.unwrap();
        drop(locker);

        let new_p = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-cd-rec")),
            device_id: Some(CompactString::const_new("dev-cd-new")),
            ..Default::default()
        };
        store_no_ticker
            .record_violation(ViolationEvent {
                principal: new_p.clone(),
                request_id: CompactString::const_new("req-cd-new"),
                kind: CompactString::const_new("refusal_guard"),
                detail: None,
                rule_id: None,
                occurred_at_ms: now_ms,
            })
            .await
            .unwrap();
        assert!(
            store_no_ticker
                .find_device_or_session_ban(&new_p)
                .await
                .unwrap()
                .is_some(),
            "newly written ban must take effect immediately even during cooldown"
        );
        assert!(
            store_no_ticker
                .lift_refusal_penalties("req-cd-new", None)
                .await
                .unwrap()
        );
        assert!(
            store_no_ticker
                .find_device_or_session_ban(&new_p)
                .await
                .unwrap()
                .is_none(),
            "newly lifted unban must take effect immediately even during cooldown"
        );

        let mut locker = pg.pool.get().await.unwrap();
        let lock_tx = locker.transaction().await.unwrap();
        lock_tx
            .batch_execute("LOCK TABLE refusal_device_blocks IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        assert!(store_no_ticker.refresh_all().await.is_err());
        lock_tx.rollback().await.unwrap();
        drop(locker);

        let ext_p = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-cd-rec")),
            device_id: Some(CompactString::const_new("dev-cd-ext")),
            ..Default::default()
        };
        let ext_key = risk_subject_key("user:u-cd-rec", "device", "dev-cd-ext").unwrap();
        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "INSERT INTO refusal_device_blocks (
                    device_id, first_seen_at, last_seen_at, hit_count,
                    source_request_id, reason, subject_kind, identity_value, violations, expires_at
                 ) VALUES ($1, $2, $2, 0, 'req-cd-ext', 'ext_ban', 'device', 'dev-cd-ext', 1, $3)",
                &[&ext_key, &now_iso, &future_iso],
            )
            .await
            .unwrap();
        drop(client);
        cache_no_ticker
            .invalidate_prefixes(&["risk:bans:device:".to_string()], Some("local_risk_write"));
        assert!(
            store_no_ticker
                .find_device_or_session_ban(&ext_p)
                .await
                .unwrap()
                .is_some(),
            "external admin ban + invalidation must not be delayed by cooldown"
        );

        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "DELETE FROM refusal_device_blocks WHERE device_id = $1",
                &[&ext_key],
            )
            .await
            .unwrap();
        drop(client);
        cache_no_ticker
            .invalidate_prefixes(&["risk:bans:device:".to_string()], Some("local_risk_write"));
        assert!(
            store_no_ticker
                .find_device_or_session_ban(&ext_p)
                .await
                .unwrap()
                .is_none(),
            "external admin unban + invalidation must not be delayed by cooldown"
        );

        store_no_ticker.close();
        pg.cleanup().await;
    }

    #[tokio::test]
    async fn record_ban_hit_reuses_healthy_conn_on_sql_error_and_bounds_rebuilds_under_row_lock() {
        let Some(pg) = RiskTestPg::open().await else {
            return;
        };
        let now_ms = current_time_ms();
        let now_iso = ms_to_iso(now_ms);
        let future_iso = ms_to_iso(now_ms + 600_000);
        let dev_key = risk_subject_key("user:u-hit-reuse", "device", "dev-hit-reuse").unwrap();

        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "INSERT INTO refusal_device_blocks (
                    device_id, first_seen_at, last_seen_at, hit_count,
                    source_request_id, reason, subject_kind, identity_value, violations, expires_at
                 ) VALUES ($1, $2, $2, 0, 'req-hit-1', 'hit_reuse_ban', 'device', 'dev-hit-reuse', 1, $3)",
                &[&dev_key, &now_iso, &future_iso],
            )
            .await
            .unwrap();
        client
            .batch_execute(
                "CREATE OR REPLACE FUNCTION fail_ban_hit_update() RETURNS trigger AS $$
                 BEGIN
                     RAISE EXCEPTION 'simulated_ban_hit_sql_error';
                 END;
                 $$ LANGUAGE plpgsql;
                 CREATE TRIGGER trg_fail_ban_hit_update
                 BEFORE UPDATE ON refusal_device_blocks
                 FOR EACH ROW EXECUTE FUNCTION fail_ban_hit_update();",
            )
            .await
            .unwrap();
        drop(client);

        let sep = if pg.base_url.contains('?') { '&' } else { '?' };
        let schema_url = format!(
            "{}{}options=-csearch_path%3D{}",
            pg.base_url, sep, pg.schema
        );
        let single_pool = build_pg_pool(&schema_url, 1).expect("single conn pool");
        let pid_before: i32 = {
            let c = single_pool.get().await.unwrap();
            c.query_one("SELECT pg_backend_pid()", &[])
                .await
                .unwrap()
                .get(0)
        };

        let store_single = RiskSnapshotStore::new(
            StoreDatabase::Postgres(single_pool.clone()),
            Arc::new(GatewayCache::new(GatewayCacheConfig::default())),
            RiskStoreConfig {
                refresh_interval: Duration::ZERO,
                refresh_timeout: Duration::from_millis(200),
                ..RiskStoreConfig::default()
            },
        );
        store_single.refresh_all().await.unwrap();

        let dev_principal = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-hit-reuse")),
            device_id: Some(CompactString::const_new("dev-hit-reuse")),
            ..Default::default()
        };
        let found = store_single
            .find_device_or_session_ban(&dev_principal)
            .await
            .unwrap();
        assert!(
            found.is_some(),
            "ban judgment must succeed even when record_ban_hit hits a SQL error"
        );
        let pid_after: i32 = {
            let c = single_pool.get().await.unwrap();
            c.query_one("SELECT pg_backend_pid()", &[])
                .await
                .unwrap()
                .get(0)
        };
        assert_eq!(
            pid_after, pid_before,
            "normal SQL error in record_ban_hit must reuse healthy connection instead of abandoning it"
        );
        store_single.close();
        single_pool.close();

        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                "DROP TRIGGER trg_fail_ban_hit_update ON refusal_device_blocks;
                 DROP FUNCTION fail_ban_hit_update();",
            )
            .await
            .unwrap();
        drop(client);

        let hit_pool = build_pg_pool(&schema_url, 4).expect("hit pool");
        let store_burst = RiskSnapshotStore::new(
            StoreDatabase::Postgres(hit_pool.clone()),
            Arc::new(GatewayCache::new(GatewayCacheConfig::default())),
            RiskStoreConfig {
                refresh_interval: Duration::ZERO,
                refresh_timeout: Duration::from_millis(150),
                ban_hit_failure_backoff: Duration::from_millis(150),
                ..RiskStoreConfig::default()
            },
        );
        store_burst.refresh_all().await.unwrap();

        let mut row_locker = pg.pool.get().await.unwrap();
        let row_tx = row_locker.transaction().await.unwrap();
        row_tx
            .query_one(
                "SELECT 1 FROM refusal_device_blocks WHERE device_id = $1 FOR UPDATE",
                &[&dev_key],
            )
            .await
            .unwrap();

        let started = tokio::time::Instant::now();
        let mut handles = Vec::new();
        for _ in 0..20 {
            let s = Arc::clone(&store_burst);
            let p = dev_principal.clone();
            handles.push(tokio::spawn(async move {
                s.find_device_or_session_ban(&p).await
            }));
        }
        for h in handles {
            assert!(
                h.await.unwrap().unwrap().is_some(),
                "concurrent banned request under row lock must still be blocked"
            );
        }
        for _ in 0..20 {
            assert!(
                store_burst
                    .find_device_or_session_ban(&dev_principal)
                    .await
                    .unwrap()
                    .is_some(),
                "sequential banned request during hit backoff must still be blocked"
            );
        }
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(700),
            "40 high-concurrency+sequential ban hits under row lock took {elapsed:?} (expected coalescing + backoff)"
        );
        let abandons = store_burst.ban_hit_abandon_count.load(Ordering::Acquire);
        assert!(
            abandons <= 1,
            "40 ban hits under row lock must abandon at most 1 connection (got {abandons})"
        );

        row_tx.rollback().await.unwrap();
        drop(row_locker);

        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            store_burst
                .find_device_or_session_ban(&dev_principal)
                .await
                .unwrap()
                .is_some()
        );
        let hits_after: i64 = {
            let c = pg.pool.get().await.unwrap();
            c.query_one(
                "SELECT hit_count FROM refusal_device_blocks WHERE device_id = $1",
                &[&dev_key],
            )
            .await
            .unwrap()
            .get(0)
        };
        assert!(
            hits_after >= 1,
            "hit counting must recover once row lock is released and backoff expires (got {hits_after})"
        );

        store_burst.close();
        hit_pool.close();
        pg.cleanup().await;
    }

    #[tokio::test]
    async fn invalidation_and_local_unban_during_stalled_refresh_converge_without_ticker() {
        let Some(pg) = RiskTestPg::open().await else {
            return;
        };
        let now_ms = current_time_ms();
        let now_iso = ms_to_iso(now_ms);
        let future_iso = ms_to_iso(now_ms + 600_000);
        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let store = RiskSnapshotStore::new(
            StoreDatabase::Postgres(pg.pool.clone()),
            Arc::clone(&cache),
            RiskStoreConfig {
                refresh_interval: Duration::ZERO,
                refresh_timeout: Duration::from_millis(180),
                refresh_failure_cooldown: Duration::from_secs(10),
                ..RiskStoreConfig::default()
            },
        );
        store.refresh_all().await.unwrap();

        let remote_p = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-mid-stall")),
            device_id: Some(CompactString::const_new("dev-remote-mid-stall")),
            ..Default::default()
        };
        let remote_key =
            risk_subject_key("user:u-mid-stall", "device", "dev-remote-mid-stall").unwrap();
        let mut locker = pg.pool.get().await.unwrap();
        let lock_tx = locker.transaction().await.unwrap();
        lock_tx
            .batch_execute("LOCK TABLE refusal_device_blocks IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        lock_tx
            .execute(
                "INSERT INTO refusal_device_blocks (
                    device_id, first_seen_at, last_seen_at, hit_count,
                    source_request_id, reason, subject_kind, identity_value, violations, expires_at
                 ) VALUES ($1, $2, $2, 0, 'req-remote-stall', 'remote_mid_stall', 'device', 'dev-remote-mid-stall', 1, $3)",
                &[&remote_key, &now_iso, &future_iso],
            )
            .await
            .unwrap();

        let s1 = Arc::clone(&store);
        let t1 = tokio::spawn(async move { s1.refresh_all().await });
        tokio::time::sleep(Duration::from_millis(45)).await;
        cache.invalidate_prefixes(&["risk:bans:device:".to_string()], Some("remote"));

        assert!(t1.await.unwrap().is_err());
        lock_tx.commit().await.unwrap();
        drop(locker);

        let mut remote_seen = false;
        for _ in 0..20 {
            if store
                .find_device_or_session_ban(&remote_p)
                .await
                .unwrap()
                .is_some()
            {
                remote_seen = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert!(
            remote_seen,
            "remote risk:* invalidation arriving during a stalled refresh must converge without periodic ticker"
        );

        let budget_p = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-mid-stall")),
            device_id: Some(CompactString::const_new("dev-budget-exhausted")),
            ..Default::default()
        };
        let budget_key =
            risk_subject_key("user:u-mid-stall", "device", "dev-budget-exhausted").unwrap();
        let mut locker = pg.pool.get().await.unwrap();
        let lock_tx = locker.transaction().await.unwrap();
        lock_tx
            .batch_execute("LOCK TABLE refusal_device_blocks IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        lock_tx
            .execute(
                "INSERT INTO refusal_device_blocks (
                    device_id, first_seen_at, last_seen_at, hit_count,
                    source_request_id, reason, subject_kind, identity_value, violations, expires_at
                 ) VALUES ($1, $2, $2, 0, 'req-budget-stall', 'budget_mid_stall', 'device', 'dev-budget-exhausted', 1, $3)",
                &[&budget_key, &now_iso, &future_iso],
            )
            .await
            .unwrap();

        let s_lead = Arc::clone(&store);
        let t_lead = tokio::spawn(async move { s_lead.refresh_all().await });
        tokio::time::sleep(Duration::from_millis(5)).await;
        cache.invalidate_prefixes(&["risk:bans:device:".to_string()], Some("remote"));
        assert!(t_lead.await.unwrap().is_err());
        lock_tx.commit().await.unwrap();
        drop(locker);

        let mut budget_seen = false;
        for _ in 0..20 {
            if store
                .find_device_or_session_ban(&budget_p)
                .await
                .unwrap()
                .is_some()
            {
                budget_seen = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert!(
            budget_seen,
            "invalidation whose queued refresh exhausted its lock-wait budget must still converge via bounded catchup"
        );

        let lift_p = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-mid-stall")),
            device_id: Some(CompactString::const_new("dev-lift-mid-stall")),
            ..Default::default()
        };
        store
            .record_violation(ViolationEvent {
                principal: lift_p.clone(),
                request_id: CompactString::const_new("req-lift-mid-stall"),
                kind: CompactString::const_new("refusal_guard"),
                detail: None,
                rule_id: None,
                occurred_at_ms: now_ms,
            })
            .await
            .unwrap();
        assert!(
            store
                .find_device_or_session_ban(&lift_p)
                .await
                .unwrap()
                .is_some()
        );

        let mut sess_locker = pg.pool.get().await.unwrap();
        let sess_lock_tx = sess_locker.transaction().await.unwrap();
        sess_lock_tx
            .batch_execute("LOCK TABLE refusal_session_blocks IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();

        let s2 = Arc::clone(&store);
        let t2 = tokio::spawn(async move { s2.refresh_all().await });
        tokio::time::sleep(Duration::from_millis(45)).await;
        let s_lift = Arc::clone(&store);
        let t_lift = tokio::spawn(async move {
            s_lift
                .lift_refusal_penalties("req-lift-mid-stall", None)
                .await
        });

        assert!(t2.await.unwrap().is_err());
        sess_lock_tx.rollback().await.unwrap();
        drop(sess_locker);
        assert!(t_lift.await.unwrap().unwrap());

        let mut lift_converged = false;
        for _ in 0..20 {
            if store
                .find_device_or_session_ban(&lift_p)
                .await
                .unwrap()
                .is_none()
            {
                lift_converged = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert!(
            lift_converged,
            "local lift_refusal_penalties during a stalled refresh must unban without waiting for periodic ticker"
        );

        store.close();
        pg.cleanup().await;
    }

    #[tokio::test]
    async fn repeated_risk_invalidations_during_stalled_db_keep_request_wait_well_below_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept_task = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });

        let opts = crate::db::PgPoolOptions {
            max_size: 4,
            connect_timeout: Duration::from_secs(10),
            wait_timeout: Duration::from_secs(10),
            create_timeout: Duration::from_secs(10),
            recycle_timeout: Duration::from_secs(10),
            ..Default::default()
        };
        let pool = crate::db::build_pg_pool_with_options(
            &format!("postgres://postgres@127.0.0.1:{port}/postgres?sslmode=disable"),
            &opts,
        )
        .unwrap();

        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let store = RiskSnapshotStore::new(
            StoreDatabase::Postgres(pool),
            Arc::clone(&cache),
            RiskStoreConfig {
                refresh_interval: Duration::ZERO,
                refresh_timeout: Duration::from_millis(600),
                refresh_failure_cooldown: Duration::from_secs(10),
                ..RiskStoreConfig::default()
            },
        );

        let now_ms = current_time_ms();
        let dev_p = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-risk-spam")),
            device_id: Some(CompactString::const_new("dev-risk-spam")),
            ..Default::default()
        };
        let dev_key = risk_subject_key("user:u-risk-spam", "device", "dev-risk-spam").unwrap();
        store.record_local_device_bans([(
            dev_key.clone(),
            BanRecord {
                scope: CompactString::const_new("device"),
                key: CompactString::from(dev_key),
                reason: "keep_under_risk_spam".to_string(),
                http_status: 400,
                expires_at_ms: Some(now_ms + 600_000),
            },
        )]);

        assert!(store.refresh_all().await.is_err());

        let total_started = tokio::time::Instant::now();
        let mut max_wave = Duration::ZERO;
        for reason in [
            Some("redis_reconnect"),
            Some("remote"),
            Some("redis_reconnect"),
            Some("local_risk_write"),
            None,
        ] {
            cache.invalidate_prefixes(&["risk:bans:device:".to_string()], reason);
            tokio::task::yield_now().await;
            let wave_started = tokio::time::Instant::now();
            let mut handles = Vec::new();
            for _ in 0..6 {
                let s = Arc::clone(&store);
                let p = dev_p.clone();
                handles.push(tokio::spawn(async move {
                    s.find_device_or_session_ban(&p).await
                }));
            }
            for h in handles {
                assert!(
                    h.await.unwrap().unwrap().is_some(),
                    "existing ban must remain enforced under repeated risk:* invalidations"
                );
            }
            max_wave = max_wave.max(wave_started.elapsed());
        }
        let total_elapsed = total_started.elapsed();
        assert!(
            max_wave < Duration::from_millis(250),
            "single wave under repeated risk:* invalidations waited {max_wave:?} (must stay well below 600ms timeout)"
        );
        assert!(
            total_elapsed < Duration::from_millis(550),
            "5 waves of risk:* invalidations during stalled DB took {total_elapsed:?} (must stay bounded well below 5x timeout)"
        );
        assert!(
            store.refresh_coord.lock().consecutive_failures > 0,
            "consecutive_failures must not be reset to 0 by risk:* invalidations without a real refresh success"
        );

        store.close();
        accept_task.abort();
    }

    #[tokio::test]
    async fn slow_load_with_invalidation_near_deadline_applies_loaded_bans_and_preserves_local_writes()
     {
        let Some(pg) = RiskTestPg::open().await else {
            return;
        };
        let now_ms = current_time_ms();
        let now_iso = ms_to_iso(now_ms);
        let future_iso = ms_to_iso(now_ms + 600_000);
        let pg_dev_key =
            risk_subject_key("user:u-slow-apply", "device", "dev-slow-pg-loaded").unwrap();
        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "INSERT INTO refusal_device_blocks (
                    device_id, first_seen_at, last_seen_at, hit_count,
                    source_request_id, reason, subject_kind, identity_value, violations, expires_at
                 ) VALUES ($1, $2, $2, 0, 'req-slow-pg', 'slow_pg_ban', 'device', 'dev-slow-pg-loaded', 1, $3)",
                &[&pg_dev_key, &now_iso, &future_iso],
            )
            .await
            .unwrap();
        drop(client);

        let store = RiskSnapshotStore::new(
            StoreDatabase::Postgres(pg.pool.clone()),
            Arc::new(GatewayCache::new(GatewayCacheConfig::default())),
            RiskStoreConfig {
                refresh_interval: Duration::ZERO,
                refresh_timeout: Duration::from_millis(150),
                refresh_failure_cooldown: Duration::from_secs(10),
                ..RiskStoreConfig::default()
            },
        );

        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        store.after_load_pause.lock().push_back(RefreshPause {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });

        let s1 = Arc::clone(&store);
        let t1 = tokio::spawn(async move { s1.refresh_all().await });
        entered.notified().await;

        let local_p = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-slow-apply")),
            device_id: Some(CompactString::const_new("dev-slow-local-new")),
            ..Default::default()
        };
        store
            .record_violation(ViolationEvent {
                principal: local_p.clone(),
                request_id: CompactString::const_new("req-slow-local"),
                kind: CompactString::const_new("refusal_guard"),
                detail: None,
                rule_id: None,
                occurred_at_ms: now_ms,
            })
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_millis(180)).await;
        release.notify_one();

        let res = t1.await.unwrap();
        assert!(
            res.is_ok(),
            "successful DB load whose deadline elapsed before retry must not be recorded as a failure: {res:?}"
        );
        assert!(
            !store.is_in_refresh_cooldown(),
            "successful DB load near deadline must not enter failure cooldown"
        );
        assert!(
            store.bans_warm.load(Ordering::Acquire),
            "bans_warm must be true after applying already-loaded snapshot"
        );
        let pg_p = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-slow-apply")),
            device_id: Some(CompactString::const_new("dev-slow-pg-loaded")),
            ..Default::default()
        };
        assert!(
            store.lookup_ban_in_memory(&pg_p, now_ms).is_some(),
            "already-loaded PG ban must be applied instead of discarded"
        );
        assert!(
            store.lookup_ban_in_memory(&local_p, now_ms).is_some(),
            "concurrent local ban written during load must not be overwritten"
        );

        store.close();
        pg.cleanup().await;
    }

    #[tokio::test]
    async fn fallback_merge_preserves_local_ban_across_invalidation_and_remote_unban_clears_it() {
        let Some(pg) = RiskTestPg::open().await else {
            return;
        };
        let now_ms = current_time_ms();
        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let store = RiskSnapshotStore::new(
            StoreDatabase::Postgres(pg.pool.clone()),
            Arc::clone(&cache),
            RiskStoreConfig {
                refresh_interval: Duration::ZERO,
                refresh_timeout: Duration::from_millis(250),
                refresh_failure_cooldown: Duration::from_secs(10),
                ..RiskStoreConfig::default()
            },
        );
        store.refresh_all().await.unwrap();

        let entered1 = Arc::new(tokio::sync::Notify::new());
        let release1 = Arc::new(tokio::sync::Notify::new());
        store.after_load_pause.lock().push_back(RefreshPause {
            entered: Arc::clone(&entered1),
            release: Arc::clone(&release1),
        });

        let s1 = Arc::clone(&store);
        let t1 = tokio::spawn(async move { s1.refresh_all().await });
        entered1.notified().await;

        let x1_p = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-fb-merge")),
            device_id: Some(CompactString::const_new("dev-fb-sql-err")),
            ..Default::default()
        };
        let x1_key = risk_subject_key("user:u-fb-merge", "device", "dev-fb-sql-err").unwrap();
        store
            .record_violation(ViolationEvent {
                principal: x1_p.clone(),
                request_id: CompactString::const_new("req-fb-x1"),
                kind: CompactString::const_new("refusal_guard"),
                detail: None,
                rule_id: None,
                occurred_at_ms: now_ms,
            })
            .await
            .unwrap();
        store.invalidate_local_caches();

        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute("ALTER TABLE refusal_session_blocks RENAME COLUMN reason TO reason_tmp")
            .await
            .unwrap();
        drop(client);

        release1.notify_one();
        assert!(t1.await.unwrap().is_ok());
        assert!(
            store.lookup_ban_in_memory(&x1_p, now_ms).is_some(),
            "local ban written during load 1 must survive invalidation + load 2 SQL error fallback"
        );
        assert!(
            store
                .find_device_or_session_ban(&x1_p)
                .await
                .unwrap()
                .is_some(),
            "request check must still block local ban after load 2 SQL error fallback"
        );

        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute("ALTER TABLE refusal_session_blocks RENAME COLUMN reason_tmp TO reason")
            .await
            .unwrap();
        drop(client);
        store.refresh_all().await.unwrap();

        let entered2 = Arc::new(tokio::sync::Notify::new());
        let release2 = Arc::new(tokio::sync::Notify::new());
        store.after_load_pause.lock().push_back(RefreshPause {
            entered: Arc::clone(&entered2),
            release: Arc::clone(&release2),
        });

        let s2 = Arc::clone(&store);
        let t2 = tokio::spawn(async move { s2.refresh_all().await });
        entered2.notified().await;

        let x2_p = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-fb-merge")),
            device_id: Some(CompactString::const_new("dev-fb-timeout")),
            ..Default::default()
        };
        let x2_key = risk_subject_key("user:u-fb-merge", "device", "dev-fb-timeout").unwrap();
        store
            .record_violation(ViolationEvent {
                principal: x2_p.clone(),
                request_id: CompactString::const_new("req-fb-x2"),
                kind: CompactString::const_new("refusal_guard"),
                detail: None,
                rule_id: None,
                occurred_at_ms: now_ms,
            })
            .await
            .unwrap();
        cache.invalidate_prefixes(&["entity:user:".to_string()], Some("test"));

        let mut locker = pg.pool.get().await.unwrap();
        let lock_tx = locker.transaction().await.unwrap();
        lock_tx
            .batch_execute("LOCK TABLE refusal_session_blocks IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();

        release2.notify_one();
        assert!(t2.await.unwrap().is_ok());
        assert!(
            store.lookup_ban_in_memory(&x2_p, now_ms).is_some(),
            "local ban written during load 1 must survive entity invalidation + load 2 timeout fallback"
        );
        assert!(
            store
                .find_device_or_session_ban(&x2_p)
                .await
                .unwrap()
                .is_some(),
            "request check must still block local ban after load 2 timeout fallback"
        );

        lock_tx.rollback().await.unwrap();
        drop(locker);

        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "DELETE FROM refusal_device_blocks WHERE device_id = ANY($1)",
                &[&vec![x1_key, x2_key]],
            )
            .await
            .unwrap();
        drop(client);

        store.refresh_all().await.unwrap();
        assert!(
            store
                .find_device_or_session_ban(&x1_p)
                .await
                .unwrap()
                .is_none(),
            "remote unban of X1 must take effect once DB recovers and refreshes"
        );
        assert!(
            store
                .find_device_or_session_ban(&x2_p)
                .await
                .unwrap()
                .is_none(),
            "remote unban of X2 must take effect once DB recovers and refreshes"
        );

        store.close();
        pg.cleanup().await;
    }

    #[tokio::test]
    async fn invalidation_between_version_check_and_apply_is_not_lost_when_degraded() {
        let Some(pg) = RiskTestPg::open().await else {
            return;
        };
        let now_ms = current_time_ms();
        let now_iso = ms_to_iso(now_ms);
        let future_iso = ms_to_iso(now_ms + 600_000);
        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let store = RiskSnapshotStore::new(
            StoreDatabase::Postgres(pg.pool.clone()),
            Arc::clone(&cache),
            RiskStoreConfig {
                refresh_interval: Duration::ZERO,
                refresh_timeout: Duration::from_millis(200),
                refresh_failure_cooldown: Duration::from_secs(10),
                ..RiskStoreConfig::default()
            },
        );
        store.refresh_all().await.unwrap();

        let mut locker = pg.pool.get().await.unwrap();
        let lock_tx = locker.transaction().await.unwrap();
        lock_tx
            .batch_execute("LOCK TABLE refusal_device_blocks IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        assert!(store.refresh_all().await.is_err());
        lock_tx.rollback().await.unwrap();
        drop(locker);

        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        store.before_apply_pause.lock().push_back(RefreshPause {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });

        let s1 = Arc::clone(&store);
        let t1 = tokio::spawn(async move { s1.refresh_all().await });
        entered.notified().await;

        let race_p = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-atomic-race")),
            device_id: Some(CompactString::const_new("dev-atomic-race")),
            ..Default::default()
        };
        let race_key = risk_subject_key("user:u-atomic-race", "device", "dev-atomic-race").unwrap();
        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "INSERT INTO refusal_device_blocks (
                    device_id, first_seen_at, last_seen_at, hit_count,
                    source_request_id, reason, subject_kind, identity_value, violations, expires_at
                 ) VALUES ($1, $2, $2, 0, 'req-atomic-race', 'atomic_race_ban', 'device', 'dev-atomic-race', 1, $3)",
                &[&race_key, &now_iso, &future_iso],
            )
            .await
            .unwrap();
        drop(client);
        cache.invalidate_prefixes(&["risk:bans:device:".to_string()], Some("remote"));

        release.notify_one();
        t1.await.unwrap().unwrap();

        let mut seen = false;
        for _ in 0..20 {
            if store
                .find_device_or_session_ban(&race_p)
                .await
                .unwrap()
                .is_some()
            {
                seen = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            seen,
            "risk:* invalidation arriving right before apply while degraded must trigger retry or catchup instead of being lost"
        );

        store.close();
        pg.cleanup().await;
    }

    #[tokio::test]
    async fn entity_invalidation_after_risk_invalidation_does_not_mask_cooldown_probe() {
        let Some(pg) = RiskTestPg::open().await else {
            return;
        };
        let now_ms = current_time_ms();
        let now_iso = ms_to_iso(now_ms);
        let future_iso = ms_to_iso(now_ms + 600_000);
        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let store = RiskSnapshotStore::new(
            StoreDatabase::Postgres(pg.pool.clone()),
            Arc::clone(&cache),
            RiskStoreConfig {
                refresh_interval: Duration::ZERO,
                refresh_timeout: Duration::from_millis(200),
                refresh_failure_cooldown: Duration::from_secs(10),
                ..RiskStoreConfig::default()
            },
        );
        store.refresh_all().await.unwrap();

        let mut locker = pg.pool.get().await.unwrap();
        let lock_tx = locker.transaction().await.unwrap();
        lock_tx
            .batch_execute("LOCK TABLE refusal_device_blocks IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        assert!(store.refresh_all().await.is_err());
        lock_tx.rollback().await.unwrap();
        drop(locker);

        let dev_p = RiskPrincipal {
            owner_id: Some(CompactString::const_new("u-entity-mask")),
            device_id: Some(CompactString::const_new("dev-risk-then-entity")),
            ..Default::default()
        };
        let dev_key =
            risk_subject_key("user:u-entity-mask", "device", "dev-risk-then-entity").unwrap();
        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "INSERT INTO refusal_device_blocks (
                    device_id, first_seen_at, last_seen_at, hit_count,
                    source_request_id, reason, subject_kind, identity_value, violations, expires_at
                 ) VALUES ($1, $2, $2, 0, 'req-entity-mask', 'risk_then_entity', 'device', 'dev-risk-then-entity', 1, $3)",
                &[&dev_key, &now_iso, &future_iso],
            )
            .await
            .unwrap();
        drop(client);

        store.invalidate_local_caches();
        cache.invalidate_prefixes(&["entity:evidence_files:".to_string()], Some("test"));

        assert!(
            store
                .find_device_or_session_ban(&dev_p)
                .await
                .unwrap()
                .is_some(),
            "subsequent entity:* invalidation during cooldown must not mask an unprobed risk:* invalidation"
        );

        store.close();
        pg.cleanup().await;
    }
}
