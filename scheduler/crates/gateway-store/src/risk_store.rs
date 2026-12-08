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

/// Exact 6 refusal policy setting keys matching `src/lib/protocol/unified-pre-dispatch.mjs`.
pub const REFUSAL_POLICY_SETTING_KEYS: &[&str] = &[
    "refusal_guard_enabled",
    "refusal_similarity_enabled",
    "refusal_similarity",
    "refusal_device_block_enabled",
    "refusal_session_block_enabled",
    "risk_audit_policy",
];

pub const DISTILL_RULES_SETTING_KEY: &str = "distill_rules";
pub const JEV_INTERCEPT_SETTING_KEY: &str = "jev_intercept";

/// Escalating ban steps in minutes matching `DEFAULT_BAN_STEPS = [10, 10, 0]` (`0` = permanent).
pub const DEFAULT_BAN_STEPS_MIN: &[u64] = &[10, 10, 0];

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
        if idx + 1 < arr.len() {
            if mins == 0 {
                return None;
            }
            if idx > 0 && mins < out[idx - 1] {
                return None;
            }
        } else if mins != 0 {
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
                let mut ticker = tokio::time::interval(interval);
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
            StoreDatabase::Sqlite(sqlite) => {
                let iso = now_iso_str.clone();
                sqlite
                    .read(move |conn| load_risk_state_sqlite(conn, &iso, now_ms))
                    .await?
            }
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
        Ok(self.lookup_ban_in_memory(principal, now_ms))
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

        // Prefer device-level escalating ban if device_id is present (while also persisting
        // the permanent tenant-scoped session block so poisoned sessions stay blocked after
        // temporary strike-1/2 device cooldowns expire); otherwise persist tenant-scoped session block.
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

            // Read authoritative prior violation count inside the DB transaction so
            // escalation is lossless across cache invalidations and sibling instances.
            let (_next_violations, expires_at_ms) = match &self.db {
                StoreDatabase::Sqlite(sqlite) => {
                    let dk = device_key.clone();
                    let at = now_iso_str.clone();
                    let why = reason.clone();
                    sqlite
                        .write(move |conn| {
                            let tx = conn
                                .transaction_with_behavior(
                                    rusqlite::TransactionBehavior::Immediate,
                                )
                                .map_err(|e| StoreError::Database(e.to_string()))?;
                            let prior: i64 = tx
                                .query_row(
                                    "SELECT violations FROM refusal_device_blocks WHERE device_id = ?1",
                                    rusqlite::params![&dk],
                                    |r| r.get(0),
                                )
                                .unwrap_or(0);
                            let next_v = (prior.max(0) as u32) + 1;
                            let step_idx = (next_v as usize)
                                .saturating_sub(1)
                                .min(steps.len().saturating_sub(1));
                            let minutes = steps[step_idx];
                            let exp_ms = if minutes == 0 {
                                None
                            } else {
                                Some(now_ms + minutes * 60_000)
                            };
                            let exp_iso = exp_ms.map(ms_to_iso);

                            tx.execute(
                                "INSERT INTO refusal_device_blocks (
                                    device_id, first_seen_at, last_seen_at, hit_count,
                                    source_request_id, fingerprint, reason,
                                    subject_kind, identity_value, session_id, violations, expires_at
                                 ) VALUES (?1, ?2, ?2, 0, ?3, ?4, ?5, 'device', ?6, ?7, ?8, ?9)
                                 ON CONFLICT(device_id) DO UPDATE SET
                                    last_seen_at = excluded.last_seen_at,
                                    source_request_id = excluded.source_request_id,
                                    fingerprint = excluded.fingerprint,
                                    reason = excluded.reason,
                                    session_id = COALESCE(excluded.session_id, refusal_device_blocks.session_id),
                                    violations = MAX(refusal_device_blocks.violations, excluded.violations),
                                    expires_at = CASE
                                      WHEN refusal_device_blocks.expires_at IS NULL THEN NULL
                                      WHEN excluded.expires_at IS NULL THEN NULL
                                      ELSE excluded.expires_at
                                    END",
                                rusqlite::params![
                                    dk,
                                    at,
                                    req_id,
                                    fp,
                                    why,
                                    identity_val,
                                    sess_val,
                                    next_v as i64,
                                    exp_iso,
                                ],
                            )
                            .map_err(|e| StoreError::Database(e.to_string()))?;

                            if let Some((ref skey, ref sraw)) = sess_pair {
                                tx.execute(
                                    "INSERT INTO refusal_device_blocks (
                                        device_id, first_seen_at, last_seen_at, hit_count,
                                        source_request_id, fingerprint, reason,
                                        subject_kind, identity_value, session_id, violations, expires_at
                                     ) VALUES (?1, ?2, ?2, 0, ?3, ?4, ?5, 'session', ?6, ?6, ?7, NULL)
                                     ON CONFLICT(device_id) DO UPDATE SET
                                        last_seen_at = excluded.last_seen_at,
                                        source_request_id = excluded.source_request_id,
                                        fingerprint = COALESCE(excluded.fingerprint, refusal_device_blocks.fingerprint),
                                        reason = excluded.reason,
                                        violations = MAX(refusal_device_blocks.violations, excluded.violations),
                                        expires_at = NULL",
                                    rusqlite::params![
                                        skey,
                                        at,
                                        req_id,
                                        fp,
                                        why,
                                        sraw,
                                        next_v as i64,
                                    ],
                                )
                                .map_err(|e| StoreError::Database(e.to_string()))?;
                            }

                            tx.commit()
                                .map_err(|e| StoreError::Database(e.to_string()))?;
                            Ok((next_v, exp_ms))
                        })
                        .await?
                }
                StoreDatabase::Postgres(pool) => {
                    let mut client = pool
                        .get()
                        .await
                        .map_err(|e| StoreError::Database(e.to_string()))?;
                    let tx = client
                        .transaction()
                        .await
                        .map_err(|e| StoreError::Database(e.to_string()))?;
                    let prior: i32 = tx
                        .query_opt(
                            "SELECT violations FROM refusal_device_blocks WHERE device_id = $1 FOR UPDATE",
                            &[&device_key],
                        )
                        .await
                        .map_err(|e| StoreError::Database(e.to_string()))?
                        .map(|r| r.get(0))
                        .unwrap_or(0);
                    let next_v = (prior.max(0) as u32) + 1;
                    let step_idx = (next_v as usize)
                        .saturating_sub(1)
                        .min(steps.len().saturating_sub(1));
                    let minutes = steps[step_idx];
                    let exp_ms = if minutes == 0 {
                        None
                    } else {
                        Some(now_ms + minutes * 60_000)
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
                              WHEN refusal_device_blocks.expires_at IS NULL THEN NULL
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

                    if let Some((ref skey, ref sraw)) = sess_pair {
                        tx.execute(
                            "INSERT INTO refusal_device_blocks (
                                device_id, first_seen_at, last_seen_at, hit_count,
                                source_request_id, fingerprint, reason,
                                subject_kind, identity_value, session_id, violations, expires_at
                             ) VALUES ($1, $2, $2, 0, $3, $4, $5, 'session', $6, $6, $7, NULL)
                             ON CONFLICT(device_id) DO UPDATE SET
                                last_seen_at = EXCLUDED.last_seen_at,
                                source_request_id = EXCLUDED.source_request_id,
                                fingerprint = COALESCE(EXCLUDED.fingerprint, refusal_device_blocks.fingerprint),
                                reason = EXCLUDED.reason,
                                violations = GREATEST(refusal_device_blocks.violations, EXCLUDED.violations),
                                expires_at = NULL",
                            &[&skey, &now_iso_str, &req_id, &fp, &reason, &sraw, &v_i32],
                        )
                        .await
                        .map_err(|e| StoreError::Database(e.to_string()))?;
                    }

                    tx.commit()
                        .await
                        .map_err(|e| StoreError::Database(e.to_string()))?;
                    (next_v, exp_ms)
                }
            };

            if let Some((skey, _)) = opt_sess {
                let sess_ban = BanRecord {
                    scope: CompactString::const_new("session"),
                    key: CompactString::from(skey.as_str()),
                    reason: reason.clone(),
                    http_status: 400,
                    expires_at_ms: None,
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
            match &self.db {
                StoreDatabase::Sqlite(sqlite) => {
                    let sk = session_key.clone();
                    let sr = sess_raw.clone();
                    let at = now_iso_str.clone();
                    sqlite
                        .write(move |conn| {
                            conn.execute(
                                "INSERT INTO refusal_device_blocks (
                                    device_id, first_seen_at, last_seen_at, hit_count,
                                    source_request_id, fingerprint, reason,
                                    subject_kind, identity_value, session_id, violations, expires_at
                                 ) VALUES (?1, ?2, ?2, 0, ?3, ?4, ?5, 'session', ?6, ?6, 1, NULL)
                                 ON CONFLICT(device_id) DO UPDATE SET
                                    last_seen_at = excluded.last_seen_at,
                                    source_request_id = excluded.source_request_id,
                                    fingerprint = COALESCE(excluded.fingerprint, refusal_device_blocks.fingerprint),
                                    reason = excluded.reason,
                                    expires_at = NULL",
                                rusqlite::params![sk, at, req_id, fp, why, sr],
                            )
                            .map_err(|e| StoreError::Database(e.to_string()))?;
                            Ok(())
                        })
                        .await?;
                }
                StoreDatabase::Postgres(pool) => {
                    let client = pool
                        .get()
                        .await
                        .map_err(|e| StoreError::Database(e.to_string()))?;
                    client
                        .execute(
                            "INSERT INTO refusal_device_blocks (
                                device_id, first_seen_at, last_seen_at, hit_count,
                                source_request_id, fingerprint, reason,
                                subject_kind, identity_value, session_id, violations, expires_at
                             ) VALUES ($1, $2, $2, 0, $3, $4, $5, 'session', $6, $6, 1, NULL)
                             ON CONFLICT(device_id) DO UPDATE SET
                                last_seen_at = EXCLUDED.last_seen_at,
                                source_request_id = EXCLUDED.source_request_id,
                                fingerprint = COALESCE(EXCLUDED.fingerprint, refusal_device_blocks.fingerprint),
                                reason = EXCLUDED.reason,
                                expires_at = NULL",
                            &[&session_key, &now_iso_str, &req_id, &fp, &why, &sess_raw],
                        )
                        .await
                        .map_err(|e| StoreError::Database(e.to_string()))?;
                }
            }

            let ban = BanRecord {
                scope: CompactString::const_new("session"),
                key: CompactString::from(session_key.as_str()),
                reason,
                http_status: 400,
                expires_at_ms: None,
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
            StoreDatabase::Sqlite(sqlite) => {
                let dk = subject_key.clone();
                let at = now_iso_str.clone();
                let exp = exp_iso_str.clone();
                let why = clipped_reason.clone();
                let rid = req_id_str.clone();
                let sv = sess_owned.clone();
                sqlite
                    .write(move |conn| {
                        let tx = conn
                            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                            .map_err(|e| StoreError::Database(e.to_string()))?;
                        tx.execute(
                            "INSERT INTO refusal_device_blocks (
                                device_id, first_seen_at, last_seen_at, hit_count,
                                source_request_id, fingerprint, reason,
                                subject_kind, identity_value, session_id, violations, expires_at
                             ) VALUES (?1, ?2, ?2, 0, ?3, NULL, ?4, 'session', ?5, ?5, 1, ?6)
                             ON CONFLICT(device_id) DO UPDATE SET
                                last_seen_at = CASE
                                  WHEN refusal_device_blocks.expires_at IS NULL THEN refusal_device_blocks.last_seen_at
                                  ELSE excluded.last_seen_at
                                END,
                                source_request_id = CASE
                                  WHEN refusal_device_blocks.expires_at IS NULL THEN refusal_device_blocks.source_request_id
                                  ELSE excluded.source_request_id
                                END,
                                reason = CASE
                                  WHEN refusal_device_blocks.expires_at IS NULL THEN refusal_device_blocks.reason
                                  ELSE excluded.reason
                                END,
                                expires_at = CASE
                                  WHEN refusal_device_blocks.expires_at IS NULL THEN NULL
                                  ELSE excluded.expires_at
                                END",
                            rusqlite::params![&dk, at, rid, &why, sv, exp],
                        )
                        .map_err(|e| StoreError::Database(e.to_string()))?;
                        let row: (Option<String>, Option<String>) = tx
                            .query_row(
                                "SELECT reason, expires_at FROM refusal_device_blocks WHERE device_id = ?1",
                                rusqlite::params![&dk],
                                |r| Ok((r.get(0)?, r.get(1)?)),
                            )
                            .map_err(|e| StoreError::Database(e.to_string()))?;
                        tx.commit()
                            .map_err(|e| StoreError::Database(e.to_string()))?;
                        Ok((row.0.unwrap_or(why), row.1))
                    })
                    .await?
            }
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
                              WHEN refusal_device_blocks.expires_at IS NULL THEN refusal_device_blocks.last_seen_at
                              ELSE EXCLUDED.last_seen_at
                            END,
                            source_request_id = CASE
                              WHEN refusal_device_blocks.expires_at IS NULL THEN refusal_device_blocks.source_request_id
                              ELSE EXCLUDED.source_request_id
                            END,
                            reason = CASE
                              WHEN refusal_device_blocks.expires_at IS NULL THEN refusal_device_blocks.reason
                              ELSE EXCLUDED.reason
                            END,
                            expires_at = CASE
                              WHEN refusal_device_blocks.expires_at IS NULL THEN NULL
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

fn load_risk_state_sqlite(
    conn: &rusqlite::Connection,
    now_iso_str: &str,
    now_ms: u64,
) -> Result<LoadedRiskState, StoreError> {
    let mut settings = BTreeMap::new();
    let mut distill_rules = Vec::new();
    let mut jev_config = serde_json::Value::Null;

    if let Ok(mut stmt) = conn.prepare("SELECT key, value FROM settings") {
        if let Ok(rows) =
            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        {
            for (k, raw_v) in rows.flatten() {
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
    }

    let mut refusal_guards = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT fingerprint, model, first_seen_at, last_seen_at, hit_count,
                source_request_id, error_message, preview, expires_at, signature
         FROM refusal_guards
         WHERE expires_at IS NULL OR expires_at > ?1",
    ) {
        if let Ok(rows) = stmt.query_map(rusqlite::params![now_iso_str], |r| {
            Ok(serde_json::json!({
                "fingerprint": r.get::<_, String>(0)?,
                "model": r.get::<_, String>(1)?,
                "first_seen_at": r.get::<_, String>(2)?,
                "last_seen_at": r.get::<_, String>(3)?,
                "hit_count": r.get::<_, i64>(4)?,
                "source_request_id": r.get::<_, Option<String>>(5)?,
                "error_message": r.get::<_, Option<String>>(6)?,
                "preview": r.get::<_, Option<String>>(7)?,
                "expires_at": r.get::<_, Option<String>>(8)?,
                "signature": r.get::<_, Option<String>>(9)?,
            }))
        }) {
            for row in rows.flatten() {
                refusal_guards.push(row);
            }
        }
    }

    let mut device_bans = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT device_id, subject_kind, reason, expires_at
         FROM refusal_device_blocks
         WHERE expires_at IS NULL OR expires_at > ?1",
    ) {
        if let Ok(rows) = stmt.query_map(rusqlite::params![now_iso_str], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?
                    .unwrap_or_else(|| "device".to_string()),
                r.get::<_, Option<String>>(2)?
                    .unwrap_or_else(|| "refusal_guard".to_string()),
                r.get::<_, Option<String>>(3)?,
            ))
        }) {
            for (device_id, scope, reason, expires_at) in rows.flatten() {
                let expires_at_ms = expires_at.as_deref().and_then(parse_iso_to_ms);
                device_bans.push((
                    device_id.clone(),
                    BanRecord {
                        scope: CompactString::from(scope),
                        key: CompactString::from(device_id),
                        reason,
                        http_status: 400,
                        expires_at_ms,
                    },
                ));
            }
        }
    }

    let mut device_aliases = Vec::new();
    if let Ok(mut stmt) = conn.prepare("SELECT alias_key, device_key FROM risk_device_aliases") {
        if let Ok(rows) =
            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        {
            for pair in rows.flatten() {
                device_aliases.push(pair);
            }
        }
    }

    let mut session_bans = Vec::new();
    if let Ok(mut stmt) = conn.prepare("SELECT session_id, reason FROM refusal_session_blocks") {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?
                    .unwrap_or_else(|| "refusal".to_string()),
            ))
        }) {
            for (sid, reason) in rows.flatten() {
                session_bans.push((
                    sid.clone(),
                    BanRecord {
                        scope: CompactString::const_new("session"),
                        key: CompactString::from(sid),
                        reason,
                        http_status: 400,
                        expires_at_ms: None,
                    },
                ));
            }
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
             WHERE expires_at IS NULL OR expires_at > $1",
            &[&now_iso_str],
        )
        .await
    {
        for r in rows {
            let device_id: String = r.get(0);
            let scope: Option<String> = r.get(1);
            let reason: Option<String> = r.get(2);
            let expires_at: Option<String> = r.get(3);
            let expires_at_ms = expires_at.as_deref().and_then(parse_iso_to_ms);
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
    use crate::db::SqliteStore;

    struct TempSqliteGuard(std::path::PathBuf);

    impl Drop for TempSqliteGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            let _ = std::fs::remove_file(format!("{}-wal", self.0.display()));
            let _ = std::fs::remove_file(format!("{}-shm", self.0.display()));
        }
    }

    async fn open_in_memory_risk_sqlite() -> (Arc<SqliteStore>, TempSqliteGuard) {
        let path = std::env::temp_dir().join(format!(
            "vm2api-risk-parity-{}-{}.db",
            std::process::id(),
            current_time_ms()
        ));
        let guard = TempSqliteGuard(path.clone());
        let sqlite = SqliteStore::open(&path).unwrap();
        sqlite
            .write(|conn| {
                conn.execute_batch(
                    "CREATE TABLE IF NOT EXISTS settings (
                        key TEXT PRIMARY KEY,
                        value TEXT NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS refusal_guards (
                        fingerprint TEXT PRIMARY KEY,
                        model TEXT NOT NULL,
                        first_seen_at TEXT NOT NULL,
                        last_seen_at TEXT NOT NULL,
                        hit_count INTEGER NOT NULL DEFAULT 0,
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
                        hit_count INTEGER NOT NULL DEFAULT 0,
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
                        hit_count INTEGER NOT NULL DEFAULT 0,
                        source_request_id TEXT,
                        reason TEXT
                    );",
                )
                .map_err(|e| StoreError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .unwrap();
        (sqlite, guard)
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
        let (sqlite, _guard) = open_in_memory_risk_sqlite().await;
        let now_ms = current_time_ms();
        let legacy_dev_key = risk_subject_key("u_99", "device", "dev-legacy-1").unwrap();
        let node_dev_key = risk_subject_key("user:u_99", "device", "dev-node-1").unwrap();

        sqlite
            .write(move |conn| {
                conn.execute(
                    "INSERT INTO settings (key, value) VALUES ('risk_audit_policy', ?1)",
                    rusqlite::params![r#"{"ban_steps":[30,0]}"#],
                )
                .map_err(|e| StoreError::Database(e.to_string()))?;
                conn.execute(
                    "INSERT INTO refusal_device_blocks (
                        device_id, first_seen_at, last_seen_at, hit_count, reason, subject_kind, violations, expires_at
                     ) VALUES (?1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 0, 'jev:abuse', 'device', 3, NULL)",
                    rusqlite::params![legacy_dev_key],
                )
                .map_err(|e| StoreError::Database(e.to_string()))?;
                conn.execute(
                    "INSERT INTO refusal_device_blocks (
                        device_id, first_seen_at, last_seen_at, hit_count, reason, subject_kind, violations, expires_at
                     ) VALUES (?1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 0, 'jev:nsfw', 'device', 3, NULL)",
                    rusqlite::params![node_dev_key],
                )
                .map_err(|e| StoreError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .unwrap();

        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let store = RiskSnapshotStore::new(
            StoreDatabase::Sqlite(Arc::clone(&sqlite)),
            cache,
            RiskStoreConfig::default(),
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
        // and also writes a permanent tenant-scoped session block.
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

        // Follow-up temporary `record_session_ban` must NOT downgrade the permanent session block in memory!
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
        assert_eq!(after_temp.expires_at_ms, None);
        assert_eq!(after_temp.reason, "upstream:usage_policy");

        // Even after the 30m device cooldown expires (or from another device), the poisoned session stays permanently blocked for tenant-a...
        let sess_after_expiry = store
            .lookup_ban_in_memory(&p_a, now_ms + 31 * 60_000)
            .expect(
                "poisoned session must stay permanently blocked after 30m device strike expires",
            );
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
    }
}
