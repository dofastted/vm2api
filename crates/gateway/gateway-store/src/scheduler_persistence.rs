//! Native Rust scheduler persistence & metadata snapshot store (1.4 closure).
//!
//! Aligned 1:1 with `src/lib/scheduler/scheduler-runtime.mjs` (`persistDrainBatchToPg` /
//! `#persistDrainBatch` / `saveResetWatermarks*`), `src/lib/db/repos/scheduler-pools-repo.mjs`,
//! `src/lib/db/repos/settings-repo.mjs`, and `src/lib/db/repos/cluster-nodes-repo.mjs`:
//! - PostgreSQL 18 (`UNNEST` inside a transaction).
//! - Persists `scheduler_seat_bindings` (17 cols), `scheduler_node_penalties` (7 cols), and
//!   `settings['scheduler_sticky_reset_watermarks']` (7d TTL, max 4096 entries).
//! - Reads `settings['model_price_overrides']` & `settings['price_catalog_modelsdev']` for
//!   3-layer `PriceCatalog` hot-reload, and `cluster_node_direct_links` for `ClusterDirectDialer`.

use crate::auth::{current_time_ms, ms_to_iso};
use crate::db::StoreDatabase;
use crate::error::StoreError;
use crate::models::PLATFORM_OWNER_SENTINEL;
use crate::runtime_view::persist_api_endpoint_key_cooldown;
use crate::traits::FleetSnapshotStore;
use compact_str::CompactString;
use scheduler_proto::{
    BackendNodeConfig, ClientSystemPolicy, ConfigSnapshot, CredentialHealthMode,
    CredentialHealthPolicy, DailySessionCreationDto, DrainResponse, GlobalPromptPolicy,
    IntraTierStrategy, JevProfile, MainPoolKind, MemberRole, ModelFamily, NodeCapacityConfig,
    NodePenaltyDto, NodeType, PersistedCredentialHealthDto, PoolConfig, PoolId, PoolMemberConfig,
    PoolRole, PromptMaskMode, Provider, ProviderScope, SessionOverflowPolicy, StickyBindingDto,
    StickyResetWatermarkDto, StickyScopeKind, SystemPromptMode, WeightTierMode,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

pub const PERMANENT_PENALTY_THRESHOLD_MS: u64 = 8_000_000_000_000_000;
pub const RESET_WATERMARKS_SETTING_KEY: &str = "scheduler_sticky_reset_watermarks";
pub const RESET_WATERMARKS_TTL_MS: u64 = 7 * 24 * 60 * 60 * 1000;
pub const RESET_WATERMARKS_MAX_ENTRIES: usize = 4_096;
pub const SETTINGS_KEY_PRICE_OVERRIDES: &str = "model_price_overrides";
pub const SETTINGS_KEY_MODELS_DEV: &str = "price_catalog_modelsdev";

/// Keep the final operation for each resolved business key. For older
/// senders the two arrays retain their historical upserts-then-deletes order.
/// Non-Codex keys keep the two SQL phases independent for compatibility.
async fn coalesce_deltas<U, D, K: Eq + std::hash::Hash + Serialize>(
    tx: &deadpool_postgres::Transaction<'_>,
    epoch: i64,
    upserts: &mut Vec<U>,
    deletes: &mut Vec<D>,
    revisions: &[u64],
    upsert_key: impl FnMut(&mut U) -> Option<DeltaKey<K>>,
    delete_key: impl FnMut(&mut D) -> Option<DeltaKey<K>>,
) -> Result<usize, StoreError> {
    let len = upserts.len() + deletes.len();
    if !revisions.is_empty() && revisions.len() != len {
        return Err(StoreError::Database("inconsistent drain revisions".into()));
    }
    let mut latest = HashMap::with_capacity(len);
    let mut rejected = 0;
    let keys = upserts
        .iter_mut()
        .map(upsert_key)
        .chain(deletes.iter_mut().map(delete_key));
    for (index, key) in keys.enumerate() {
        let Some(key) = key else {
            rejected += 1;
            continue;
        };
        let order = (revisions.get(index).copied(), index);
        let held = latest.entry(key).or_insert(order);
        *held = order.max(*held);
    }
    let mut keep = vec![false; len];
    let mut ids = Vec::new();
    let mut scopes = Vec::new();
    let mut versions = Vec::new();
    let mut operations = Vec::new();
    let mut indices = Vec::new();
    for (key, (rev, index)) in latest {
        if key.node_type != "codex_vm" {
            keep[index] = true;
            continue;
        }
        ids.push(key.id);
        scopes.push(serde_json::to_string(&key.scope)?);
        versions.push(key.version.map(|v| v.to_string()));
        operations.push(
            i64::try_from(rev.unwrap_or(0))
                .map_err(|_| StoreError::Database("invalid Codex drain revision".into()))?,
        );
        indices.push(index);
    }
    if !ids.is_empty() {
        // The scope tuple is a string for P and a three-element array for H.
        // Revision zero is the old wire format. It can only follow another
        // unsequenced writer, never a sequenced write or tombstone.
        let rows = tx.query(
            "WITH incoming AS (
                SELECT * FROM unnest($1::text[], $2::text[], $3::text[], $4::bigint[])
                  WITH ORDINALITY AS d(vm_id,scope_key,version,rev,ord)
             ), advanced AS (
                INSERT INTO codex_drain_order AS held(vm_id,scope_key,grant_version,writer_epoch,operation_rev)
                SELECT vm_id,scope_key,version::numeric,$5,rev FROM incoming
                ON CONFLICT (vm_id,scope_key) DO UPDATE SET
                    grant_version=excluded.grant_version,writer_epoch=excluded.writer_epoch,
                    operation_rev=excluded.operation_rev
                WHERE held.grant_version IS DISTINCT FROM excluded.grant_version
                   OR (excluded.operation_rev=0 AND held.operation_rev=0)
                   OR (excluded.operation_rev>0 AND (held.writer_epoch,held.operation_rev)
                       < (excluded.writer_epoch,excluded.operation_rev))
                RETURNING vm_id,scope_key
             ) SELECT ord FROM incoming JOIN advanced USING(vm_id,scope_key)",
            &[&ids, &scopes, &versions, &operations, &epoch],
        ).await.map_err(|e| StoreError::Database(e.to_string()))?;
        rejected += indices.len() - rows.len();
        for row in rows {
            keep[indices[row.get::<_, i64>(0) as usize - 1]] = true;
        }
    }
    let mut keep = keep.into_iter();
    upserts.retain(|_| keep.next() == Some(true));
    deletes.retain(|_| keep.next() == Some(true));
    Ok(rejected)
}

#[derive(PartialEq, Eq, Hash)]
struct DeltaKey<K> {
    node_type: String,
    id: String,
    scope: K,
    version: Option<u64>,
    delete_phase: bool,
}

impl<K> DeltaKey<K> {
    fn new(
        nt: &str,
        id: &str,
        scope: K,
        grant: &scheduler_proto::CodexGrant,
        delete: bool,
    ) -> Self {
        Self {
            node_type: nt.to_owned(),
            id: id.to_owned(),
            scope,
            version: if nt == "codex_vm" {
                grant.version
            } else {
                None
            },
            delete_phase: delete && nt != "codex_vm",
        }
    }
}

/// Raw row loaded from `cluster_node_direct_links`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ClusterDirectLinkDbRow {
    pub node_id: String,
    pub address: String,
    pub port: u16,
    pub raw_token: String,
    pub cert_sha256: Option<String>,
}

/// Result of resolving an explicit `proxies.id` in PG18.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProxyIdLookup {
    /// Active, non-dead proxy with a normalized upstream URL.
    Url(String),
    /// Explicitly configured local direct egress (`px-local*` / `protocol='local'` / `host='local'`).
    LocalDirect,
    /// Missing, deleted, disabled, marked `dead`, or missing usable connection fields.
    Unavailable,
}

/// Terminal dispositions for one committed drain. Rejections retire stale
/// grants and stale seat turns. Duplicates and unmatched deletes are no-ops.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrainOutcome {
    pub written: usize,
    pub rejected: usize,
    /// Seat conflicts must retain their ring markers. Quota coalescing is terminal.
    pub rejected_seats: usize,
    pub no_op: usize,
}

/// Dual-engine persistence layer for scheduler sticky bindings, node penalties,
/// reset watermarks, pricing settings, and cluster direct-link targets.
pub struct SchedulerPersistenceStore {
    db: StoreDatabase,
    writer_epoch: tokio::sync::Mutex<Option<i64>>,
    retired: AtomicBool,
    codex_epoch: AtomicI64,
}

impl SchedulerPersistenceStore {
    pub fn new(db: StoreDatabase) -> Self {
        Self {
            db,
            writer_epoch: tokio::sync::Mutex::new(None),
            retired: AtomicBool::new(false),
            codex_epoch: AtomicI64::new(0),
        }
    }

    // A store belongs to one gateway writer. Reserve its epoch before accepting
    // traffic so a deferred first drain cannot outrank the next leader.
    pub async fn prepare_codex_writer(&self) -> Result<(), StoreError> {
        let StoreDatabase::Postgres(pool) = &self.db;
        let client = pool
            .get()
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        self.writer_epoch(&client).await.map(|_| ())
    }

    async fn writer_epoch(
        &self,
        client: &impl deadpool_postgres::GenericClient,
    ) -> Result<i64, StoreError> {
        let epoch = self.codex_epoch.load(Ordering::Acquire);
        if epoch != 0 {
            return Ok(epoch);
        }
        let next = client
            .query_one(
                "SELECT nextval(pg_get_serial_sequence('codex_drain_order','writer_epoch'))",
                &[],
            )
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?
            .try_get(0)
            .map_err(|e| StoreError::Database(e.to_string()))?;
        match self
            .codex_epoch
            .compare_exchange(0, next, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => Ok(next),
            Err(current) => Ok(current),
        }
    }

    pub fn db(&self) -> &StoreDatabase {
        &self.db
    }

    /// Called by the elected leader under the handover lock, before hydration.
    /// Advancing the floor waits for accepted writes and fences even a leader
    /// that has yet to produce its first batch. Standby reads never call this.
    pub async fn begin_seat_writer_term(&self) -> Result<(), StoreError> {
        let mut client = self
            .db
            .pool()
            .get()
            .await
            .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
        // A failed hydration may have released the flock. Every new election
        // must acquire a fresh epoch, even if this standby tried once before.
        let mut writer = self.writer_epoch.lock().await;
        let tx = client
            .transaction()
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        let epoch: i64 = tx.query_one(
            "UPDATE scheduler_seat_writer_floor SET writer_epoch = nextval('scheduler_seat_writer_epoch')
             WHERE singleton RETURNING writer_epoch", &[]
        ).await.map_err(|e| StoreError::Database(e.to_string()))?.get(0);
        // A separate statement sees the revisions of writers we just waited for.
        tx.execute(
            "DELETE FROM scheduler_seat_revisions WHERE writer_epoch < $1",
            &[&epoch],
        )
        .await
        .map_err(|e| StoreError::Database(e.to_string()))?;
        tx.commit()
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        *writer = Some(epoch);
        Ok(())
    }

    pub fn retire_seat_writer(&self) {
        self.retired.store(true, Ordering::Release);
    }

    pub async fn load_retired_sessions(
        &self,
        now_ms: u64,
    ) -> Result<Vec<(scheduler_proto::ScopedSessionKey, u64)>, StoreError> {
        let client = self
            .db
            .pool()
            .get()
            .await
            .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
        let rows = match client
            .query(
                "SELECT pool_id, model_family, identity_id, api_key_id, f.generation
                 FROM scheduler_seat_generations f
                 LEFT JOIN scheduler_seat_bindings b USING (scope_kind,pool_id,model_family,identity_id,api_key_id)
                 WHERE f.retired OR b.generation IS NULL OR b.generation < f.generation
                 UNION ALL
                 SELECT pool_id, model_family, identity_id, api_key_id, GREATEST(generation, 1)
                 FROM scheduler_seat_bindings
                 WHERE scope_kind='session' AND api_key_id<>'' AND expires_at_ms <= $1",
                &[&(now_ms as i64)],
            )
            .await
        {
            Ok(rows) => rows,
            Err(e) if is_pg_missing_table(&e) => {
                // Quota-only and pre-050 stores have no scoped seats. A partial
                // seat migration, however, cannot safely restore bindings.
                let legacy: bool = client
                    .query_one(
                        "SELECT to_regclass('scheduler_seat_bindings') IS NULL
                            AND to_regclass('scheduler_seat_generations') IS NULL",
                        &[],
                    )
                    .await
                    .map_err(|e| StoreError::Database(e.to_string()))?
                    .get(0);
                if legacy {
                    return Ok(Vec::new());
                }
                return Err(StoreError::Database(
                    "incomplete scheduler seat generation schema".into(),
                ));
            }
            Err(e) => return Err(StoreError::Database(e.to_string())),
        };
        rows.into_iter()
            .map(|row| {
                let family = parse_model_family(row.get(1)).ok_or_else(|| {
                    StoreError::Database("invalid retired session model family".into())
                })?;
                let key = scheduler_proto::ScopedSessionKey::for_api_key(
                    row.get::<_, &str>(0),
                    family,
                    row.get(3),
                    row.get::<_, &str>(2),
                );
                Ok((key, row.get::<_, i64>(4) as u64))
            })
            .collect()
    }

    pub async fn load_admission_state(
        &self,
        now_ms: u64,
    ) -> Result<Vec<scheduler_proto::AdmissionDelta>, StoreError> {
        let client = self
            .db
            .pool()
            .get()
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        let rows = match client
            .query(
                "SELECT payload::text FROM scheduler_admission_state WHERE expires_at_ms > $1",
                &[&(now_ms as i64)],
            )
            .await
        {
            Ok(rows) => rows,
            // Existing deployments can still reconstruct scoped sticky links.
            Err(e) if is_pg_missing_table(&e) => return Ok(Vec::new()),
            Err(e) => return Err(StoreError::Database(e.to_string())),
        };
        rows.iter()
            .map(|row| {
                serde_json::from_str(row.get(0))
                    .map_err(|_| StoreError::Database("invalid scheduler admission record".into()))
            })
            .collect()
    }

    /// Load all unexpired `scheduler_seat_bindings` rows (gracefully empty if table is absent).
    pub async fn load_active_sticky_bindings(
        &self,
        now_ms: u64,
    ) -> Result<Vec<StickyBindingDto>, StoreError> {
        let now_i64 = now_ms as i64;
        match &self.db {
            StoreDatabase::Postgres(pool) => {
                let client = pool
                    .get()
                    .await
                    .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
                let rows = match client
                    .query(
                        "SELECT scope_kind, pool_id, model_family, identity_id, node_type, node_id,
                                machine_id, stood_in, bound_at_ms, last_seen_ms, expires_at_ms, hits, generation, is_primary, idle_since_ms, api_key_id, stand_in_node, held_until_ms, raw_session_id, root_session_id
                         FROM scheduler_binding_hints
                         WHERE expires_at_ms > $1
                         ORDER BY scope_kind, pool_id, model_family, identity_id",
                        &[&now_i64],
                    )
                    .await
                {
                    Ok(rows) => rows,
                    Err(e) if is_pg_missing_table(&e) => return Ok(Vec::new()),
                    Err(e) => return Err(StoreError::Database(e.to_string())),
                };
                let mut out = Vec::with_capacity(rows.len());
                for r in rows {
                    let scope_kind: String = r.get(0);
                    let pool_id: String = r.get(1);
                    let model_family: String = r.get(2);
                    let identity_id: String = r.get(3);
                    let node_type: String = r.get(4);
                    let node_id: String = r.get(5);
                    let machine_id: Option<String> = r.get(6);
                    let stood_in: i32 = r.try_get::<_, i32>(7).unwrap_or(0);
                    let bound_at_ms: i64 = r.get(8);
                    let last_seen_ms: i64 = r.get(9);
                    let expires_at_ms: i64 = r.get(10);
                    let hits: i64 = r.get(11);
                    let generation: i64 = r.get(12);
                    if let Some(dto) = decode_sticky_row(
                        &scope_kind,
                        &pool_id,
                        &model_family,
                        &identity_id,
                        &node_type,
                        &node_id,
                        machine_id,
                        stood_in != 0,
                        bound_at_ms,
                        last_seen_ms,
                        expires_at_ms,
                        hits,
                        generation,
                        r.get(13),
                        r.get(14),
                        r.get(15),
                        r.get(16),
                        r.get(17),
                        r.get(18),
                        r.get(19),
                    ) {
                        out.push(dto);
                    }
                }
                Ok(out)
            }
        }
    }

    /// Only the revision row proves a committed binding while vm.json still
    /// has a slot fallback. A penalty alone could belong to a retired account.
    pub async fn load_codex_bindings(
        &self,
        ids: &[String],
    ) -> Result<Vec<(String, scheduler_proto::CodexGrant)>, StoreError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let StoreDatabase::Postgres(pool) = &self.db;
        let client = pool
            .get()
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        let rows = client
            .query(
                "SELECT vm_id,grant_account,grant_version::text FROM codex_slot_revision
             WHERE vm_id=ANY($1) AND grant_version IS NOT NULL AND grant_account IS NOT NULL",
                &[&ids],
            )
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        rows.into_iter()
            .map(|row| {
                let version = row
                    .get::<_, &str>(2)
                    .parse()
                    .map_err(|_| StoreError::Database("invalid Codex revision version".into()))?;
                Ok((
                    row.get(0),
                    scheduler_proto::CodexGrant {
                        account_key: row.get::<_, String>(1).into(),
                        version: Some(version),
                    },
                ))
            })
            .collect()
    }

    /// Bootstrap and promotion both run this fence before loading health. Include
    /// health-only slots: a pre-048 revocation may be their only admission guard.
    pub async fn load_penalties_for_topology(
        &self,
        now_ms: u64,
        grant_for: impl Fn(&str) -> Option<scheduler_proto::CodexGrant>,
    ) -> Result<Vec<NodePenaltyDto>, StoreError> {
        let rows = self.load_active_node_penalties(now_ms).await?;
        let mut legacy = BTreeMap::new();
        for p in &rows {
            if p.node_type == NodeType::CodexVm
                && let Some(grant) = grant_for(&p.node_key)
                && !grant.is_empty()
                && (p.codex_grant.account_key.is_empty() || grant.completes(&p.codex_grant))
            {
                legacy.insert(p.node_id.to_string(), grant);
            }
        }
        let StoreDatabase::Postgres(pool) = &self.db;
        let mut client = pool
            .get()
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        let db_error = |e: tokio_postgres::Error| StoreError::Database(e.to_string());
        let health = match client.query("SELECT DISTINCT node_id,codex_grant FROM scheduler_credential_health_states
            WHERE node_type='codex_vm' AND (codex_grant IS NULL OR codex_grant::jsonb->>'account_key' IN ('','codex_vm:' || node_id))
            AND NOT (axis='capacity' AND until_ms <= $1)", &[&(now_ms as i64)]).await {
            Ok(rows) => rows,
            Err(e) if is_pg_missing_table(&e) => Vec::new(),
            Err(e) => return Err(db_error(e)),
        };
        for row in &health {
            let id: String = row.get(0);
            let previous = row
                .get::<_, Option<String>>(1)
                .map(|s| serde_json::from_str(&s))
                .transpose()
                .map_err(|_| StoreError::Database("invalid Codex health grant".into()))?;
            if let Some(grant) = grant_for(&format!("codex_vm:{id}")).filter(|g| !g.is_empty())
                && previous
                    .as_ref()
                    .is_none_or(|old: &scheduler_proto::CodexGrant| {
                        old.account_key.is_empty() || grant.completes(old)
                    })
            {
                legacy.insert(id, grant);
            }
        }
        if legacy.is_empty() {
            return Ok(rows);
        }
        for (id, grant) in legacy {
            let tx = client.transaction().await.map_err(db_error)?;
            if crate::codex_grant::claim_codex_grant(&tx, &id, &grant)
                .await
                .map_err(db_error)?
            {
                // The revision may predate this legacy row (rolling upgrade).
                crate::codex_grant::adopt_legacy_state(
                    &tx,
                    &id,
                    &serde_json::json!(grant.for_slot(&id)).to_string(),
                )
                .await
                .map_err(db_error)?;
            }
            tx.commit().await.map_err(db_error)?;
        }
        drop(client);
        self.load_active_node_penalties(now_ms).await
    }

    /// Load all active `scheduler_node_penalties` rows (gracefully empty if table is absent).
    pub async fn load_active_node_penalties(
        &self,
        now_ms: u64,
    ) -> Result<Vec<NodePenaltyDto>, StoreError> {
        let now_i64 = now_ms as i64;
        match &self.db {
            StoreDatabase::Postgres(pool) => {
                let client = pool
                    .get()
                    .await
                    .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
                let rows = match client
                    .query(crate::codex_grant::ACTIVE_PENALTIES, &[&now_i64])
                    .await
                {
                    Ok(rows) => rows,
                    Err(e) if is_pg_missing_table(&e) => return Ok(Vec::new()),
                    Err(e) => return Err(StoreError::Database(e.to_string())),
                };
                let mut out = Vec::with_capacity(rows.len());
                for r in rows {
                    let nt: String = r.get(0);
                    let nid: String = r.get(1);
                    let scope: String = r.get(2);
                    let reason: String = r.get(3);
                    let until: i64 = r.get(4);
                    let step: i32 = r.try_get::<_, i32>(5).unwrap_or(0);
                    if let Some(mut dto) =
                        decode_penalty_row(&nt, &nid, &scope, &reason, until, step as i64, now_ms)
                    {
                        if let Some(raw) = r.get::<_, Option<String>>(6) {
                            dto.codex_grant = serde_json::from_str(&raw).map_err(|_| {
                                StoreError::Database("invalid Codex penalty grant".into())
                            })?;
                        }
                        out.push(dto);
                    }
                }
                Ok(out)
            }
        }
    }

    /// Load active sticky reset watermarks from `settings['scheduler_sticky_reset_watermarks']`.
    pub async fn load_reset_watermarks(
        &self,
        now_ms: u64,
    ) -> Result<Vec<StickyResetWatermarkDto>, StoreError> {
        let raw = self.load_setting_json(RESET_WATERMARKS_SETTING_KEY).await?;
        Ok(parse_and_filter_watermarks(raw.as_ref(), now_ms))
    }

    /// Persist `api_endpoint_keys.cooldown_until` (`None` clears cooldown).
    pub async fn set_api_endpoint_key_cooldown(
        &self,
        key_id: &str,
        cooldown_until_ms: Option<u64>,
    ) -> Result<bool, StoreError> {
        persist_api_endpoint_key_cooldown(&self.db, key_id, cooldown_until_ms).await
    }

    /// Load recent `vm_daily_session_creations` rows (`created_at >= since_ms`) for cross-day
    /// session continuation across restarts.
    pub async fn load_daily_session_creations(
        &self,
        since_ms: u64,
    ) -> Result<Vec<DailySessionCreationDto>, StoreError> {
        let since_i64 = since_ms as i64;
        match &self.db {
            StoreDatabase::Postgres(pool) => {
                let client = pool
                    .get()
                    .await
                    .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
                let rows = match client
                    .query(
                        "SELECT platform, account_key, day_key, session_id, vm_id, created_at
                         FROM vm_daily_session_creations
                         WHERE created_at >= $1
                         ORDER BY created_at ASC, platform ASC, account_key ASC, day_key ASC, session_id ASC",
                        &[&since_i64],
                    )
                    .await
                {
                    Ok(rows) => rows,
                    Err(e) if is_pg_missing_table(&e) => return Ok(Vec::new()),
                    Err(e) => return Err(StoreError::Database(e.to_string())),
                };
                let mut out = Vec::with_capacity(rows.len());
                for r in rows {
                    let platform: String = r.get(0);
                    let account_key: String = r.get(1);
                    let day_key: String = r.get(2);
                    let session_id: String = r.get(3);
                    let vm_id: String = r.get(4);
                    let created_at: i64 = r.get(5);
                    out.push(DailySessionCreationDto {
                        platform: CompactString::from(platform),
                        account_key: CompactString::from(account_key),
                        day_key: CompactString::from(day_key),
                        session_id: CompactString::from(session_id),
                        vm_id: CompactString::from(vm_id),
                        created_at_ms: created_at.max(0) as u64,
                    });
                }
                Ok(out)
            }
        }
    }

    /// Delete stale `vm_daily_session_creations` rows with `created_at < before_ms`.
    pub async fn prune_daily_session_creations(&self, before_ms: u64) -> Result<usize, StoreError> {
        let before_i64 = before_ms as i64;
        match &self.db {
            StoreDatabase::Postgres(pool) => {
                let client = pool
                    .get()
                    .await
                    .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
                let deleted = match client
                    .execute(
                        "DELETE FROM vm_daily_session_creations WHERE created_at < $1",
                        &[&before_i64],
                    )
                    .await
                {
                    Ok(n) => n,
                    Err(e) if is_pg_missing_table(&e) => return Ok(0),
                    Err(e) => return Err(StoreError::Database(e.to_string())),
                };
                Ok(deleted as usize)
            }
        }
    }

    /// Load persisted long-lived credential health states (gracefully empty if table is absent).
    pub async fn load_credential_health_states(
        &self,
        now_ms: u64,
    ) -> Result<Vec<PersistedCredentialHealthDto>, StoreError> {
        let now_i64 = now_ms as i64;
        match &self.db {
            StoreDatabase::Postgres(pool) => {
                let client = pool
                    .get()
                    .await
                    .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
                let has_table = client
                    .query_one(
                        "SELECT to_regclass('scheduler_credential_health_states') IS NOT NULL",
                        &[],
                    )
                    .await
                    .map(|r| r.get::<_, bool>(0))
                    .unwrap_or(false);
                if !has_table {
                    return Ok(Vec::new());
                }
                let rows = match client
                    .query(
                        "SELECT node_type, node_id, axis, scope_kind, scope_id, channel, code,
                                source, observed_at_ms, until_ms, confirm_deadline_ms, history_json, codex_grant
                         FROM scheduler_credential_health_states
                         WHERE NOT (axis = 'capacity' AND until_ms <= $1)
                         ORDER BY node_type ASC, node_id ASC, axis ASC, scope_kind ASC, scope_id ASC",
                        &[&now_i64],
                    )
                    .await
                {
                    Ok(rows) => rows,
                    Err(e) if is_pg_missing_table(&e) => return Ok(Vec::new()),
                    Err(e) => return Err(StoreError::Database(e.to_string())),
                };
                let mut out = Vec::with_capacity(rows.len());
                for r in rows {
                    let nt_raw: String = r.get(0);
                    let Some(node_type) = parse_node_type(&nt_raw) else {
                        continue;
                    };
                    let node_id: String = r.get(1);
                    let axis: String = r.get(2);
                    let scope_kind: String = r.get(3);
                    let scope_id: String = r.get(4);
                    let channel: String = r.get(5);
                    let code: String = r.get(6);
                    let source: String = r.get(7);
                    let observed_at_ms: i64 = r.get(8);
                    let until_ms: i64 = r.get(9);
                    let confirm_deadline_ms: i64 = r.get(10);
                    let history_json: String = r.get(11);
                    let obs_u64 = observed_at_ms.max(0) as u64;
                    out.push(PersistedCredentialHealthDto {
                        codex_grant: r
                            .get::<_, Option<String>>(12)
                            .as_deref()
                            .map(serde_json::from_str)
                            .transpose()
                            .map_err(|_| StoreError::Database("invalid Codex health grant".into()))?
                            .unwrap_or_default(),
                        node_key: CompactString::from(format!("{nt_raw}:{node_id}")),
                        node_type,
                        node_id: CompactString::from(node_id),
                        channel: CompactString::from(channel),
                        axis: CompactString::from(axis),
                        scope_kind: CompactString::from(scope_kind),
                        scope_id: CompactString::from(scope_id),
                        code: CompactString::from(code),
                        source: CompactString::from(source),
                        observed_at_ms: obs_u64,
                        until_ms: until_ms.max(0) as u64,
                        confirm_deadline_ms: confirm_deadline_ms.max(0) as u64,
                        history_json,
                        updated_at_ms: obs_u64,
                    });
                }
                Ok(out)
            }
        }
    }

    /// Persist a `DrainResponse` batch (`sticky_upserts`, `sticky_deletes`, `admission`, `penalty_upserts`,
    /// `penalty_deletes`, `sticky_reset_watermarks`, `daily_session_creations`,
    /// `credential_health_upserts`, `credential_health_deletes`) atomically to PostgreSQL 18.
    pub async fn persist_drain_batch(&self, batch: &DrainResponse) -> Result<usize, StoreError> {
        Ok(self.persist_drain_outcome(batch).await?.written)
    }

    pub async fn persist_drain_outcome(
        &self,
        batch: &DrainResponse,
    ) -> Result<DrainOutcome, StoreError> {
        self.persist_drain_outcome_at(batch, current_time_ms())
            .await
    }

    /// Expiry, cooldowns and reset windows must use the same clock as the
    /// engine publishing the batch and its subsequent hydration.
    pub async fn persist_drain_outcome_at(
        &self,
        batch: &DrainResponse,
        now_ms: u64,
    ) -> Result<DrainOutcome, StoreError> {
        let total = batch.sticky_upserts.len()
            + batch.admission.len()
            + batch.sticky_deletes.len()
            + batch.penalty_upserts.len()
            + batch.penalty_deletes.len()
            + batch.sticky_reset_watermarks.len()
            + batch.daily_session_creations.len()
            + batch.credential_health_upserts.len()
            + batch.credential_health_deletes.len();
        if total == 0 {
            return Ok(DrainOutcome::default());
        }

        let mut written = 0_u64;
        let mut rejected = 0;

        // Deduplicate before UNNEST (SQLSTATE 21000) using the same order as the ring.
        let mut sticky_map: HashMap<
            (StickyScopeKind, String, ModelFamily, String, String),
            StickyBindingDto,
        > = HashMap::with_capacity(batch.sticky_upserts.len());
        for s in &batch.sticky_upserts {
            let key = (
                s.scope_kind,
                s.pool_id.to_string(),
                s.model_family,
                s.identity_id.to_string(),
                s.api_key_id.to_string(),
            );
            if !sticky_map
                .get(&key)
                .is_some_and(|old| s.is_older_seat_than(old))
            {
                sticky_map.insert(key, s.clone());
            }
        }
        let mut sticky_upserts: Vec<StickyBindingDto> = sticky_map.into_values().collect();
        let mut sticky_deletes = batch.sticky_deletes.clone();
        let mut admission: Vec<_> = batch.admission.iter().collect();

        let mut penalty_upserts = batch.penalty_upserts.clone();
        for p in &mut penalty_upserts {
            if p.model_scope.trim().is_empty() {
                p.model_scope = "*".into();
            }
        }
        let mut penalty_deletes: Vec<_> = batch
            .penalty_deletes
            .iter()
            .filter_map(|d| {
                let (nt, nid) = parse_node_key(d.node_key.as_str())?;
                let scope = if d.model_scope.trim().is_empty() {
                    "*".to_owned()
                } else {
                    d.model_scope.to_string()
                };
                Some((
                    nt.to_owned(),
                    nid.to_owned(),
                    scope,
                    d.codex_grant.clone().for_slot(nid),
                ))
            })
            .collect();

        let watermarks = batch.sticky_reset_watermarks.clone();
        let mut daily_map: HashMap<(String, String, String, String), DailySessionCreationDto> =
            HashMap::with_capacity(batch.daily_session_creations.len());
        for d in &batch.daily_session_creations {
            daily_map
                .entry((
                    d.platform.to_string(),
                    d.account_key.to_string(),
                    d.day_key.to_string(),
                    d.session_id.to_string(),
                ))
                .or_insert_with(|| d.clone());
        }
        let daily_creations: Vec<DailySessionCreationDto> = daily_map.into_values().collect();
        let mut health_upserts = batch.credential_health_upserts.clone();
        let mut health_deletes = batch.credential_health_deletes.clone();
        let now_iso = ms_to_iso(now_ms);

        match &self.db {
            StoreDatabase::Postgres(pool) => {
                let mut client = pool
                    .get()
                    .await
                    .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
                let tx = client
                    .transaction()
                    .await
                    .map_err(|e| StoreError::Database(e.to_string()))?;

                // A ring assigns batch IDs under its drain lock, before any concurrent SQL.
                // Gateways already hold a term. Standalone store users without a
                // role coordinator can still open their first term on demand.
                if let Some(id) = batch.batch_id.filter(|_| {
                    !sticky_upserts.is_empty()
                        || !sticky_deletes.is_empty()
                        || !admission.is_empty()
                }) {
                    let mut writer = self.writer_epoch.lock().await;
                    let epoch = match *writer {
                        Some(epoch) => epoch,
                        None if self.retired.load(Ordering::Acquire) => {
                            return Err(StoreError::Database(
                                "scheduler seat writer retired".into(),
                            ));
                        }
                        None => {
                            let epoch = tx
                                .query_one("SELECT nextval('scheduler_seat_writer_epoch')", &[])
                                .await
                                .map_err(|e| StoreError::Database(e.to_string()))?
                                .get(0);
                            *writer = Some(epoch);
                            epoch
                        }
                    };
                    drop(writer);
                    let keys: Vec<_> = sticky_upserts
                        .iter()
                        .map(|s| {
                            serde_json::json!([
                                s.scope_kind,
                                s.pool_id,
                                s.model_family,
                                s.identity_id,
                                s.api_key_id
                            ])
                        })
                        .chain(sticky_deletes.iter().map(|d| {
                            serde_json::json!([
                                d.scope_kind,
                                d.pool_id,
                                d.model_family,
                                d.identity_id,
                                d.api_key_id
                            ])
                        }))
                        .chain(
                            admission
                                .iter()
                                .map(|a| serde_json::json!(["admission", a.key])),
                        )
                        .collect();
                    // A delete fences even an absent binding. For upserts only lock the
                    // revision here (batch zero precedes all ring batches). Advance it
                    // from RETURNING below, so a rejected turn cannot fence a valid one.
                    let accepted = tx.query(
                        "WITH input AS (SELECT * FROM jsonb_array_elements($1::text::jsonb) WITH ORDINALITY),
                         accepted AS (
                         INSERT INTO scheduler_seat_revisions AS r (binding_key,writer_epoch,batch_id)
                         SELECT value,$2::bigint,CASE WHEN max(ordinality) > $4::bigint THEN $3::bigint ELSE 0 END
                         FROM input GROUP BY value ORDER BY value
                         ON CONFLICT (binding_key) DO UPDATE SET writer_epoch=$2,
                            batch_id=CASE WHEN EXCLUDED.batch_id=0 THEN r.batch_id ELSE EXCLUDED.batch_id END
                         WHERE (r.writer_epoch,r.batch_id) < ($2,$3)
                         RETURNING binding_key)
                         SELECT ordinality FROM input JOIN accepted ON binding_key=value",
                        &[&Value::Array(keys).to_string(),&epoch,&(id as i64),&(sticky_upserts.len() as i64)]
                    ).await.map_err(|e| StoreError::Database(e.to_string()))?;
                    let accepted: HashSet<i64> = accepted.iter().map(|row| row.get(0)).collect();
                    let mut index = 0;
                    let mut keep = || {
                        index += 1;
                        accepted.contains(&index)
                    };
                    sticky_upserts.retain(|_| keep());
                    sticky_deletes.retain(|_| keep());
                    admission.retain(|_| keep());
                }

                if !admission.is_empty() {
                    let payload = serde_json::to_string(&admission).map_err(|_| {
                        StoreError::Database("cannot encode scheduler admission records".into())
                    })?;
                    // Keep a suppression marker until the last superseded alias
                    // expires, even if the winner has a shorter configured TTL.
                    written += tx.execute(
                        "INSERT INTO scheduler_admission_state AS s(lookup_key,payload,expires_at_ms)
                         SELECT value->'key', value, (value->>'expires_at_ms')::bigint
                         FROM jsonb_array_elements($1::text::jsonb) ORDER BY value->'key'
                         ON CONFLICT(lookup_key) DO UPDATE SET payload=EXCLUDED.payload,
                         expires_at_ms=CASE WHEN EXCLUDED.lookup_key ? 'session'
                            THEN GREATEST(s.expires_at_ms,EXCLUDED.expires_at_ms)
                            ELSE EXCLUDED.expires_at_ms END",
                        &[&payload],
                    ).await.map_err(|e| StoreError::Database(e.to_string()))?;
                    tx.execute(
                        "DELETE FROM scheduler_admission_state WHERE expires_at_ms <= $1",
                        &[&(now_ms as i64)],
                    )
                    .await
                    .map_err(|e| StoreError::Database(e.to_string()))?;
                }

                if !sticky_upserts.is_empty() {
                    let scope_kinds: Vec<String> = sticky_upserts
                        .iter()
                        .map(|s| sticky_scope_str(s.scope_kind).to_owned())
                        .collect();
                    let pool_ids: Vec<String> = sticky_upserts
                        .iter()
                        .map(|s| s.pool_id.to_string())
                        .collect();
                    let model_families: Vec<String> = sticky_upserts
                        .iter()
                        .map(|s| s.model_family.as_str().to_owned())
                        .collect();
                    let identity_ids: Vec<String> = sticky_upserts
                        .iter()
                        .map(|s| s.identity_id.to_string())
                        .collect();
                    let node_types: Vec<String> = sticky_upserts
                        .iter()
                        .map(|s| s.node_type.as_str().to_owned())
                        .collect();
                    let node_ids: Vec<String> = sticky_upserts
                        .iter()
                        .map(|s| s.node_id.to_string())
                        .collect();
                    let machine_ids: Vec<Option<String>> = sticky_upserts
                        .iter()
                        .map(|s| s.machine_id.as_ref().map(|m| m.to_string()))
                        .collect();
                    let aliases: Vec<_> = sticky_upserts
                        .iter()
                        .map(|s| s.raw_session_id.as_deref())
                        .collect();
                    let roots: Vec<_> = sticky_upserts
                        .iter()
                        .map(|s| s.root_session_id.as_deref())
                        .collect();
                    let deadlines: Vec<_> = sticky_upserts
                        .iter()
                        .map(|s| s.held_until_ms.map(|ms| ms as i64))
                        .collect();
                    let roles: Vec<bool> = sticky_upserts.iter().map(|s| s.is_primary).collect();
                    let idle_since: Vec<Option<i64>> = sticky_upserts
                        .iter()
                        .map(|s| s.idle_since_ms.map(|v| v as i64))
                        .collect();
                    let key_ids: Vec<&str> = sticky_upserts
                        .iter()
                        .map(|s| s.api_key_id.as_str())
                        .collect();
                    let stood_ins: Vec<i32> = sticky_upserts
                        .iter()
                        .map(|s| i32::from(s.stood_in))
                        .collect();
                    let stand_ins: Vec<_> = sticky_upserts
                        .iter()
                        .map(|s| s.stand_in_node.as_deref())
                        .collect();
                    let bound_at: Vec<i64> = sticky_upserts
                        .iter()
                        .map(|s| s.bound_at_ms as i64)
                        .collect();
                    let last_seen: Vec<i64> = sticky_upserts
                        .iter()
                        .map(|s| s.last_seen_ms as i64)
                        .collect();
                    let expires_at: Vec<i64> = sticky_upserts
                        .iter()
                        .map(|s| s.expires_at_ms as i64)
                        .collect();
                    let hits: Vec<i64> = sticky_upserts.iter().map(|s| s.hits as i64).collect();
                    let generations: Vec<i64> =
                        sticky_upserts.iter().map(|s| s.generation as i64).collect();

                    // A later batch can still contain an earlier turn. Mirror
                    // StickyBindingDto::seat_order, including bytewise VM order.
                    // Only a revision-fenced legacy pair (key-only delete then
                    // unversioned upsert) may allocate a generation here. Missing
                    // generations cannot bypass a versioned retirement.
                    let counts = tx.query_one(
                        "WITH applied AS (INSERT INTO scheduler_seat_bindings AS old (
                            scope_kind, pool_id, model_family, identity_id, node_type, node_id, machine_id,
                            stood_in, bound_at_ms, last_seen_ms, expires_at_ms, hits, generation, is_primary, idle_since_ms, api_key_id, stand_in_node, held_until_ms, raw_session_id, root_session_id
                         )
                         SELECT i.scope_kind,i.pool_id,i.model_family,i.identity_id,i.node_type,i.node_id,i.machine_id,
                            i.stood_in,i.bound_at_ms,i.last_seen_ms,i.expires_at_ms,i.hits,
                            CASE WHEN i.generation=0 AND f.legacy_delete AND $21::bigint IS NOT NULL THEN f.generation+1
                                 ELSE GREATEST(i.generation,1) END,
                            i.is_primary,i.idle_since_ms,i.api_key_id,i.stand_in_node,i.held_until_ms,i.raw_session_id,i.root_session_id
                         FROM UNNEST(
                            $1::text[], $2::text[], $3::text[], $4::text[], $5::text[], $6::text[], $7::text[],
                            $8::integer[], $9::bigint[], $10::bigint[], $11::bigint[], $12::bigint[], $13::bigint[],
                            $14::boolean[], $15::bigint[], $16::text[], $17::text[], $18::bigint[], $19::text[], $20::text[]
                         ) AS i(scope_kind,pool_id,model_family,identity_id,node_type,node_id,machine_id,
                                stood_in,bound_at_ms,last_seen_ms,expires_at_ms,hits,generation,is_primary,
                                idle_since_ms,api_key_id,stand_in_node,held_until_ms,raw_session_id,root_session_id)
                         LEFT JOIN scheduler_seat_generations f USING (scope_kind,pool_id,model_family,identity_id,api_key_id)
                         WHERE f.generation IS NULL OR i.generation > f.generation
                            OR (i.generation=0 AND f.legacy_delete AND $21::bigint IS NOT NULL)
                            OR (GREATEST(i.generation,1)=f.generation AND NOT f.retired AND EXISTS (
                                SELECT 1 FROM scheduler_seat_bindings b
                                WHERE (b.scope_kind,b.pool_id,b.model_family,b.identity_id,b.api_key_id)=
                                      (i.scope_kind,i.pool_id,i.model_family,i.identity_id,i.api_key_id)))
                         ON CONFLICT (scope_kind, pool_id, model_family, identity_id, api_key_id) DO UPDATE SET
                            node_type = EXCLUDED.node_type,
                            node_id = EXCLUDED.node_id,
                            machine_id = CASE WHEN EXCLUDED.scope_kind = 'session' AND EXCLUDED.api_key_id <> ''
                                THEN EXCLUDED.machine_id ELSE COALESCE(EXCLUDED.machine_id, old.machine_id) END,
                            is_primary = EXCLUDED.is_primary,
                            idle_since_ms = EXCLUDED.idle_since_ms,
                            held_until_ms = EXCLUDED.held_until_ms,
                            raw_session_id = EXCLUDED.raw_session_id,
                            root_session_id = EXCLUDED.root_session_id,
                            stood_in = EXCLUDED.stood_in,
                            stand_in_node = EXCLUDED.stand_in_node,
                            bound_at_ms = EXCLUDED.bound_at_ms,
                            last_seen_ms = EXCLUDED.last_seen_ms,
                            expires_at_ms = EXCLUDED.expires_at_ms,
                            hits = EXCLUDED.hits,
                            generation = EXCLUDED.generation
                         WHERE EXCLUDED.scope_kind <> 'session' OR EXCLUDED.api_key_id = '' OR
                            (EXCLUDED.generation, EXCLUDED.last_seen_ms,
                             COALESCE(EXCLUDED.stand_in_node, EXCLUDED.node_type || ':' || EXCLUDED.node_id) COLLATE \"C\",
                             CASE WHEN EXCLUDED.idle_since_ms = 0 THEN 0 ELSE -LEAST(EXCLUDED.held_until_ms, EXCLUDED.expires_at_ms) END)
                            >=
                            (GREATEST(old.generation, 1), old.last_seen_ms,
                             COALESCE(old.stand_in_node, old.node_type || ':' || old.node_id) COLLATE \"C\",
                             CASE WHEN old.idle_since_ms = 0 THEN 0 ELSE -LEAST(old.held_until_ms, old.expires_at_ms) END)
                         RETURNING scope_kind,pool_id,model_family,identity_id,api_key_id,generation,
                            jsonb_build_array(scope_kind,pool_id,model_family,identity_id,api_key_id) AS key),
                         issued AS (
                            INSERT INTO scheduler_seat_generations AS f
                            SELECT scope_kind,pool_id,model_family,identity_id,api_key_id,generation,FALSE,FALSE
                            FROM applied WHERE scope_kind='session' AND api_key_id<>''
                            ON CONFLICT (scope_kind,pool_id,model_family,identity_id,api_key_id) DO UPDATE
                            SET generation=EXCLUDED.generation,retired=FALSE,legacy_delete=FALSE WHERE EXCLUDED.generation > f.generation
                         ),
                         settled AS (
                            UPDATE scheduler_seat_revisions AS r SET batch_id=$21::bigint
                            FROM applied WHERE $21::bigint IS NOT NULL AND r.binding_key=applied.key
                            RETURNING r.binding_key
                         ) SELECT (SELECT count(*) FROM applied), (SELECT count(*) FROM settled)",
                        &[
                            &scope_kinds,
                            &pool_ids,
                            &model_families,
                            &identity_ids,
                            &node_types,
                            &node_ids,
                            &machine_ids,
                            &stood_ins,
                            &bound_at,
                            &last_seen,
                            &expires_at,
                            &hits,
                            &generations,
                            &roles, &idle_since, &key_ids, &stand_ins, &deadlines, &aliases, &roots,
                            &batch.batch_id.map(|id| id as i64),
                        ],
                    )
                    .await
                    .map_err(|e| StoreError::Database(e.to_string()))?;
                    let applied: i64 = counts.get(0);
                    let settled: i64 = counts.get(1);
                    if batch.batch_id.is_some() && applied != settled {
                        return Err(StoreError::Database(
                            "scheduler seat revision count differs from applied rows".into(),
                        ));
                    }
                    written += applied as u64;
                    rejected += sticky_upserts.len() - applied as usize;
                }

                let rejected_seats = rejected;
                if !sticky_deletes.is_empty() {
                    let scope_kinds: Vec<String> = sticky_deletes
                        .iter()
                        .map(|d| sticky_scope_str(d.scope_kind).to_owned())
                        .collect();
                    let pool_ids: Vec<String> = sticky_deletes
                        .iter()
                        .map(|d| d.pool_id.to_string())
                        .collect();
                    let model_families: Vec<String> = sticky_deletes
                        .iter()
                        .map(|d| d.model_family.as_str().to_owned())
                        .collect();
                    let identity_ids: Vec<String> = sticky_deletes
                        .iter()
                        .map(|d| d.identity_id.to_string())
                        .collect();
                    let key_ids: Vec<_> = sticky_deletes
                        .iter()
                        .map(|d| d.api_key_id.as_str())
                        .collect();
                    let generations: Vec<i64> =
                        sticky_deletes.iter().map(|d| d.generation as i64).collect();
                    // A delete may have coalesced the only upsert of this generation.
                    // Keep its floor even if there is no physical row to remove.
                    let counts = tx
                        .query_one(
                            "WITH input AS (
                                SELECT * FROM UNNEST($1::text[], $2::text[], $3::text[], $4::text[], $5::text[], $6::bigint[])
                                AS d(scope_kind,pool_id,model_family,identity_id,api_key_id,generation)
                            ), accepted AS (
                                SELECT scope_kind,pool_id,model_family,identity_id,api_key_id,
                                       GREATEST(d.generation,t.generation,f.generation,1) AS generation,
                                       d.generation=0 AND NOT COALESCE(f.retired,FALSE) AS legacy_delete
                                FROM input d
                                LEFT JOIN scheduler_seat_bindings t USING (scope_kind,pool_id,model_family,identity_id,api_key_id)
                                LEFT JOIN scheduler_seat_generations f USING (scope_kind,pool_id,model_family,identity_id,api_key_id)
                                WHERE d.generation=0 OR d.generation >= GREATEST(t.generation,f.generation,1)
                            ), retired AS (
                                INSERT INTO scheduler_seat_generations AS f
                                SELECT scope_kind,pool_id,model_family,identity_id,api_key_id,generation,TRUE,legacy_delete
                                FROM accepted WHERE scope_kind='session' AND api_key_id<>''
                                ON CONFLICT (scope_kind,pool_id,model_family,identity_id,api_key_id) DO UPDATE
                                SET generation=EXCLUDED.generation,retired=TRUE,legacy_delete=EXCLUDED.legacy_delete
                                WHERE EXCLUDED.generation >= f.generation
                            ), legacy AS (
                                DELETE FROM scheduler_sticky_bindings AS t USING accepted d
                                WHERE d.api_key_id='' AND (t.scope_kind,t.pool_id,t.model_family,t.identity_id)=
                                      (d.scope_kind,d.pool_id,d.model_family,d.identity_id)
                                RETURNING d.scope_kind,d.pool_id,d.model_family,d.identity_id,d.api_key_id
                            ), removed AS (
                                DELETE FROM scheduler_seat_bindings AS t USING accepted d
                                WHERE (t.scope_kind,t.pool_id,t.model_family,t.identity_id,t.api_key_id)=
                                      (d.scope_kind,d.pool_id,d.model_family,d.identity_id,d.api_key_id)
                                RETURNING d.scope_kind,d.pool_id,d.model_family,d.identity_id,d.api_key_id
                            ) SELECT (SELECT count(*) FROM accepted),
                                (SELECT count(*) FROM (SELECT * FROM legacy UNION SELECT * FROM removed) AS keys)",
                            &[
                                &scope_kinds,
                                &pool_ids,
                                &model_families,
                                &identity_ids,
                                &key_ids,
                                &generations,
                            ],
                        )
                        .await
                        .map_err(|e| StoreError::Database(e.to_string()))?;
                    if counts.get::<_, i64>(0) as usize != sticky_deletes.len() {
                        return Err(StoreError::Database("stale scheduler seat deletion".into()));
                    }
                    written += counts.get::<_, i64>(1) as u64;
                }

                // Keep all identities until the slot lock is held. A stale key in one
                // delta must not veto its sibling's already claimed account.
                let mut grants = BTreeMap::new();
                for (id, grant) in penalty_upserts
                    .iter()
                    .filter(|p| p.node_type == NodeType::CodexVm)
                    .map(|p| (p.node_id.as_str(), &p.codex_grant))
                    .chain(
                        penalty_deletes
                            .iter()
                            .filter(|d| d.0 == "codex_vm")
                            .map(|d| (d.1.as_str(), &d.3)),
                    )
                    .chain(
                        health_upserts
                            .iter()
                            .filter(|h| h.node_type == NodeType::CodexVm)
                            .map(|h| (h.node_id.as_str(), &h.codex_grant)),
                    )
                    .chain(
                        health_deletes
                            .iter()
                            .filter(|h| h.node_type == NodeType::CodexVm)
                            .map(|h| (h.node_id.as_str(), &h.codex_grant)),
                    )
                {
                    grants
                        .entry(id.to_owned())
                        .or_insert_with(BTreeMap::new)
                        .insert(
                            (grant.version, grant.account_key.clone()),
                            grant.clone().for_slot(id),
                        );
                }
                let epoch = if grants.is_empty() {
                    0
                } else {
                    self.writer_epoch(&tx).await?
                };
                let mut accepted = HashMap::new();
                for (id, candidates) in grants {
                    // A higher generation retires all older ones. For a tie, prefer
                    // the identified account on first claim. A held revision always
                    // wins, including an as-yet unbound slot fallback.
                    let mut candidates = candidates.into_values().rev().peekable();
                    let newest = candidates.peek().and_then(|g| g.version);
                    for grant in candidates.take_while(|g| g.version == newest) {
                        if crate::codex_grant::claim_codex_grant(&tx, &id, &grant)
                            .await
                            .map_err(|e| StoreError::Database(e.to_string()))?
                        {
                            accepted.insert(id, grant);
                            break;
                        }
                        // A batch containing only pre-bind observations may arrive
                        // after the CAS. An exact owner in a mixed batch wins first.
                        if let Some(version) = grant.version
                            && scheduler_proto::codex_quota::quota_account(&grant.account_key).is_none()
                            && let Some(row) = tx.query_opt(
                                "SELECT grant_account FROM codex_slot_revision WHERE vm_id=$1
                                 AND grant_version=$2::text::numeric AND grant_account IS NOT NULL FOR UPDATE",
                                &[&id, &version.to_string()],
                            ).await.map_err(|e| StoreError::Database(e.to_string()))?
                        {
                            let mut owner = grant.clone();
                            owner.account_key = row.get::<_, String>(0).into();
                            if owner.resolve(&id, &grant).is_some() {
                                accepted.insert(id, owner);
                                break;
                            }
                        }
                    }
                }
                // A revision identifies the owner, not the winning operation.
                // Reject stale evidence before comparing revisions per SQL key.
                let resolve = |nt: &str, id: &str, grant: &mut scheduler_proto::CodexGrant| {
                    if nt == "codex_vm" {
                        *grant = accepted.get(id)?.resolve(id, grant)?.for_slot(id);
                    }
                    Some(())
                };
                rejected += coalesce_deltas(
                    &tx,
                    epoch,
                    &mut penalty_upserts,
                    &mut penalty_deletes,
                    &batch.penalty_revisions,
                    |p| {
                        let nt = p.node_type.as_str();
                        resolve(nt, &p.node_id, &mut p.codex_grant)?;
                        Some(DeltaKey::new(
                            nt,
                            &p.node_id,
                            p.model_scope.to_string(),
                            &p.codex_grant,
                            false,
                        ))
                    },
                    |d| {
                        resolve(&d.0, &d.1, &mut d.3)?;
                        Some(DeltaKey::new(&d.0, &d.1, d.2.clone(), &d.3, true))
                    },
                )
                .await?;
                rejected += coalesce_deltas(
                    &tx,
                    epoch,
                    &mut health_upserts,
                    &mut health_deletes,
                    &batch.credential_health_revisions,
                    |h| {
                        resolve(h.node_type.as_str(), &h.node_id, &mut h.codex_grant)?;
                        Some(DeltaKey::new(
                            h.node_type.as_str(),
                            &h.node_id,
                            (h.axis.clone(), h.scope_kind.clone(), h.scope_id.clone()),
                            &h.codex_grant,
                            false,
                        ))
                    },
                    |h| {
                        resolve(h.node_type.as_str(), &h.node_id, &mut h.codex_grant)?;
                        Some(DeltaKey::new(
                            h.node_type.as_str(),
                            &h.node_id,
                            (h.axis.clone(), h.scope_kind.clone(), h.scope_id.clone()),
                            &h.codex_grant,
                            true,
                        ))
                    },
                )
                .await?;
                if !penalty_upserts.is_empty() {
                    let node_types: Vec<String> = penalty_upserts
                        .iter()
                        .map(|p| p.node_type.as_str().to_owned())
                        .collect();
                    let node_ids: Vec<String> = penalty_upserts
                        .iter()
                        .map(|p| p.node_id.to_string())
                        .collect();
                    let scopes: Vec<String> = penalty_upserts
                        .iter()
                        .map(|p| p.model_scope.to_string())
                        .collect();
                    let reasons: Vec<String> = penalty_upserts
                        .iter()
                        .map(|p| {
                            if p.reason.trim().is_empty() {
                                "cooldown".to_owned()
                            } else {
                                p.reason.to_string()
                            }
                        })
                        .collect();
                    let untils: Vec<i64> = penalty_upserts
                        .iter()
                        .map(|p| {
                            if p.permanent {
                                PERMANENT_PENALTY_THRESHOLD_MS as i64
                            } else {
                                p.cooldown_until_ms.max(now_ms) as i64
                            }
                        })
                        .collect();
                    let steps: Vec<i32> = penalty_upserts
                        .iter()
                        .map(|p| p.ladder_step as i32)
                        .collect();
                    let updated_ats: Vec<String> = penalty_upserts
                        .iter()
                        .map(|p| {
                            if p.updated_at_ms > 0 {
                                ms_to_iso(p.updated_at_ms)
                            } else {
                                now_iso.clone()
                            }
                        })
                        .collect();
                    let grant_json = penalty_upserts
                        .iter()
                        .map(|p| {
                            (p.node_type == NodeType::CodexVm)
                                .then(|| serde_json::to_string(&p.codex_grant))
                                .transpose()
                        })
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(|_| {
                            StoreError::Database("cannot encode Codex penalty grant".into())
                        })?;
                    written += tx.execute(
                        "INSERT INTO scheduler_node_penalties (
                            node_type, node_id, model_scope, reason, cooldown_until_ms, ladder_step, updated_at,codex_grant,codex_penalty
                         )
                         SELECT d.*, CASE WHEN d.node_type='codex_vm' THEN jsonb_build_object(
                            'reason',d.reason,'cooldown_until_ms',d.until_ms,'ladder_step',d.step,'updated_at',d.updated_at) END
                         FROM UNNEST(
                            $1::text[], $2::text[], $3::text[], $4::text[], $5::bigint[], $6::integer[], $7::text[], $8::text[]
                         ) AS d(node_type,node_id,scope,reason,until_ms,step,updated_at,grant_json)
                         ON CONFLICT (node_type, node_id, model_scope) DO UPDATE SET
                            reason = EXCLUDED.reason,
                            cooldown_until_ms = EXCLUDED.cooldown_until_ms,
                            ladder_step = EXCLUDED.ladder_step,
                            codex_grant = EXCLUDED.codex_grant,
                            codex_penalty = EXCLUDED.codex_penalty,
                            updated_at = EXCLUDED.updated_at",
                        &[
                            &node_types,
                            &node_ids,
                            &scopes,
                            &reasons,
                            &untils,
                            &steps,
                            &updated_ats,
                            &grant_json,
                        ],
                    )
                    .await
                    .map_err(|e| StoreError::Database(e.to_string()))?;
                }

                if !penalty_deletes.is_empty() {
                    let node_types: Vec<String> =
                        penalty_deletes.iter().map(|d| d.0.clone()).collect();
                    let node_ids: Vec<String> =
                        penalty_deletes.iter().map(|d| d.1.clone()).collect();
                    let scopes: Vec<String> = penalty_deletes.iter().map(|d| d.2.clone()).collect();
                    let grants: Vec<_> = penalty_deletes
                        .iter()
                        .map(|d| serde_json::json!(d.3).to_string())
                        .collect();
                    written += tx.execute(
                        "DELETE FROM scheduler_node_penalties AS t
                         USING UNNEST($1::text[], $2::text[], $3::text[], $4::text[])
                           AS d(node_type, node_id, model_scope, grant_json)
                         WHERE t.node_type = d.node_type
                           AND t.node_id = d.node_id
                           AND (t.node_type <> 'codex_vm' OR t.codex_grant::jsonb=d.grant_json::jsonb
                                OR (t.codex_grant::jsonb->>'account_key' = '' AND
                                    jsonb_set(t.codex_grant::jsonb,'{account_key}',to_jsonb('codex_vm:' || t.node_id))=d.grant_json::jsonb))
                           AND t.model_scope = d.model_scope",
                        &[&node_types, &node_ids, &scopes, &grants],
                    )
                    .await
                    .map_err(|e| StoreError::Database(e.to_string()))?;
                }

                if !watermarks.is_empty() {
                    let existing_row = tx
                        .query_opt(
                            "SELECT value FROM settings WHERE key = $1",
                            &[&RESET_WATERMARKS_SETTING_KEY],
                        )
                        .await
                        .ok()
                        .flatten();
                    let existing_val = existing_row
                        .and_then(|r| r.try_get::<_, String>(0).ok())
                        .and_then(|s| serde_json::from_str::<Value>(&s).ok());
                    let existing = parse_and_filter_watermarks(existing_val.as_ref(), now_ms);
                    let merged = merge_reset_watermarks(&existing, &watermarks, now_ms);
                    let encoded = serde_json::to_string(&merged)?;
                    written += tx.execute(
                        "INSERT INTO settings (key, value, updated_at) VALUES ($1, $2, $3)
                         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at",
                        &[&RESET_WATERMARKS_SETTING_KEY, &encoded, &now_iso],
                    )
                    .await
                    .map_err(|e| StoreError::Database(e.to_string()))?;
                }

                if !daily_creations.is_empty() {
                    let has_daily_table = tx
                        .query_one(
                            "SELECT to_regclass('vm_daily_session_creations') IS NOT NULL",
                            &[],
                        )
                        .await
                        .map(|r| r.get::<_, bool>(0))
                        .unwrap_or(false);
                    if has_daily_table {
                        let platforms: Vec<String> = daily_creations
                            .iter()
                            .map(|d| d.platform.to_string())
                            .collect();
                        let account_keys: Vec<String> = daily_creations
                            .iter()
                            .map(|d| d.account_key.to_string())
                            .collect();
                        let day_keys: Vec<String> = daily_creations
                            .iter()
                            .map(|d| d.day_key.to_string())
                            .collect();
                        let session_ids: Vec<String> = daily_creations
                            .iter()
                            .map(|d| d.session_id.to_string())
                            .collect();
                        let vm_ids: Vec<String> = daily_creations
                            .iter()
                            .map(|d| d.vm_id.to_string())
                            .collect();
                        let created_ats: Vec<i64> = daily_creations
                            .iter()
                            .map(|d| d.created_at_ms as i64)
                            .collect();
                        written += tx.execute(
                            "INSERT INTO vm_daily_session_creations (
                                platform, account_key, day_key, session_id, vm_id, created_at
                             )
                             SELECT * FROM UNNEST(
                                $1::text[], $2::text[], $3::text[], $4::text[], $5::text[], $6::bigint[]
                             )
                             ON CONFLICT (platform, account_key, day_key, session_id) DO NOTHING",
                            &[
                                &platforms,
                                &account_keys,
                                &day_keys,
                                &session_ids,
                                &vm_ids,
                                &created_ats,
                            ],
                        )
                        .await
                        .map_err(|e| StoreError::Database(e.to_string()))?;
                    }
                }

                if !health_upserts.is_empty() || !health_deletes.is_empty() {
                    let has_health_table = tx
                        .query_one(
                            "SELECT to_regclass('scheduler_credential_health_states') IS NOT NULL",
                            &[],
                        )
                        .await
                        .map_err(|e| StoreError::Database(e.to_string()))?
                        .get::<_, bool>(0);
                    if has_health_table {
                        if !health_upserts.is_empty() {
                            let node_types: Vec<String> = health_upserts
                                .iter()
                                .map(|h| h.node_type.as_str().to_owned())
                                .collect();
                            let node_ids: Vec<String> = health_upserts
                                .iter()
                                .map(|h| h.node_id.to_string())
                                .collect();
                            let axes: Vec<String> =
                                health_upserts.iter().map(|h| h.axis.to_string()).collect();
                            let scope_kinds: Vec<String> = health_upserts
                                .iter()
                                .map(|h| h.scope_kind.to_string())
                                .collect();
                            let scope_ids: Vec<String> = health_upserts
                                .iter()
                                .map(|h| h.scope_id.to_string())
                                .collect();
                            let channels: Vec<String> = health_upserts
                                .iter()
                                .map(|h| h.channel.to_string())
                                .collect();
                            let codes: Vec<String> =
                                health_upserts.iter().map(|h| h.code.to_string()).collect();
                            let sources: Vec<String> = health_upserts
                                .iter()
                                .map(|h| h.source.to_string())
                                .collect();
                            let observed_ats: Vec<i64> = health_upserts
                                .iter()
                                .map(|h| h.observed_at_ms as i64)
                                .collect();
                            let untils: Vec<i64> =
                                health_upserts.iter().map(|h| h.until_ms as i64).collect();
                            let confirm_deadlines: Vec<i64> = health_upserts
                                .iter()
                                .map(|h| h.confirm_deadline_ms as i64)
                                .collect();
                            let histories: Vec<String> = health_upserts
                                .iter()
                                .map(|h| {
                                    if h.history_json.is_empty() {
                                        "[]".to_owned()
                                    } else {
                                        h.history_json.clone()
                                    }
                                })
                                .collect();
                            let updated_ats: Vec<String> = health_upserts
                                .iter()
                                .map(|h| {
                                    if h.updated_at_ms > 0 {
                                        ms_to_iso(h.updated_at_ms)
                                    } else {
                                        now_iso.clone()
                                    }
                                })
                                .collect();
                            let grant_json = health_upserts
                                .iter()
                                .map(|h| {
                                    (h.node_type == NodeType::CodexVm)
                                        .then(|| serde_json::to_string(&h.codex_grant))
                                        .transpose()
                                })
                                .collect::<Result<Vec<_>, _>>()
                                .map_err(|_| {
                                    StoreError::Database("cannot encode Codex health grant".into())
                                })?;
                            written += tx.execute(
                                "INSERT INTO scheduler_credential_health_states (
                                    node_type, node_id, axis, scope_kind, scope_id, channel, code,
                                    source, observed_at_ms, until_ms, confirm_deadline_ms, history_json, updated_at, codex_grant
                                 )
                                 SELECT * FROM UNNEST(
                                    $1::text[], $2::text[], $3::text[], $4::text[], $5::text[],
                                    $6::text[], $7::text[], $8::text[], $9::bigint[], $10::bigint[],
                                    $11::bigint[], $12::text[], $13::text[], $14::text[]
                                 )
                                 ON CONFLICT (node_type, node_id, axis, scope_kind, scope_id) DO UPDATE SET
                                    channel = EXCLUDED.channel,
                                    code = EXCLUDED.code,
                                    source = EXCLUDED.source,
                                    observed_at_ms = EXCLUDED.observed_at_ms,
                                    until_ms = EXCLUDED.until_ms,
                                    confirm_deadline_ms = EXCLUDED.confirm_deadline_ms,
                                    history_json = EXCLUDED.history_json,
                                    codex_grant = EXCLUDED.codex_grant,
                                    updated_at = EXCLUDED.updated_at",
                                &[
                                    &node_types,
                                    &node_ids,
                                    &axes,
                                    &scope_kinds,
                                    &scope_ids,
                                    &channels,
                                    &codes,
                                    &sources,
                                    &observed_ats,
                                    &untils,
                                    &confirm_deadlines,
                                    &histories,
                                    &updated_ats,
                                    &grant_json,
                                ],
                            )
                            .await
                            .map_err(|e| StoreError::Database(e.to_string()))?;
                        }
                        if !health_deletes.is_empty() {
                            let node_types: Vec<String> = health_deletes
                                .iter()
                                .map(|d| d.node_type.as_str().to_owned())
                                .collect();
                            let node_ids: Vec<String> = health_deletes
                                .iter()
                                .map(|d| d.node_id.to_string())
                                .collect();
                            let axes: Vec<String> =
                                health_deletes.iter().map(|d| d.axis.to_string()).collect();
                            let scope_kinds: Vec<String> = health_deletes
                                .iter()
                                .map(|d| d.scope_kind.to_string())
                                .collect();
                            let scope_ids: Vec<String> = health_deletes
                                .iter()
                                .map(|d| d.scope_id.to_string())
                                .collect();
                            let grants: Vec<_> = health_deletes
                                .iter()
                                .map(|h| serde_json::json!(h.codex_grant).to_string())
                                .collect();
                            written += tx.execute(
                                "DELETE FROM scheduler_credential_health_states AS t
                                 USING UNNEST($1::text[], $2::text[], $3::text[], $4::text[], $5::text[], $6::text[])
                                   AS d(node_type, node_id, axis, scope_kind, scope_id, grant_json)
                                 WHERE t.node_type = d.node_type
                                   AND t.node_id = d.node_id
                                   AND (t.node_type <> 'codex_vm' OR t.codex_grant::jsonb=d.grant_json::jsonb
                                        OR (t.codex_grant::jsonb->>'account_key' = '' AND
                                            jsonb_set(t.codex_grant::jsonb,'{account_key}',to_jsonb('codex_vm:' || t.node_id))=d.grant_json::jsonb))
                                   AND t.axis = d.axis
                                   AND t.scope_kind = d.scope_kind
                                   AND t.scope_id = d.scope_id",
                                &[&node_types, &node_ids, &axes, &scope_kinds, &scope_ids, &grants],
                            )
                            .await
                            .map_err(|e| StoreError::Database(e.to_string()))?;
                        }
                    } else {
                        // ACK covers the whole transaction. Leave every delta pending
                        // until migration makes both health upserts and deletes durable.
                        return Err(StoreError::Database(
                            "scheduler_credential_health_states migration pending".into(),
                        ));
                    }
                }

                let written = written as usize;
                let no_op = total.checked_sub(written + rejected).ok_or_else(|| {
                    StoreError::Database("drain affected more rows than submitted".into())
                })?;
                tx.commit()
                    .await
                    .map_err(|e| StoreError::Database(e.to_string()))?;
                Ok(DrainOutcome {
                    written,
                    rejected,
                    rejected_seats,
                    no_op,
                })
            }
        }
    }

    /// Load `settings['model_price_overrides']` and `settings['price_catalog_modelsdev']`.
    pub async fn load_price_settings(&self) -> Result<(Option<Value>, Option<Value>), StoreError> {
        let overrides = self.load_setting_json(SETTINGS_KEY_PRICE_OVERRIDES).await?;
        let models_dev = self.load_setting_json(SETTINGS_KEY_MODELS_DEV).await?;
        Ok((overrides, models_dev))
    }

    /// Load all rows from `cluster_node_direct_links` (gracefully empty if table is absent).
    pub async fn load_cluster_direct_links(
        &self,
    ) -> Result<Vec<ClusterDirectLinkDbRow>, StoreError> {
        match &self.db {
            StoreDatabase::Postgres(pool) => {
                let client = pool
                    .get()
                    .await
                    .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
                let rows = match client
                    .query(
                        "SELECT node_id, address, port, token, cert_sha256
                         FROM cluster_node_direct_links",
                        &[],
                    )
                    .await
                {
                    Ok(rows) => rows,
                    Err(e) if is_pg_missing_table(&e) => return Ok(Vec::new()),
                    Err(e) => return Err(StoreError::Database(e.to_string())),
                };
                let mut out = Vec::with_capacity(rows.len());
                for r in rows {
                    let port: i32 = r.try_get::<_, i32>(2).unwrap_or(7790);
                    out.push(ClusterDirectLinkDbRow {
                        node_id: r.get(0),
                        address: r.get(1),
                        port: port.clamp(0, u16::MAX as i32) as u16,
                        raw_token: r.get(3),
                        cert_sha256: r.get(4),
                    });
                }
                Ok(out)
            }
        }
    }

    /// Load a JSON value stored under `settings.key` (returns `Ok(None)` if absent or table missing).
    pub async fn load_setting_json(&self, key: &str) -> Result<Option<Value>, StoreError> {
        let key_owned = key.to_owned();
        match &self.db {
            StoreDatabase::Postgres(pool) => {
                let client = pool
                    .get()
                    .await
                    .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
                let row = match client
                    .query_opt("SELECT value FROM settings WHERE key = $1", &[&key_owned])
                    .await
                {
                    Ok(row) => row,
                    Err(e) if is_pg_missing_table(&e) => return Ok(None),
                    Err(e) => return Err(StoreError::Database(e.to_string())),
                };
                Ok(row
                    .and_then(|r| r.try_get::<_, String>(0).ok())
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok()))
            }
        }
    }

    /// Upsert a JSON value into `settings(key, value, updated_at)`.
    pub async fn save_setting_json(&self, key: &str, value: &Value) -> Result<(), StoreError> {
        let key_owned = key.to_owned();
        let serialized = serde_json::to_string(value)?;
        let now_iso = ms_to_iso(current_time_ms());
        match &self.db {
            StoreDatabase::Postgres(pool) => {
                let client = pool
                    .get()
                    .await
                    .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
                match client
                    .execute(
                        "INSERT INTO settings (key, value, updated_at)
                         VALUES ($1, $2, $3)
                         ON CONFLICT (key) DO UPDATE
                         SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at",
                        &[&key_owned, &serialized, &now_iso],
                    )
                    .await
                {
                    Ok(_) => Ok(()),
                    Err(e) if is_pg_missing_table(&e) => Ok(()),
                    Err(e) => Err(StoreError::Database(pg_err_msg(&e))),
                }
            }
        }
    }

    /// Resolve an explicit `proxies.id`, distinguishing active URLs, explicit `local` direct
    /// egress (`px-local*`), and unavailable/dead/disabled/deleted rows.
    pub async fn resolve_proxy_by_id(&self, proxy_id: &str) -> Result<ProxyIdLookup, StoreError> {
        let pid = proxy_id.trim().to_owned();
        if pid.is_empty() {
            return Ok(ProxyIdLookup::Unavailable);
        }
        match &self.db {
            StoreDatabase::Postgres(pool) => {
                let client = pool
                    .get()
                    .await
                    .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
                let row = match client
                    .query_opt(
                        "SELECT protocol, host, port, username, password, raw, status
                         FROM proxies
                         WHERE id = $1 AND deleted_at IS NULL AND COALESCE(enabled, 1) <> 0",
                        &[&pid],
                    )
                    .await
                {
                    Ok(row) => row,
                    Err(e) if is_pg_undefined_column(&e) => match client
                        .query_opt(
                            "SELECT protocol, host, port, username, password, raw, NULL::text AS status
                             FROM proxies
                             WHERE id = $1 AND deleted_at IS NULL AND COALESCE(enabled, 1) <> 0",
                            &[&pid],
                        )
                        .await
                    {
                        Ok(row) => row,
                        Err(e2) if is_pg_missing_table(&e2) => {
                            return Ok(ProxyIdLookup::Unavailable);
                        }
                        Err(e2) => return Err(StoreError::Database(pg_err_msg(&e2))),
                    },
                    Err(e) if is_pg_missing_table(&e) => return Ok(ProxyIdLookup::Unavailable),
                    Err(e) => return Err(StoreError::Database(pg_err_msg(&e))),
                };
                let Some(r) = row else {
                    return Ok(ProxyIdLookup::Unavailable);
                };
                let protocol: Option<String> = r.try_get(0).ok().flatten();
                let host: Option<String> = r.try_get(1).ok().flatten();
                let port: Option<i32> = r.try_get(2).ok().flatten();
                let username: Option<String> = r.try_get(3).ok().flatten();
                let password: Option<String> = r.try_get(4).ok().flatten();
                let raw: Option<String> = r.try_get(5).ok().flatten();
                let status: Option<String> = r.try_get(6).ok().flatten();
                if is_local_direct_proxy(&pid, protocol.as_deref(), host.as_deref()) {
                    return Ok(ProxyIdLookup::LocalDirect);
                }
                if status
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|s| s.eq_ignore_ascii_case("dead"))
                {
                    return Ok(ProxyIdLookup::Unavailable);
                }
                match assemble_proxy_url(protocol, host, port, username, password, raw) {
                    Some(url) => Ok(ProxyIdLookup::Url(url)),
                    None => Ok(ProxyIdLookup::Unavailable),
                }
            }
        }
    }

    /// Resolve an enabled, non-dead proxy's URL by its `proxies.id`.
    pub async fn load_proxy_url_by_id(&self, proxy_id: &str) -> Result<Option<String>, StoreError> {
        match self.resolve_proxy_by_id(proxy_id).await? {
            ProxyIdLookup::Url(url) => Ok(Some(url)),
            ProxyIdLookup::LocalDirect | ProxyIdLookup::Unavailable => Ok(None),
        }
    }

    /// Resolve `(proxy_id, proxy_url)` for an account bound in `proxies.bound_vm_id`.
    pub async fn load_proxy_for_bound_targets(
        &self,
        bound_targets: &[String],
    ) -> Result<Option<(String, String)>, StoreError> {
        if bound_targets.is_empty() {
            return Ok(None);
        }
        match &self.db {
            StoreDatabase::Postgres(pool) => {
                let client = pool
                    .get()
                    .await
                    .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
                let row = match client
                    .query_opt(
                        "SELECT id, protocol, host, port, username, password, raw
                         FROM proxies
                         WHERE bound_vm_id = ANY($1)
                           AND deleted_at IS NULL
                           AND COALESCE(enabled, 1) <> 0
                           AND LOWER(COALESCE(status, '')) <> 'dead'
                         LIMIT 1",
                        &[&bound_targets],
                    )
                    .await
                {
                    Ok(row) => row,
                    Err(e) if is_pg_undefined_column(&e) => match client
                        .query_opt(
                            "SELECT id, protocol, host, port, username, password, raw
                             FROM proxies
                             WHERE bound_vm_id = ANY($1)
                               AND deleted_at IS NULL
                               AND COALESCE(enabled, 1) <> 0
                             LIMIT 1",
                            &[&bound_targets],
                        )
                        .await
                    {
                        Ok(row) => row,
                        Err(e2) if is_pg_missing_table(&e2) => return Ok(None),
                        Err(e2) => return Err(StoreError::Database(pg_err_msg(&e2))),
                    },
                    Err(e) if is_pg_missing_table(&e) => return Ok(None),
                    Err(e) => return Err(StoreError::Database(pg_err_msg(&e))),
                };
                Ok(row.and_then(|r| {
                    let id: String = r.try_get(0).ok()?;
                    let protocol: Option<String> = r.try_get(1).ok().flatten();
                    let host: Option<String> = r.try_get(2).ok().flatten();
                    if is_local_direct_proxy(&id, protocol.as_deref(), host.as_deref()) {
                        return None;
                    }
                    let port: Option<i32> = r.try_get(3).ok().flatten();
                    let username: Option<String> = r.try_get(4).ok().flatten();
                    let password: Option<String> = r.try_get(5).ok().flatten();
                    let raw: Option<String> = r.try_get(6).ok().flatten();
                    let url = assemble_proxy_url(protocol, host, port, username, password, raw)?;
                    Some((id, url))
                }))
            }
        }
    }

    /// Directly hydrate a scheduler topology [`ConfigSnapshot`] from PG18 (`scheduler_pools`,
    /// `scheduler_pool_members`, `proxies`) plus [`FleetSnapshotStore`] (`vms` / `api_endpoints`),
    /// synthesizing the 5 built-in virtual pools (`__virtual_{claude,codex,gemini,api,all}__`).
    /// Returns `Ok(None)` when `scheduler_pools` does not exist (`42P01`) or both DB pools and
    /// discovered backend nodes are empty.
    pub async fn load_topology_snapshot(
        &self,
        fleet: &dyn FleetSnapshotStore,
    ) -> Result<Option<ConfigSnapshot>, StoreError> {
        let StoreDatabase::Postgres(pool) = &self.db;
        let client = pool
            .get()
            .await
            .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;

        let Some(pool_rows) = query_scheduler_pool_rows(&client).await? else {
            return Ok(None);
        };

        let member_rows = match client
            .query(
                "SELECT pool_id, node_type, node_id, enabled, member_role,
                        weight_tier_override, sub_weight_override, member_order,
                        prompt_mask_override
                 FROM scheduler_pool_members
                 ORDER BY pool_id ASC, member_order ASC, node_type ASC, node_id ASC",
                &[],
            )
            .await
        {
            Ok(rows) => rows,
            Err(e) if is_pg_missing_table(&e) => Vec::new(),
            Err(e) if is_pg_undefined_column(&e) => match client
                .query(
                    "SELECT pool_id, node_type, node_id, enabled, member_role,
                            weight_tier_override, sub_weight_override, member_order,
                            NULL::text AS prompt_mask_override
                     FROM scheduler_pool_members
                     ORDER BY pool_id ASC, member_order ASC, node_type ASC, node_id ASC",
                    &[],
                )
                .await
            {
                Ok(rows) => rows,
                Err(e2) if is_pg_missing_table(&e2) => Vec::new(),
                Err(e2) => return Err(StoreError::Database(pg_err_msg(&e2))),
            },
            Err(e) => return Err(StoreError::Database(pg_err_msg(&e))),
        };

        let _proxy_states: HashMap<String, (bool, Option<String>)> = match client
            .query(
                "SELECT id, enabled, status FROM proxies WHERE deleted_at IS NULL",
                &[],
            )
            .await
        {
            Ok(rows) => rows
                .into_iter()
                .filter_map(|r| {
                    let id: String = r.try_get(0).ok()?;
                    let enabled = r.try_get::<_, i32>(1).unwrap_or(1) != 0;
                    let status = r.try_get::<_, Option<String>>(2).ok().flatten();
                    Some((id, (enabled, status)))
                })
                .collect(),
            Err(e) if is_pg_missing_table(&e) => HashMap::new(),
            Err(e) => return Err(StoreError::Database(pg_err_msg(&e))),
        };

        let mut members_by_pool: HashMap<String, Vec<PoolMemberConfig>> = HashMap::new();
        for r in member_rows {
            let pool_id: String = r.get(0);
            let raw_nt: String = r.get(1);
            let node_id: String = r.get(2);
            let Some(nt) = parse_node_type(&raw_nt) else {
                continue;
            };
            let enabled = r.try_get::<_, i32>(3).unwrap_or(1) != 0;
            let raw_role: String = r.try_get(4).unwrap_or_else(|_| "active".to_string());
            let member_role = if raw_role.trim().eq_ignore_ascii_case("standby") {
                MemberRole::Standby
            } else {
                MemberRole::Active
            };
            let weight_tier_override = r
                .try_get::<_, Option<i32>>(5)
                .ok()
                .flatten()
                .map(|v| v.clamp(1, 10) as u16);
            let sub_weight_override = r
                .try_get::<_, Option<i32>>(6)
                .ok()
                .flatten()
                .map(|v| v.clamp(1, 1000) as u32);
            let member_order = r.try_get::<_, i32>(7).unwrap_or(0);
            let prompt_mask_override = parse_prompt_mask_override(
                r.try_get::<_, Option<String>>(8).ok().flatten().as_deref(),
            );
            let node_key = CompactString::from(format!("{}:{}", nt.as_str(), node_id));
            members_by_pool
                .entry(pool_id)
                .or_default()
                .push(PoolMemberConfig {
                    node_key,
                    node_type: nt,
                    node_id: CompactString::from(node_id),
                    enabled,
                    member_role,
                    weight_tier_override,
                    sub_weight_override,
                    prompt_mask_override,
                    member_order,
                });
        }

        let mut nodes: Vec<BackendNodeConfig> = Vec::new();
        let mut claude_members: Vec<PoolMemberConfig> = Vec::new();
        let mut codex_members: Vec<PoolMemberConfig> = Vec::new();
        let mut gemini_members: Vec<PoolMemberConfig> = Vec::new();
        let mut api_members: Vec<PoolMemberConfig> = Vec::new();

        for (idx, vm) in fleet.list_vms().into_iter().enumerate() {
            let (node_type, provider, protocol) = if vm.node_key.starts_with("codex_vm:") {
                (NodeType::CodexVm, Provider::Openai, "openai")
            } else if vm.node_key.starts_with("gemini_env:") {
                (NodeType::GeminiEnv, Provider::Google, "google")
            } else {
                (NodeType::ClaudeVm, Provider::Anthropic, "anthropic")
            };
            let node_id_str = vm
                .node_key
                .split_once(':')
                .map(|(_, id)| id)
                .filter(|id| !id.is_empty())
                .unwrap_or(vm.vm_id.as_str());
            let node_id = CompactString::from(node_id_str);
            let node_key = if vm.node_key.contains(':') {
                vm.node_key.clone()
            } else {
                CompactString::from(format!("{}:{}", node_type.as_str(), node_id))
            };
            let status_lower = vm.status.trim().to_ascii_lowercase();
            let enabled = status_lower != "deleted" && status_lower != "disabled";
            let owner_id = vm
                .owner_id
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| Some(CompactString::const_new(PLATFORM_OWNER_SENTINEL)));
            let default_conc = if node_type == NodeType::GeminiEnv {
                20
            } else {
                4
            };
            nodes.push(BackendNodeConfig {
                node_key: node_key.clone(),
                node_type,
                node_id: node_id.clone(),
                provider,
                protocol: Some(CompactString::const_new(protocol)),
                owner_id,
                plan_tier: vm.plan_tier.clone(),
                weight_tier_mode: WeightTierMode::Manual,
                weight_tier: 5,
                auto_weight_tier: None,
                sub_weight: 10,
                supported_models: Vec::new(),
                capacity: NodeCapacityConfig {
                    max_concurrency: default_conc,
                    max_sessions: default_conc,
                    ..Default::default()
                },
                enabled,
                temp_unschedulable_until_ms: None,
                temp_unschedulable_reason: None,
                quota_override: None,
                model_allowlist: vm.allowed_models.clone(),
                active_hours_window: None,
                account_session_key: None,
                has_spendable_credits: None,
                codex_credits_expires_at_ms: None,
                codex_credits_balance: None,
            });
            let member = PoolMemberConfig {
                node_key,
                node_type,
                node_id,
                enabled,
                member_role: MemberRole::Active,
                weight_tier_override: None,
                sub_weight_override: None,
                prompt_mask_override: None,
                member_order: idx as i32,
            };
            match node_type {
                NodeType::ClaudeVm => claude_members.push(member),
                NodeType::CodexVm => codex_members.push(member),
                NodeType::GeminiEnv => gemini_members.push(member),
                NodeType::ApiEndpoint => api_members.push(member),
            }
        }

        for (idx, ep) in fleet.list_api_endpoints().into_iter().enumerate() {
            if ep.id.trim().is_empty() {
                continue;
            }
            let node_id = ep.id.clone();
            let node_key = if ep.node_key.contains(':') {
                ep.node_key.clone()
            } else {
                CompactString::from(format!("{}:{}", NodeType::ApiEndpoint.as_str(), node_id))
            };
            let (provider, proto_str) = normalize_endpoint_provider_and_protocol(&ep.protocol);
            let mut models_set: HashSet<String> = HashSet::new();
            for m in ep.model_aliases.keys().chain(ep.model_map.keys()) {
                let trimmed = m.trim();
                if !trimmed.is_empty() {
                    models_set.insert(trimmed.to_string());
                }
            }
            let mut supported_models: Vec<CompactString> =
                models_set.into_iter().map(CompactString::from).collect();
            supported_models.sort();

            nodes.push(BackendNodeConfig {
                node_key: node_key.clone(),
                node_type: NodeType::ApiEndpoint,
                node_id: node_id.clone(),
                provider,
                protocol: Some(CompactString::const_new(proto_str)),
                owner_id: Some(CompactString::const_new(PLATFORM_OWNER_SENTINEL)),
                plan_tier: Some(CompactString::const_new("payg")),
                weight_tier_mode: WeightTierMode::Manual,
                weight_tier: 5,
                auto_weight_tier: None,
                sub_weight: 10,
                supported_models,
                capacity: NodeCapacityConfig {
                    max_concurrency: 20,
                    max_sessions: 20,
                    ..Default::default()
                },
                enabled: ep.enabled,
                temp_unschedulable_until_ms: None,
                temp_unschedulable_reason: None,
                quota_override: None,
                model_allowlist: Vec::new(),
                active_hours_window: None,
                account_session_key: None,
                has_spendable_credits: None,
                codex_credits_expires_at_ms: None,
                codex_credits_balance: None,
            });
            api_members.push(PoolMemberConfig {
                node_key,
                node_type: NodeType::ApiEndpoint,
                node_id,
                enabled: ep.enabled,
                member_role: MemberRole::Active,
                weight_tier_override: None,
                sub_weight_override: None,
                prompt_mask_override: None,
                member_order: idx as i32,
            });
        }

        if pool_rows.is_empty() && nodes.is_empty() {
            return Ok(None);
        }

        let routing_snap = fleet.routing();
        let routing_strategies = resolve_routing_strategies(&routing_snap.raw);

        let mut pools: Vec<PoolConfig> = Vec::with_capacity(pool_rows.len() + 5);
        let mut pools_by_id: HashSet<String> = HashSet::with_capacity(pool_rows.len() + 5);
        let mut trusted_downgrade_pool_ids: Vec<PoolId> = Vec::new();

        for r in pool_rows {
            let id: String = r.get(0);
            let slug: String = r.get(1);
            let name: String = r.get(2);
            let enabled = r.try_get::<_, i32>(3).unwrap_or(1) != 0;
            let exclusive_members = r.try_get::<_, i32>(4).unwrap_or(0) != 0;
            let raw_scope: String = r.get(5);
            let provider_scope = parse_provider_scope(&raw_scope);
            let main_pool = MainPoolKind::from_provider_scope(provider_scope);
            let raw_tags: String = r.get(6);
            let plan_tags = parse_json_string_list(&raw_tags)
                .into_iter()
                .map(CompactString::from)
                .collect();
            let raw_role: String = r.get(7);
            let pool_role = parse_pool_role(&raw_role);
            let sort_order = r.try_get::<_, i32>(8).unwrap_or(0);
            let fallback_pool_id = r
                .try_get::<_, Option<String>>(9)
                .ok()
                .flatten()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .map(PoolId::from);
            let allow_cross_prompt_fallback = r.try_get::<_, i32>(10).unwrap_or(0) != 0;
            let raw_strategy: String = r.get(11);
            let raw_sq_max = r.try_get::<_, i32>(12).unwrap_or(16);
            let raw_sq_timeout = r.try_get::<_, i32>(13).unwrap_or(60_000);
            let raw_q_wait = r.try_get::<_, i32>(14).unwrap_or(15_000);
            let raw_q_max = r.try_get::<_, i32>(15).unwrap_or(50);
            let machine_sticky_enabled = r.try_get::<_, i32>(16).unwrap_or(1) != 0;
            let raw_m_ttl = r.try_get::<_, i32>(17).unwrap_or(604_800);
            let session_sticky_enabled = r.try_get::<_, i32>(18).unwrap_or(1) != 0;
            let raw_s_ttl = r.try_get::<_, i32>(19).unwrap_or(86_400);
            let raw_busy_wait = r.try_get::<_, i32>(20).unwrap_or(0);
            let raw_overflow: String = r.get(21);
            let raw_prompt_mode: String = r.get(22);
            let raw_prompt_preset: String = r.get(23);
            let system_prompt_text: String = r.get(24);
            let raw_client_policy: String = r.get(25);
            let raw_jev: String = r.get(26);
            let raw_caps: String = r.try_get(27).unwrap_or_else(|_| "[]".to_string());
            let raw_allowed_models: String = r.try_get(28).unwrap_or_default();
            let raw_prompt_mask_mode: String =
                r.try_get(29).unwrap_or_else(|_| "inherit".to_string());

            let raw_idle_first: Option<i32> = r.try_get::<_, Option<i32>>(30).ok().flatten();

            let members = members_by_pool.remove(&id).unwrap_or_default();
            let unbound_idle_first_window_seconds = resolve_db_pool_idle_first_window_seconds(
                raw_idle_first,
                routing_strategies.idle_first_window_seconds,
            );
            let pool_id = PoolId::from(id.as_str());
            if enabled && pool_role == PoolRole::Downgrade {
                trusted_downgrade_pool_ids.push(pool_id.clone());
            }
            pools_by_id.insert(id.clone());
            pools.push(PoolConfig {
                id: pool_id,
                slug: CompactString::from(if slug.is_empty() {
                    id.as_str()
                } else {
                    slug.as_str()
                }),
                name: CompactString::from(if name.is_empty() {
                    id.as_str()
                } else {
                    name.as_str()
                }),
                enabled,
                exclusive_members,
                provider_scope,
                main_pool,
                plan_tags,
                pool_role,
                sort_order,
                fallback_pool_id,
                allow_cross_prompt_fallback,
                intra_tier_strategy: resolve_db_pool_intra_tier_strategy(
                    &raw_strategy,
                    provider_scope,
                    routing_strategies,
                ),
                session_queue_max: raw_sq_max.clamp(1, 128) as u32,
                session_queue_timeout_ms: raw_sq_timeout.clamp(1_000, 300_000) as u64,
                queue_wait_ms: raw_q_wait.clamp(0, 600_000) as u64,
                recovery_wait_ms: scheduler_proto::default_recovery_wait_ms(),
                queue_max: raw_q_max.clamp(1, 999) as u32,
                slot_switch_enqueue_buffer_ms:
                    scheduler_proto::default_slot_switch_enqueue_buffer_ms(),
                sticky_max_waiting: scheduler_proto::default_sticky_max_waiting(),
                sticky_escape_enabled: scheduler_proto::default_sticky_escape_enabled(),
                sticky_escape_ttft_ms: scheduler_proto::default_sticky_escape_ttft_ms(),
                sticky_escape_error_rate: scheduler_proto::default_sticky_escape_error_rate(),
                sticky_escape_cooldown_ms: scheduler_proto::default_sticky_escape_cooldown_ms(),
                machine_sticky_enabled,
                machine_ttl_seconds: raw_m_ttl.clamp(60, 2_592_000) as u64,
                session_sticky_enabled,
                session_ttl_seconds: raw_s_ttl.clamp(60, 604_800) as u64,
                session_busy_wait_ms: raw_busy_wait.clamp(0, 30_000) as u64,
                session_overflow_policy: parse_session_overflow_policy(&raw_overflow),
                unbound_idle_first_window_seconds,
                system_prompt_mode: parse_system_prompt_mode(&raw_prompt_mode, provider_scope),
                system_prompt_preset: CompactString::from(if raw_prompt_preset.is_empty() {
                    "official_full"
                } else {
                    raw_prompt_preset.as_str()
                }),
                system_prompt_text,
                client_system_policy: parse_client_system_policy(&raw_client_policy),
                jev_profile: parse_jev_profile(&raw_jev),
                required_runtime_capabilities: parse_json_string_list(&raw_caps),
                image_model_rules_invalid: !crate::topology_inputs::valid_pool_model_rules(
                    &raw_allowed_models,
                ),
                allowed_models: parse_json_string_list(&raw_allowed_models)
                    .into_iter()
                    .map(CompactString::from)
                    .collect(),
                prompt_mask_mode: parse_prompt_mask_mode(&raw_prompt_mask_mode),
                members,
            });
        }

        let all_members: Vec<PoolMemberConfig> = claude_members
            .iter()
            .chain(codex_members.iter())
            .chain(gemini_members.iter())
            .chain(api_members.iter())
            .cloned()
            .collect();

        // Use the same virtual pool policy during PG startup and control-plane refresh.
        let virtual_pools = vm2_schedcfg::pools::VirtualCfg::from_routing(&routing_snap.raw)
            .virtual_pools(vec![], vec![], vec![], vec![]);
        for value in virtual_pools {
            let mut vp: PoolConfig = serde_json::from_value(value)
                .map_err(|e| StoreError::Database(format!("invalid virtual pool settings: {e}")))?;
            vp.members = match vp.provider_scope {
                ProviderScope::Anthropic => claude_members.clone(),
                ProviderScope::Openai => codex_members.clone(),
                ProviderScope::Google => gemini_members.clone(),
                ProviderScope::Api => api_members.clone(),
                ProviderScope::Mixed => all_members.clone(),
            };
            if !pools_by_id.contains(vp.id.as_str()) {
                pools_by_id.insert(vp.id.to_string());
                pools.push(vp);
            }
        }

        let global_prompt_policy = resolve_global_prompt_policy_from_routing(&routing_snap.raw);
        let credential_health = resolve_credential_health_policy_from_routing(&routing_snap.raw);

        Ok(Some(ConfigSnapshot {
            config_version: 0,
            global_prompt_policy,
            trusted_downgrade_pool_ids,
            pools,
            nodes,
            gemini_turn_bindings: Default::default(),
            codex_grant_versions: Default::default(),
            codex_quota: Default::default(),
            anthropic_quota: None,
            credential_health,
        }))
    }
}

fn is_pg_missing_table(err: &tokio_postgres::Error) -> bool {
    err.as_db_error()
        .is_some_and(|db| db.code().code() == "42P01")
}

fn is_pg_undefined_column(err: &tokio_postgres::Error) -> bool {
    err.as_db_error()
        .is_some_and(|db| db.code().code() == "42703")
}

fn pg_err_msg(err: &tokio_postgres::Error) -> String {
    err.as_db_error()
        .map(|db| db.to_string())
        .unwrap_or_else(|| err.to_string())
}

fn parse_json_string_list(raw: &str) -> Vec<String> {
    serde_json::from_str::<Vec<Value>>(raw)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty())
        .collect()
}

fn normalize_endpoint_provider_and_protocol(raw: &str) -> (Provider, &'static str) {
    match raw.trim().to_ascii_lowercase().as_str() {
        "anthropic" | "claude" => (Provider::Anthropic, "anthropic"),
        "openai" | "codex" => (Provider::Openai, "openai"),
        "google" | "gemini" => (Provider::Google, "google"),
        _ => (Provider::ApiCustom, "api_custom"),
    }
}

fn parse_provider_scope(raw: &str) -> ProviderScope {
    match raw.trim().to_ascii_lowercase().as_str() {
        "anthropic" | "claude" => ProviderScope::Anthropic,
        "openai" | "codex" => ProviderScope::Openai,
        "google" | "gemini" => ProviderScope::Google,
        "api" => ProviderScope::Api,
        _ => ProviderScope::Mixed,
    }
}

fn parse_pool_role(raw: &str) -> PoolRole {
    match raw.trim().to_ascii_lowercase().as_str() {
        "primary" => PoolRole::Primary,
        "overflow" => PoolRole::Overflow,
        "downgrade" => PoolRole::Downgrade,
        "dedicated" => PoolRole::Dedicated,
        _ => PoolRole::Standard,
    }
}

async fn query_scheduler_pool_rows(
    client: &tokio_postgres::Client,
) -> Result<Option<Vec<tokio_postgres::Row>>, StoreError> {
    const OPTIONAL_TAILS: [(&str, &str, &str); 4] = [
        (
            "required_runtime_capabilities_json",
            "allowed_models_json",
            "prompt_mask_mode",
        ),
        (
            "required_runtime_capabilities_json",
            "allowed_models_json",
            "'inherit'::text AS prompt_mask_mode",
        ),
        (
            "required_runtime_capabilities_json",
            "'[]'::text AS allowed_models_json",
            "'inherit'::text AS prompt_mask_mode",
        ),
        (
            "'[]'::text AS required_runtime_capabilities_json",
            "'[]'::text AS allowed_models_json",
            "'inherit'::text AS prompt_mask_mode",
        ),
    ];
    for (caps_col, models_col, mask_col) in OPTIONAL_TAILS {
        for idle_col in [
            "unbound_idle_first_window_seconds",
            "NULL::integer AS unbound_idle_first_window_seconds",
        ] {
            let sql = format!(
                "SELECT id, slug, name, enabled, exclusive_members, provider_scope, plan_tags_json,
                        pool_role, sort_order, fallback_pool_id, allow_cross_prompt_fallback,
                        intra_tier_strategy, session_queue_max, session_queue_timeout_ms,
                        queue_wait_ms, queue_max, machine_sticky_enabled, machine_ttl_seconds,
                        session_sticky_enabled, session_ttl_seconds, session_busy_wait_ms,
                        session_overflow_policy, system_prompt_mode, system_prompt_preset,
                        system_prompt_text, client_system_policy, jev_profile,
                        {caps_col}, {models_col}, {mask_col}, {idle_col}
                 FROM scheduler_pools
                 ORDER BY sort_order ASC, id ASC"
            );
            match client.query(&sql, &[]).await {
                Ok(rows) => return Ok(Some(rows)),
                Err(e) if is_pg_missing_table(&e) => return Ok(None),
                Err(e) if is_pg_undefined_column(&e) => continue,
                Err(e) => return Err(StoreError::Database(pg_err_msg(&e))),
            }
        }
    }
    Err(StoreError::Database(
        "scheduler_pools schema incompatible with all column fallbacks".to_string(),
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ResolvedRoutingStrategies {
    global: IntraTierStrategy,
    codex: IntraTierStrategy,
    gemini: IntraTierStrategy,
    idle_first_window_seconds: u64,
}

fn parse_main_pool_strategy(raw: Option<&Value>) -> Option<IntraTierStrategy> {
    let s = raw.and_then(Value::as_str)?.trim().to_ascii_lowercase();
    match s.as_str() {
        "fill" => Some(IntraTierStrategy::Fill),
        "cache_first" | "cache-first" => Some(IntraTierStrategy::CacheFirst),
        "balanced" | "least_inflight_swrr" | "round_robin" => Some(IntraTierStrategy::Balanced),
        _ => None,
    }
}

fn resolve_routing_strategies(routing: &Value) -> ResolvedRoutingStrategies {
    let global = parse_main_pool_strategy(routing.pointer("/pool/strategy"))
        .unwrap_or(IntraTierStrategy::Balanced);
    let codex = parse_main_pool_strategy(routing.pointer("/codex/pool/strategy")).unwrap_or(global);
    let gemini =
        parse_main_pool_strategy(routing.pointer("/gemini/pool/strategy")).unwrap_or(global);
    let idle_first_window_seconds = routing
        .pointer("/pool/unbound_idle_first_window_seconds")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .map(|v| v.round().clamp(0.0, 86_400.0) as u64)
        .unwrap_or(300);
    ResolvedRoutingStrategies {
        global,
        codex,
        gemini,
        idle_first_window_seconds,
    }
}

fn resolve_db_pool_intra_tier_strategy(
    raw: &str,
    scope: ProviderScope,
    strategies: ResolvedRoutingStrategies,
) -> IntraTierStrategy {
    let normalized = raw.trim().to_ascii_lowercase();
    if normalized.is_empty() || normalized == "inherit" {
        return match scope {
            ProviderScope::Openai => strategies.codex,
            ProviderScope::Google => strategies.gemini,
            ProviderScope::Anthropic | ProviderScope::Api | ProviderScope::Mixed => {
                strategies.global
            }
        };
    }
    parse_intra_tier_strategy(raw)
}

fn parse_intra_tier_strategy(raw: &str) -> IntraTierStrategy {
    match raw.trim().to_ascii_lowercase().as_str() {
        "fill" => IntraTierStrategy::Fill,
        "cache_first" | "cache-first" => IntraTierStrategy::CacheFirst,
        "ordered" => IntraTierStrategy::Ordered,
        "least_inflight_swrr" => IntraTierStrategy::LeastInflightSwrr,
        _ => IntraTierStrategy::Balanced,
    }
}

fn resolve_db_pool_idle_first_window_seconds(
    raw_override: Option<i32>,
    global_idle_first_window_seconds: u64,
) -> u64 {
    raw_override
        .map(|secs| secs.clamp(0, 86_400) as u64)
        .unwrap_or(global_idle_first_window_seconds)
}

fn parse_session_overflow_policy(raw: &str) -> SessionOverflowPolicy {
    match raw.trim().to_ascii_lowercase().as_str() {
        "wait_then_spill" => SessionOverflowPolicy::WaitThenSpill,
        "strict" => SessionOverflowPolicy::Strict,
        _ => SessionOverflowPolicy::SpillImmediately,
    }
}

fn parse_system_prompt_mode(raw: &str, scope: ProviderScope) -> SystemPromptMode {
    match raw.trim().to_ascii_lowercase().as_str() {
        "official" => SystemPromptMode::Official,
        "zero_inject" => SystemPromptMode::ZeroInject,
        "override" => SystemPromptMode::Override,
        "append" => SystemPromptMode::Append,
        "passthrough" => SystemPromptMode::Passthrough,
        "inherit_global" => SystemPromptMode::InheritGlobal,
        "custom" => SystemPromptMode::Custom,
        _ => match scope {
            ProviderScope::Openai | ProviderScope::Google => SystemPromptMode::Passthrough,
            _ => SystemPromptMode::InheritGlobal,
        },
    }
}

/// Mirror `resolveGlobalPromptPolicy` (`src/lib/scheduler/scheduler-runtime.mjs`) so direct
/// PG18 snapshot hydration preserves `/system` global prompt settings (`persona_preset` >
/// `persona_inject` > `crag_persona_preset`) instead of falling back to `Default::default()`.
pub fn resolve_global_prompt_policy_from_routing(routing: &Value) -> GlobalPromptPolicy {
    let compat = routing.get("compatibility");
    let read_str = |key: &str| {
        compat
            .and_then(|c| c.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase)
    };
    let map_token = |raw: &str| -> GlobalPromptPolicy {
        match raw {
            "none" | "off" | "passthrough" => GlobalPromptPolicy {
                mode: SystemPromptMode::Passthrough,
                preset: CompactString::const_new(""),
                text: String::new(),
                client_system_policy: ClientSystemPolicy::PrependPool,
            },
            "zero" | "zero_inject" => GlobalPromptPolicy {
                mode: SystemPromptMode::ZeroInject,
                preset: CompactString::const_new("zero"),
                text: String::new(),
                client_system_policy: ClientSystemPolicy::PrependPool,
            },
            "custom" => GlobalPromptPolicy {
                mode: SystemPromptMode::Custom,
                preset: CompactString::const_new("custom"),
                text: String::new(),
                client_system_policy: ClientSystemPolicy::PrependPool,
            },
            "official" => GlobalPromptPolicy {
                mode: SystemPromptMode::Official,
                preset: CompactString::const_new("official"),
                text: String::new(),
                client_system_policy: ClientSystemPolicy::PrependPool,
            },
            _ => GlobalPromptPolicy {
                mode: SystemPromptMode::Official,
                preset: CompactString::const_new("official_full"),
                text: String::new(),
                client_system_policy: ClientSystemPolicy::PrependPool,
            },
        }
    };
    if let Some(raw) = read_str("persona_preset") {
        return map_token(&raw);
    }
    if let Some(raw) = read_str("persona_inject") {
        return map_token(&raw);
    }
    if let Some(raw) = read_str("crag_persona_preset") {
        return map_token(&raw);
    }
    GlobalPromptPolicy {
        mode: SystemPromptMode::Official,
        preset: CompactString::const_new("official_full"),
        text: String::new(),
        client_system_policy: ClientSystemPolicy::PrependPool,
    }
}

/// Mirror `normalizeCredentialHealthPolicy` (`src/lib/scheduler/scheduler-runtime.mjs`) so direct
/// PG18 snapshot hydration respects explicit `routing.credential_health` overrides (`off` | `shadow` |
/// `enforce`) while defaulting omitted or unrecognized values to `Enforce`.
pub fn resolve_credential_health_policy_from_routing(routing: &Value) -> CredentialHealthPolicy {
    let raw = routing.get("credential_health").and_then(Value::as_object);
    let parse_mode = |key: &str| -> CredentialHealthMode {
        match raw
            .and_then(|m| m.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("off") => CredentialHealthMode::Off,
            Some("shadow") => CredentialHealthMode::Shadow,
            _ => CredentialHealthMode::Enforce,
        }
    };
    CredentialHealthPolicy {
        claude: parse_mode("claude"),
        codex: parse_mode("codex"),
        gemini: parse_mode("gemini"),
    }
}

fn parse_client_system_policy(raw: &str) -> ClientSystemPolicy {
    match raw.trim().to_ascii_lowercase().as_str() {
        "append_pool" => ClientSystemPolicy::AppendPool,
        "replace_client" => ClientSystemPolicy::ReplaceClient,
        _ => ClientSystemPolicy::PrependPool,
    }
}

fn parse_prompt_mask_mode(raw: &str) -> PromptMaskMode {
    match raw.trim().to_ascii_lowercase().as_str() {
        "on" => PromptMaskMode::On,
        "off" => PromptMaskMode::Off,
        _ => PromptMaskMode::Inherit,
    }
}

fn parse_prompt_mask_override(raw: Option<&str>) -> Option<PromptMaskMode> {
    match raw?.trim().to_ascii_lowercase().as_str() {
        "on" => Some(PromptMaskMode::On),
        "off" => Some(PromptMaskMode::Off),
        "inherit" => Some(PromptMaskMode::Inherit),
        _ => None,
    }
}

fn parse_jev_profile(raw: &str) -> JevProfile {
    match raw.trim().to_ascii_lowercase().as_str() {
        "enforce" => JevProfile::Enforce,
        "downgrade_only" => JevProfile::DowngradeOnly,
        "bypass_trusted" => JevProfile::BypassTrusted,
        _ => JevProfile::InheritGlobal,
    }
}

fn sticky_scope_str(scope: StickyScopeKind) -> &'static str {
    match scope {
        StickyScopeKind::Session => "session",
        StickyScopeKind::Machine => "machine",
    }
}

fn parse_sticky_scope(raw: &str) -> Option<StickyScopeKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "session" => Some(StickyScopeKind::Session),
        "machine" => Some(StickyScopeKind::Machine),
        _ => None,
    }
}

fn parse_model_family(raw: &str) -> Option<ModelFamily> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "claude" | "anthropic" => Some(ModelFamily::Claude),
        "openai" | "codex" => Some(ModelFamily::Openai),
        "gemini" | "google" => Some(ModelFamily::Gemini),
        "other" => Some(ModelFamily::Other),
        _ => None,
    }
}

fn parse_node_type(raw: &str) -> Option<NodeType> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "claude_vm" => Some(NodeType::ClaudeVm),
        "codex_vm" => Some(NodeType::CodexVm),
        "gemini_env" => Some(NodeType::GeminiEnv),
        "api_endpoint" => Some(NodeType::ApiEndpoint),
        _ => None,
    }
}

fn parse_node_key(node_key: &str) -> Option<(&str, &str)> {
    let (nt, nid) = node_key.split_once(':')?;
    if nt.is_empty() || nid.is_empty() {
        return None;
    }
    Some((nt, nid))
}

#[allow(clippy::too_many_arguments)]
fn decode_sticky_row(
    scope_kind: &str,
    pool_id: &str,
    model_family: &str,
    identity_id: &str,
    node_type: &str,
    node_id: &str,
    machine_id: Option<String>,
    stood_in: bool,
    bound_at_ms: i64,
    last_seen_ms: i64,
    expires_at_ms: i64,
    hits: i64,
    generation: i64,
    is_primary: bool,
    idle_since_ms: Option<i64>,
    api_key_id: String,
    stand_in_node: Option<String>,
    held_until_ms: Option<i64>,
    raw_session_id: Option<String>,
    root_session_id: Option<String>,
) -> Option<StickyBindingDto> {
    let scope = parse_sticky_scope(scope_kind)?;
    let family = parse_model_family(model_family)?;
    let nt = parse_node_type(node_type)?;
    Some(StickyBindingDto {
        stand_in_node: stand_in_node.map(Into::into),
        is_primary,
        raw_session_id: raw_session_id.map(Into::into),
        root_session_id: root_session_id.map(Into::into),
        held_until_ms: held_until_ms.map(|v| v.max(0) as u64),
        idle_since_ms: idle_since_ms.map(|v| v.max(0) as u64),
        api_key_id: api_key_id.into(),
        scope_kind: scope,
        pool_id: CompactString::from(pool_id),
        model_family: family,
        identity_id: CompactString::from(identity_id),
        node_key: CompactString::from(format!("{}:{}", nt.as_str(), node_id)),
        node_type: nt,
        node_id: CompactString::from(node_id),
        machine_id: machine_id.map(CompactString::from),
        stood_in,
        bound_at_ms: bound_at_ms.max(0) as u64,
        last_seen_ms: last_seen_ms.max(0) as u64,
        expires_at_ms: expires_at_ms.max(0) as u64,
        hits: hits.max(0) as u64,
        generation: generation.max(1) as u64,
    })
}

fn decode_penalty_row(
    node_type: &str,
    node_id: &str,
    model_scope: &str,
    reason: &str,
    cooldown_until_ms: i64,
    ladder_step: i64,
    now_ms: u64,
) -> Option<NodePenaltyDto> {
    let nt = parse_node_type(node_type)?;
    let until = cooldown_until_ms.max(0) as u64;
    Some(NodePenaltyDto {
        codex_grant: Default::default(),
        node_key: CompactString::from(format!("{}:{}", nt.as_str(), node_id)),
        node_type: nt,
        node_id: CompactString::from(node_id),
        model_scope: CompactString::from(if model_scope.trim().is_empty() {
            "*"
        } else {
            model_scope
        }),
        reason: CompactString::from(reason),
        cooldown_until_ms: until,
        ladder_step: ladder_step.max(0) as u32,
        permanent: until >= PERMANENT_PENALTY_THRESHOLD_MS,
        updated_at_ms: now_ms,
    })
}

fn parse_and_filter_watermarks(raw: Option<&Value>, now_ms: u64) -> Vec<StickyResetWatermarkDto> {
    let Some(arr) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        // This parser also runs during read-modify-write. Trimming a key here
        // would move an existing reset onto a different identifier.
        let Some(scope_key) = obj
            .get("scope_key")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        else {
            continue;
        };
        let reset_gen = obj
            .get("reset_generation")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if reset_gen == 0 {
            continue;
        }
        let updated_at_ms = obj
            .get("updated_at_ms")
            .and_then(Value::as_u64)
            .unwrap_or(now_ms);
        if now_ms.saturating_sub(updated_at_ms) > RESET_WATERMARKS_TTL_MS {
            continue;
        }
        out.push(StickyResetWatermarkDto {
            scope_key: CompactString::from(scope_key),
            reset_generation: reset_gen,
            updated_at_ms,
        });
    }
    out
}

fn merge_reset_watermarks(
    existing: &[StickyResetWatermarkDto],
    incoming: &[StickyResetWatermarkDto],
    now_ms: u64,
) -> Vec<StickyResetWatermarkDto> {
    let mut by_key: BTreeMap<CompactString, StickyResetWatermarkDto> = BTreeMap::new();
    for item in existing.iter().chain(incoming.iter()) {
        if item.scope_key.is_empty()
            || item.reset_generation == 0
            || now_ms.saturating_sub(item.updated_at_ms) > RESET_WATERMARKS_TTL_MS
        {
            continue;
        }
        by_key
            .entry(item.scope_key.clone())
            .and_modify(|prev| {
                prev.reset_generation = prev.reset_generation.max(item.reset_generation);
                prev.updated_at_ms = prev.updated_at_ms.max(item.updated_at_ms);
            })
            .or_insert_with(|| item.clone());
    }
    let mut merged: Vec<StickyResetWatermarkDto> = by_key.into_values().collect();
    merged.sort_by(|a, b| b.updated_at_ms.cmp(&a.updated_at_ms));
    merged.truncate(RESET_WATERMARKS_MAX_ENTRIES);
    merged
}

fn is_local_direct_proxy(proxy_id: &str, protocol: Option<&str>, host: Option<&str>) -> bool {
    let pid = proxy_id.trim();
    if pid.eq_ignore_ascii_case("px-local")
        || pid
            .get(..9)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("px-local-"))
    {
        return true;
    }
    if protocol
        .map(str::trim)
        .is_some_and(|p| p.eq_ignore_ascii_case("local"))
    {
        return true;
    }
    host.map(str::trim)
        .is_some_and(|h| h.eq_ignore_ascii_case("local"))
}

fn assemble_proxy_url(
    protocol: Option<String>,
    host: Option<String>,
    port: Option<i32>,
    username: Option<String>,
    password: Option<String>,
    raw: Option<String>,
) -> Option<String> {
    if let Some(h) = host.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(p) = port.filter(|&p| (1..=65535).contains(&p)) {
            let proto_raw = protocol
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("socks5")
                .to_ascii_lowercase();
            let scheme = match proto_raw.as_str() {
                "socks5" | "socks" => "socks5h",
                "socks5h" | "http" | "https" => proto_raw.as_str(),
                _ => "socks5h",
            };
            let formatted_host = if h.contains(':') && !h.starts_with('[') {
                format!("[{h}]")
            } else {
                h.to_owned()
            };
            if let Ok(mut parsed) = url::Url::parse(&format!("{scheme}://{formatted_host}:{p}")) {
                if let Some(u) = username.as_deref().filter(|s| !s.is_empty()) {
                    let _ = parsed.set_username(u);
                    if let Some(pw) = password.as_deref() {
                        let _ = parsed.set_password(Some(pw));
                    }
                }
                return Some(parsed.to_string());
            }
        }
    }
    let raw_trimmed = raw.as_deref()?.trim();
    if raw_trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = raw_trimmed.strip_prefix("socks5://") {
        return Some(format!("socks5h://{rest}"));
    }
    Some(raw_trimmed.to_owned())
}

#[cfg(test)]
mod strategy_resolution_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn routing_strategies_and_db_inherit_resolve_without_hardcoded_balanced() {
        let routing = json!({
            "pool": {
                "strategy": "cache_first",
                "unbound_idle_first_window_seconds": 120
            },
            "codex": { "pool": { "strategy": "fill" } },
            "gemini": { "pool": { "strategy": null } }
        });
        let resolved = resolve_routing_strategies(&routing);
        assert_eq!(resolved.global, IntraTierStrategy::CacheFirst);
        assert_eq!(resolved.codex, IntraTierStrategy::Fill);
        assert_eq!(resolved.gemini, IntraTierStrategy::CacheFirst);
        assert_eq!(resolved.idle_first_window_seconds, 120);

        // Inherited DB pools resolve per scope.
        assert_eq!(
            resolve_db_pool_intra_tier_strategy("inherit", ProviderScope::Anthropic, resolved),
            IntraTierStrategy::CacheFirst
        );
        assert_eq!(
            resolve_db_pool_intra_tier_strategy("INHERIT", ProviderScope::Openai, resolved),
            IntraTierStrategy::Fill
        );
        assert_eq!(
            resolve_db_pool_intra_tier_strategy("", ProviderScope::Google, resolved),
            IntraTierStrategy::CacheFirst
        );
        assert_eq!(
            resolve_db_pool_intra_tier_strategy("inherit", ProviderScope::Mixed, resolved),
            IntraTierStrategy::CacheFirst
        );

        // Explicit DB pool strategies stay untouched.
        assert_eq!(
            resolve_db_pool_intra_tier_strategy("ordered", ProviderScope::Anthropic, resolved),
            IntraTierStrategy::Ordered
        );
        assert_eq!(
            resolve_db_pool_intra_tier_strategy(
                "least_inflight_swrr",
                ProviderScope::Openai,
                resolved
            ),
            IntraTierStrategy::LeastInflightSwrr
        );
        assert_eq!(
            resolve_db_pool_intra_tier_strategy("fill", ProviderScope::Google, resolved),
            IntraTierStrategy::Fill
        );

        // Every provider inherits the global window unless explicitly overridden.
        for (value, expected) in [
            (Some(450), 450),
            (Some(0), 0),
            (Some(999_999), 86_400),
            (None, 120),
        ] {
            assert_eq!(
                resolve_db_pool_idle_first_window_seconds(value, 120),
                expected
            );
        }
    }
}
