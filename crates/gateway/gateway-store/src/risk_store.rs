use crate::auth::{current_time_ms, ms_to_iso, parse_iso_to_ms};
use crate::cache::GatewayCache;
use crate::crypto::sha256_hex;
use crate::db::StoreDatabase;
use crate::error::StoreError;
use crate::models::{BanRecord, RefusalPolicySnapshot, RiskPrincipal, ViolationEvent};
use crate::traits::RiskDataStore;
use arc_swap::ArcSwap;
use async_trait::async_trait;
use compact_str::CompactString;
use dashmap::DashMap;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Exact 8 refusal policy setting keys matching `src/lib/protocol/unified-pre-dispatch.mjs`.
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

/// Escalating ban steps in minutes: 10m -> 30m -> 1d (1440m) -> permanent (`0`).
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

const DEFAULT_SNAPSHOT_REFRESH_INTERVAL_MS: u64 = 15_000;

/// Compute the SHA-256 subject key matching `src/lib/db/repos/refusal-device-blocks-repo.mjs`:
/// `'risk:' + sha256(JSON.stringify([principal || '', kind, value]))`.
pub fn risk_subject_key(principal: &str, kind: &str, value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let json = serde_json::to_string(&(principal, kind, trimmed)).ok()?;
    Some(format!("risk:{}", sha256_hex(json.as_bytes())))
}

/// Format `RiskPrincipal` into Node's `riskPrincipal(req)` SSOT string
/// (`src/lib/core/refusal-guard.mjs:1930-1935`: `user:<id>` | `key:<id>` | `platform`)
/// so SHA-256 subject keys in `refusal_device_blocks` match across Node and Rust.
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
    pub ban_steps_min: Vec<u64>,
}

impl Default for RiskStoreConfig {
    fn default() -> Self {
        Self {
            refresh_interval: Duration::from_millis(DEFAULT_SNAPSHOT_REFRESH_INTERVAL_MS),
            ban_steps_min: DEFAULT_BAN_STEPS_MIN.to_vec(),
        }
    }
}

/// Async cached risk snapshot store implementing `RiskDataStore` with zero blocking sync DB
/// calls on the request hot path.
pub struct RiskSnapshotStore {
    db: StoreDatabase,
    cache: Arc<GatewayCache>,
    snapshot: Arc<ArcSwap<RefusalPolicySnapshot>>,
    ban_steps_min: Vec<u64>,
    /// In-memory L1 cache of active bans keyed by DB primary key (`device_id` / `session_id`).
    device_bans: Arc<DashMap<String, BanRecord>>,
    session_bans: Arc<DashMap<String, BanRecord>>,
    device_aliases: Arc<DashMap<String, String>>,
    bans_warm: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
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
                loaded_at_ms: 0,
            })),
            ban_steps_min: if config.ban_steps_min.is_empty() {
                DEFAULT_BAN_STEPS_MIN.to_vec()
            } else {
                config.ban_steps_min
            },
            device_bans: Arc::new(DashMap::new()),
            session_bans: Arc::new(DashMap::new()),
            device_aliases: Arc::new(DashMap::new()),
            bans_warm: Arc::new(AtomicBool::new(false)),
            closed: Arc::new(AtomicBool::new(false)),
        });

        // Wire cache invalidation listener (`risk:` / `entity:`).
        let weak = Arc::downgrade(&store);
        cache.register_listener(move |prefixes, reason| {
            if reason == Some("self_record_violation") {
                return;
            }
            let risk_hit = prefixes
                .iter()
                .any(|p| p.starts_with("risk:") || p.starts_with("entity:"));
            if !risk_hit {
                return;
            }
            if let Some(s) = weak.upgrade() {
                s.invalidate_local_caches();
                if let Ok(rt) = tokio::runtime::Handle::try_current() {
                    rt.spawn(async move {
                        let _ = s.refresh_all().await;
                    });
                }
            }
        });

        // Start background async snapshot refresher when inside a Tokio runtime.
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
        self.device_bans.clear();
        self.session_bans.clear();
        self.device_aliases.clear();
        self.bans_warm.store(false, Ordering::Release);
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    /// Asynchronously refresh both `RefusalPolicySnapshot` and active ban maps from DB.
    pub async fn refresh_all(&self) -> Result<Arc<RefusalPolicySnapshot>, StoreError> {
        let now_ms = current_time_ms();
        let now_iso_str = ms_to_iso(now_ms);
        let loaded = match &self.db {
            StoreDatabase::Postgres(pool) => load_risk_state_pg(pool, &now_iso_str, now_ms).await?,
        };

        let snap = Arc::new(loaded.snapshot);
        self.snapshot.store(Arc::clone(&snap));

        self.device_bans.clear();
        for (k, v) in loaded.device_bans {
            self.device_bans.insert(k, v);
        }
        self.session_bans.clear();
        for (k, v) in loaded.session_bans {
            self.session_bans.insert(k, v);
        }
        self.device_aliases.clear();
        for (k, v) in loaded.device_aliases {
            self.device_aliases.insert(k, v);
        }
        self.bans_warm.store(true, Ordering::Release);

        Ok(snap)
    }

    fn effective_ban_steps_min(&self) -> Vec<u64> {
        let snap = self.snapshot.load();
        parse_snapshot_ban_steps(&snap.settings).unwrap_or_else(|| self.ban_steps_min.clone())
    }

    fn lookup_ban_in_memory(&self, principal: &RiskPrincipal, now_ms: u64) -> Option<BanRecord> {
        let canonical_p = canonical_principal_id(principal);
        let legacy_p = legacy_principal_id(principal);

        // 1. Hashed device key (+ alias indirection + legacy unprefixed principal + legacy raw device_id)
        if let Some(dev) = principal
            .device_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            for candidate in [
                Some(canonical_p.as_str()),
                (legacy_p != canonical_p.as_str()).then_some(legacy_p),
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
                        if rec.expires_at_ms.map(|e| e > now_ms).unwrap_or(true) {
                            return Some(rec.clone());
                        }
                    }
                }
            }
            if let Some(entry) = self.device_bans.get(dev) {
                let rec = entry.value();
                if rec.expires_at_ms.map(|e| e > now_ms).unwrap_or(true) {
                    return Some(rec.clone());
                }
            }
        }

        // 2. Direct permanent session block (`refusal_session_blocks`) and tenant-scoped
        //    session block in `refusal_device_blocks` (`subject_kind='session'`).
        if let Some(sess) = principal
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Some(entry) = self.session_bans.get(sess) {
                let rec = entry.value();
                if rec.expires_at_ms.map(|e| e > now_ms).unwrap_or(true) {
                    return Some(rec.clone());
                }
            }
            for candidate in [
                Some(canonical_p.as_str()),
                (legacy_p != canonical_p.as_str()).then_some(legacy_p),
            ]
            .into_iter()
            .flatten()
            {
                if let Some(skey) = risk_subject_key(candidate, "session", sess) {
                    if let Some(entry) = self.device_bans.get(&skey) {
                        let rec = entry.value();
                        if rec.expires_at_ms.map(|e| e > now_ms).unwrap_or(true) {
                            return Some(rec.clone());
                        }
                    }
                }
            }
        }

        None
    }
    async fn record_ban_hit(&self, ban: &BanRecord, now_ms: u64) {
        let now_iso_str = ms_to_iso(now_ms);
        let key = ban.key.as_str();
        let is_session_table =
            self.session_bans.contains_key(key) && !self.device_bans.contains_key(key);
        match &self.db {
            StoreDatabase::Postgres(pool) => {
                if let Ok(client) = pool.get().await {
                    if is_session_table {
                        let _ = client
                            .execute(
                                "UPDATE refusal_session_blocks SET hit_count = hit_count + 1, last_seen_at = $1 WHERE session_id = $2",
                                &[&now_iso_str, &key],
                            )
                            .await;
                    } else {
                        let _ = client
                            .execute(
                                "UPDATE refusal_device_blocks SET hit_count = hit_count + 1, last_seen_at = $1 WHERE device_id = $2",
                                &[&now_iso_str, &key],
                            )
                            .await;
                    }
                }
            }
        }
    }
}

#[async_trait]
impl RiskDataStore for RiskSnapshotStore {
    fn refusal_policy_snapshot(&self) -> Arc<RefusalPolicySnapshot> {
        self.snapshot.load_full()
    }

    async fn find_device_or_session_ban(
        &self,
        principal: &RiskPrincipal,
    ) -> Result<Option<BanRecord>, StoreError> {
        if !self.bans_warm.load(Ordering::Acquire) {
            let _ = self.refresh_all().await;
        }
        let now_ms = current_time_ms();
        let found = self.lookup_ban_in_memory(principal, now_ms);
        if let Some(ref ban) = found {
            self.record_ban_hit(ban, now_ms).await;
        }
        Ok(found)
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

        // Escalate device_id using the configured 4-tier ladder (10m -> 30m -> 1440m -> permanent)
        // and, when session_id is present, apply the same 4-tier escalation to session_id
        // (`subject_kind = 'session'`).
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
            let fp = event.rule_id.as_deref().map(ToString::to_string);
            let identity_val = dev.to_string();
            let sess_val = opt_sess.as_ref().map(|(_, s)| s.clone());
            let sess_pair = opt_sess.clone();
            let steps = self.effective_ban_steps_min();

            // Read authoritative prior violation counts inside the DB transaction so
            // escalation is lossless across cache invalidations and sibling instances.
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
                    let prior_row = tx
                        .query_opt(
                            "SELECT violations, expires_at FROM refusal_device_blocks WHERE device_id = $1 FOR UPDATE",
                            &[&device_key],
                        )
                        .await
                        .map_err(|e| StoreError::Database(e.to_string()))?;
                    let prior: i32 = prior_row.as_ref().map(|r| r.get(0)).unwrap_or(0);
                    let prior_perm = prior_row.as_ref().is_some_and(|r| {
                        r.get::<_, Option<String>>(1).is_none_or(|s| s.is_empty())
                    });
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

                    let sess_exp_ms = if let Some((ref skey, ref sraw)) = sess_pair {
                        let prior_s_row = tx
                            .query_opt(
                                "SELECT violations, expires_at FROM refusal_device_blocks WHERE device_id = $1 FOR UPDATE",
                                &[&skey],
                            )
                            .await
                            .map_err(|e| StoreError::Database(e.to_string()))?;
                        let prior_s: i32 = prior_s_row.as_ref().map(|r| r.get(0)).unwrap_or(0);
                        let prior_s_perm = prior_s_row.as_ref().is_some_and(|r| {
                            r.get::<_, Option<String>>(1).is_none_or(|s| s.is_empty())
                        });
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

            if let Some((skey, _)) = opt_sess {
                let sess_ban = BanRecord {
                    scope: CompactString::const_new("session"),
                    key: CompactString::from(skey.as_str()),
                    reason: reason.clone(),
                    http_status: 400,
                    expires_at_ms: sess_expires_at_ms,
                };
                self.device_bans.insert(skey, sess_ban);
            }

            let ban = BanRecord {
                scope: CompactString::const_new("device"),
                key: CompactString::from(device_key.as_str()),
                reason,
                http_status: 400,
                expires_at_ms,
            };
            self.device_bans.insert(device_key, ban.clone());
            self.bans_warm.store(true, Ordering::Release);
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
                    let prior_s_row = tx
                        .query_opt(
                            "SELECT violations, expires_at FROM refusal_device_blocks WHERE device_id = $1 FOR UPDATE",
                            &[&session_key],
                        )
                        .await
                        .map_err(|e| StoreError::Database(e.to_string()))?;
                    let prior_s: i32 = prior_s_row.as_ref().map(|r| r.get(0)).unwrap_or(0);
                    let prior_s_perm = prior_s_row.as_ref().is_some_and(|r| {
                        r.get::<_, Option<String>>(1).is_none_or(|s| s.is_empty())
                    });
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
            self.device_bans.insert(session_key, ban.clone());
            self.bans_warm.store(true, Ordering::Release);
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

        let (persisted_reason, persisted_exp_iso): (String, Option<String>) = match &self.db {
            StoreDatabase::Postgres(pool) => {
                let client = pool
                    .get()
                    .await
                    .map_err(|e| StoreError::Database(e.to_string()))?;
                let row = client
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
        self.device_bans.insert(subject_key, ban.clone());
        self.bans_warm.store(true, Ordering::Release);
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
}

struct LoadedRiskState {
    snapshot: RefusalPolicySnapshot,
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

async fn load_risk_state_pg(
    pool: &deadpool_postgres::Pool,
    now_iso_str: &str,
    now_ms: u64,
) -> Result<LoadedRiskState, StoreError> {
    let client = pool
        .get()
        .await
        .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;

    let mut settings = BTreeMap::new();
    let mut distill_rules = Vec::new();
    let mut jev_config = serde_json::Value::Null;

    let keys: Vec<&str> = REFUSAL_POLICY_SETTING_KEYS
        .iter()
        .copied()
        .chain([DISTILL_RULES_SETTING_KEY, JEV_INTERCEPT_SETTING_KEY])
        .collect();
    if let Ok(rows) = client
        .query(
            "SELECT key, value FROM settings WHERE key = ANY($1)",
            &[&keys],
        )
        .await
    {
        for r in rows {
            let k: String = r.get(0);
            let raw_v: String = r.get(1);
            let parsed = serde_json::from_str::<serde_json::Value>(&raw_v)
                .unwrap_or(serde_json::Value::String(raw_v));
            if REFUSAL_POLICY_SETTING_KEYS.contains(&k.as_str()) {
                settings.insert(k, parsed);
            } else if k == DISTILL_RULES_SETTING_KEY {
                distill_rules = parse_distill_rules(parsed);
            } else if k == JEV_INTERCEPT_SETTING_KEY {
                jev_config = parsed;
            }
        }
    }

    let mut refusal_guards = Vec::new();
    if let Ok(rows) = client
        .query(
            "SELECT fingerprint, model, first_seen_at, last_seen_at, hit_count,
                    source_request_id, error_message, preview, expires_at, signature
             FROM refusal_guards
             WHERE expires_at IS NULL OR expires_at > $1",
            &[&now_iso_str],
        )
        .await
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

    let mut device_bans = Vec::new();
    if let Ok(rows) = client
        .query(
            "SELECT device_id, subject_kind, reason, expires_at
             FROM refusal_device_blocks
             WHERE expires_at IS NULL OR expires_at = '' OR expires_at > $1",
            &[&now_iso_str],
        )
        .await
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
    if let Ok(rows) = client
        .query("SELECT alias_key, device_key FROM risk_device_aliases", &[])
        .await
    {
        for r in rows {
            device_aliases.push((r.get::<_, String>(0), r.get::<_, String>(1)));
        }
    }

    let mut session_bans = Vec::new();
    if let Ok(rows) = client
        .query("SELECT session_id, reason FROM refusal_session_blocks", &[])
        .await
    {
        for r in rows {
            let sid: String = r.get(0);
            let reason: Option<String> = r.get(1);
            session_bans.push((
                sid.clone(),
                BanRecord {
                    scope: CompactString::const_new("session"),
                    key: CompactString::from(sid),
                    reason: reason.unwrap_or_else(|| "refusal".to_string()),
                    http_status: 400,
                    expires_at_ms: None,
                },
            ));
        }
    }

    Ok(LoadedRiskState {
        snapshot: RefusalPolicySnapshot {
            settings,
            refusal_guards,
            distill_rules,
            jev_config,
            loaded_at_ms: now_ms,
        },
        device_bans,
        session_bans,
        device_aliases,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::GatewayCacheConfig;
    use crate::db::{PgPool, build_pg_pool};

    struct RiskTestPg {
        base_url: String,
        schema: String,
        pool: PgPool,
    }

    impl RiskTestPg {
        async fn open() -> Option<Self> {
            let base_url = ["TEST_PG_URL", "VM2API_TEST_PG_URL"].iter().find_map(|k| {
                std::env::var(k)
                    .ok()
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
            })?;
            let schema = format!(
                "risk_test_{}_{}",
                std::process::id(),
                current_time_ms() % 1_000_000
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
                    signature TEXT
                );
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

        // Both Node-formatted (`user:u_99`) and legacy unprefixed (`u_99`) bans resolve on read.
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

        // Strike 1 uses dynamic `ban_steps = [30, 0]` (30m instead of default 10m),
        // keeps canonical `kind` ("upstream:usage_policy") over raw `detail`,
        // and also writes a 30m tenant-scoped session block on Strike 1.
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

        // Follow-up shorter `record_session_ban` (10m) must NOT downgrade the 30m session block!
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

        // Strike 2 escalates both device and session to permanent (`expires_at_ms = None`).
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

        // Follow-up temporary `record_session_ban` must NOT downgrade the permanent session block!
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

        // Even from another device (no device_id), the poisoned session stays permanently blocked for tenant-a...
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

        // ...while tenant-b using the same session_id string is NOT cross-tenant poisoned!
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

        // Repeat hits on active ban increment hit_count without incrementing violations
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

        // Simulated restart: fresh store reload keeps permanent device + session bans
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
}
