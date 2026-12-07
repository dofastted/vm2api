//! Native Rust scheduler persistence & metadata snapshot store (1.4 closure).
//!
//! Aligned 1:1 with `src/lib/scheduler/scheduler-runtime.mjs` (`persistDrainBatchToPg` /
//! `#persistDrainBatch` / `saveResetWatermarks*`), `src/lib/db/repos/scheduler-pools-repo.mjs`,
//! `src/lib/db/repos/settings-repo.mjs`, and `src/lib/db/repos/cluster-nodes-repo.mjs`:
//! - Dual-engine PostgreSQL 18 (`UNNEST` inside a transaction) and SQLite (`BEGIN IMMEDIATE`).
//! - Persists `scheduler_sticky_bindings` (13 cols), `scheduler_node_penalties` (7 cols), and
//!   `settings['scheduler_sticky_reset_watermarks']` (7d TTL, max 4096 entries).
//! - Reads `settings['model_price_overrides']` & `settings['price_catalog_modelsdev']` for
//!   3-layer `PriceCatalog` hot-reload, and `cluster_node_direct_links` for `ClusterDirectDialer`.

use crate::auth::{current_time_ms, ms_to_iso};
use crate::db::StoreDatabase;
use crate::error::StoreError;
use compact_str::CompactString;
use scheduler_proto::{
    DrainResponse, ModelFamily, NodePenaltyDto, NodeType, StickyBindingDto,
    StickyResetWatermarkDto, StickyScopeKind,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

pub const PERMANENT_PENALTY_THRESHOLD_MS: u64 = 8_000_000_000_000_000;
pub const RESET_WATERMARKS_SETTING_KEY: &str = "scheduler_sticky_reset_watermarks";
pub const RESET_WATERMARKS_TTL_MS: u64 = 7 * 24 * 60 * 60 * 1000;
pub const RESET_WATERMARKS_MAX_ENTRIES: usize = 4_096;
pub const SETTINGS_KEY_PRICE_OVERRIDES: &str = "model_price_overrides";
pub const SETTINGS_KEY_MODELS_DEV: &str = "price_catalog_modelsdev";

/// Raw row loaded from `cluster_node_direct_links`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ClusterDirectLinkDbRow {
    pub node_id: String,
    pub address: String,
    pub port: u16,
    pub raw_token: String,
    pub cert_sha256: Option<String>,
}

/// Dual-engine persistence layer for scheduler sticky bindings, node penalties,
/// reset watermarks, pricing settings, and cluster direct-link targets.
pub struct SchedulerPersistenceStore {
    db: StoreDatabase,
}

impl SchedulerPersistenceStore {
    pub fn new(db: StoreDatabase) -> Self {
        Self { db }
    }

    pub fn db(&self) -> &StoreDatabase {
        &self.db
    }

    /// Load all unexpired `scheduler_sticky_bindings` rows (gracefully empty if table is absent).
    pub async fn load_active_sticky_bindings(
        &self,
        now_ms: u64,
    ) -> Result<Vec<StickyBindingDto>, StoreError> {
        let now_i64 = now_ms as i64;
        match &self.db {
            StoreDatabase::Sqlite(sqlite) => {
                sqlite
                    .read(move |conn| {
                        let exists: i64 = conn
                            .query_row(
                                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'scheduler_sticky_bindings'",
                                [],
                                |r| r.get(0),
                            )
                            .unwrap_or(0);
                        if exists == 0 {
                            return Ok(Vec::new());
                        }
                        let mut stmt = conn
                            .prepare(
                                "SELECT scope_kind, pool_id, model_family, identity_id, node_type, node_id,
                                        machine_id, stood_in, bound_at_ms, last_seen_ms, expires_at_ms, hits, generation
                                 FROM scheduler_sticky_bindings
                                 WHERE expires_at_ms > ?1
                                 ORDER BY scope_kind, pool_id, model_family, identity_id",
                            )
                            .map_err(|e| StoreError::Database(e.to_string()))?;
                        let rows = stmt
                            .query_map([now_i64], |r| {
                                Ok((
                                    r.get::<_, String>(0)?,
                                    r.get::<_, String>(1)?,
                                    r.get::<_, String>(2)?,
                                    r.get::<_, String>(3)?,
                                    r.get::<_, String>(4)?,
                                    r.get::<_, String>(5)?,
                                    r.get::<_, Option<String>>(6)?,
                                    r.get::<_, i64>(7).unwrap_or(0),
                                    r.get::<_, i64>(8).unwrap_or(0),
                                    r.get::<_, i64>(9).unwrap_or(0),
                                    r.get::<_, i64>(10).unwrap_or(0),
                                    r.get::<_, i64>(11).unwrap_or(0),
                                    r.get::<_, i64>(12).unwrap_or(1),
                                ))
                            })
                            .map_err(|e| StoreError::Database(e.to_string()))?;
                        let mut out = Vec::new();
                        for row in rows {
                            let (
                                scope_kind,
                                pool_id,
                                model_family,
                                identity_id,
                                node_type,
                                node_id,
                                machine_id,
                                stood_in,
                                bound_at_ms,
                                last_seen_ms,
                                expires_at_ms,
                                hits,
                                generation,
                            ) = row.map_err(|e| StoreError::Database(e.to_string()))?;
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
                            ) {
                                out.push(dto);
                            }
                        }
                        Ok(out)
                    })
                    .await
            }
            StoreDatabase::Postgres(pool) => {
                let client = pool
                    .get()
                    .await
                    .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
                let rows = match client
                    .query(
                        "SELECT scope_kind, pool_id, model_family, identity_id, node_type, node_id,
                                machine_id, stood_in, bound_at_ms, last_seen_ms, expires_at_ms, hits, generation
                         FROM scheduler_sticky_bindings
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
                    ) {
                        out.push(dto);
                    }
                }
                Ok(out)
            }
        }
    }

    /// Load all active `scheduler_node_penalties` rows (gracefully empty if table is absent).
    pub async fn load_active_node_penalties(
        &self,
        now_ms: u64,
    ) -> Result<Vec<NodePenaltyDto>, StoreError> {
        let now_i64 = now_ms as i64;
        match &self.db {
            StoreDatabase::Sqlite(sqlite) => {
                sqlite
                    .read(move |conn| {
                        let exists: i64 = conn
                            .query_row(
                                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'scheduler_node_penalties'",
                                [],
                                |r| r.get(0),
                            )
                            .unwrap_or(0);
                        if exists == 0 {
                            return Ok(Vec::new());
                        }
                        let mut stmt = conn
                            .prepare(
                                "SELECT node_type, node_id, model_scope, reason, cooldown_until_ms, ladder_step
                                 FROM scheduler_node_penalties
                                 WHERE cooldown_until_ms > ?1",
                            )
                            .map_err(|e| StoreError::Database(e.to_string()))?;
                        let rows = stmt
                            .query_map([now_i64], |r| {
                                Ok((
                                    r.get::<_, String>(0)?,
                                    r.get::<_, String>(1)?,
                                    r.get::<_, String>(2)?,
                                    r.get::<_, String>(3)?,
                                    r.get::<_, i64>(4)?,
                                    r.get::<_, i64>(5).unwrap_or(0),
                                ))
                            })
                            .map_err(|e| StoreError::Database(e.to_string()))?;
                        let mut out = Vec::new();
                        for row in rows {
                            let (nt, nid, scope, reason, until, step) =
                                row.map_err(|e| StoreError::Database(e.to_string()))?;
                            if let Some(dto) =
                                decode_penalty_row(&nt, &nid, &scope, &reason, until, step, now_ms)
                            {
                                out.push(dto);
                            }
                        }
                        Ok(out)
                    })
                    .await
            }
            StoreDatabase::Postgres(pool) => {
                let client = pool
                    .get()
                    .await
                    .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
                let rows = match client
                    .query(
                        "SELECT node_type, node_id, model_scope, reason, cooldown_until_ms, ladder_step
                         FROM scheduler_node_penalties
                         WHERE cooldown_until_ms > $1",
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
                    let nt: String = r.get(0);
                    let nid: String = r.get(1);
                    let scope: String = r.get(2);
                    let reason: String = r.get(3);
                    let until: i64 = r.get(4);
                    let step: i32 = r.try_get::<_, i32>(5).unwrap_or(0);
                    if let Some(dto) =
                        decode_penalty_row(&nt, &nid, &scope, &reason, until, step as i64, now_ms)
                    {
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

    /// Persist a `DrainResponse` batch (`sticky_upserts`, `sticky_deletes`, `penalty_upserts`,
    /// `penalty_deletes`, `sticky_reset_watermarks`) atomically to SQLite or PostgreSQL 18.
    pub async fn persist_drain_batch(&self, batch: &DrainResponse) -> Result<usize, StoreError> {
        let total = batch.sticky_upserts.len()
            + batch.sticky_deletes.len()
            + batch.penalty_upserts.len()
            + batch.penalty_deletes.len()
            + batch.sticky_reset_watermarks.len();
        if total == 0 {
            return Ok(0);
        }

        // Deduplicate by primary key (last-write-wins) to prevent PG SQLSTATE 21000 on UNNEST.
        let mut sticky_map: HashMap<
            (StickyScopeKind, String, ModelFamily, String),
            StickyBindingDto,
        > = HashMap::with_capacity(batch.sticky_upserts.len());
        for s in &batch.sticky_upserts {
            sticky_map.insert(
                (
                    s.scope_kind,
                    s.pool_id.to_string(),
                    s.model_family,
                    s.identity_id.to_string(),
                ),
                s.clone(),
            );
        }
        let sticky_upserts: Vec<StickyBindingDto> = sticky_map.into_values().collect();
        let sticky_deletes = batch.sticky_deletes.clone();

        let mut penalty_map: HashMap<(NodeType, String, String), NodePenaltyDto> =
            HashMap::with_capacity(batch.penalty_upserts.len());
        for p in &batch.penalty_upserts {
            let scope = if p.model_scope.trim().is_empty() {
                "*".to_owned()
            } else {
                p.model_scope.to_string()
            };
            let mut normalized = p.clone();
            normalized.model_scope = CompactString::from(scope.as_str());
            penalty_map.insert((p.node_type, p.node_id.to_string(), scope), normalized);
        }
        let penalty_upserts: Vec<NodePenaltyDto> = penalty_map.into_values().collect();

        let penalty_deletes: Vec<(String, String, String)> = batch
            .penalty_deletes
            .iter()
            .filter_map(|d| {
                let (nt, nid) = parse_node_key(d.node_key.as_str())?;
                let scope = if d.model_scope.trim().is_empty() {
                    "*".to_owned()
                } else {
                    d.model_scope.to_string()
                };
                Some((nt.to_owned(), nid.to_owned(), scope))
            })
            .collect();

        let watermarks = batch.sticky_reset_watermarks.clone();
        let now_ms = current_time_ms();
        let now_iso = ms_to_iso(now_ms);

        match &self.db {
            StoreDatabase::Sqlite(sqlite) => {
                sqlite
                    .write(move |conn| {
                        let tx = conn
                            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                            .map_err(|e| StoreError::Database(e.to_string()))?;

                        if !sticky_upserts.is_empty() || !sticky_deletes.is_empty() {
                            let exists: i64 = tx
                                .query_row(
                                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'scheduler_sticky_bindings'",
                                    [],
                                    |r| r.get(0),
                                )
                                .unwrap_or(0);
                            if exists > 0 {
                                if !sticky_upserts.is_empty() {
                                    let mut stmt = tx
                                        .prepare(
                                            "INSERT INTO scheduler_sticky_bindings (
                                                scope_kind, pool_id, model_family, identity_id, node_type, node_id, machine_id,
                                                stood_in, bound_at_ms, last_seen_ms, expires_at_ms, hits, generation
                                             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                                             ON CONFLICT (scope_kind, pool_id, model_family, identity_id) DO UPDATE SET
                                                node_type = excluded.node_type,
                                                node_id = excluded.node_id,
                                                machine_id = COALESCE(excluded.machine_id, scheduler_sticky_bindings.machine_id),
                                                stood_in = excluded.stood_in,
                                                bound_at_ms = excluded.bound_at_ms,
                                                last_seen_ms = excluded.last_seen_ms,
                                                expires_at_ms = excluded.expires_at_ms,
                                                hits = excluded.hits,
                                                generation = excluded.generation",
                                        )
                                        .map_err(|e| StoreError::Database(e.to_string()))?;
                                    for s in &sticky_upserts {
                                        stmt.execute(rusqlite::params![
                                            sticky_scope_str(s.scope_kind),
                                            s.pool_id.as_str(),
                                            s.model_family.as_str(),
                                            s.identity_id.as_str(),
                                            s.node_type.as_str(),
                                            s.node_id.as_str(),
                                            s.machine_id.as_deref(),
                                            i32::from(s.stood_in),
                                            s.bound_at_ms as i64,
                                            s.last_seen_ms as i64,
                                            s.expires_at_ms as i64,
                                            s.hits as i64,
                                            s.generation.max(1) as i64,
                                        ])
                                        .map_err(|e| StoreError::Database(e.to_string()))?;
                                    }
                                }
                                if !sticky_deletes.is_empty() {
                                    let mut stmt = tx
                                        .prepare(
                                            "DELETE FROM scheduler_sticky_bindings
                                             WHERE scope_kind = ?1 AND pool_id = ?2 AND model_family = ?3 AND identity_id = ?4",
                                        )
                                        .map_err(|e| StoreError::Database(e.to_string()))?;
                                    for d in &sticky_deletes {
                                        stmt.execute(rusqlite::params![
                                            sticky_scope_str(d.scope_kind),
                                            d.pool_id.as_str(),
                                            d.model_family.as_str(),
                                            d.identity_id.as_str(),
                                        ])
                                        .map_err(|e| StoreError::Database(e.to_string()))?;
                                    }
                                }
                            }
                        }

                        if !penalty_upserts.is_empty() || !penalty_deletes.is_empty() {
                            let exists: i64 = tx
                                .query_row(
                                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'scheduler_node_penalties'",
                                    [],
                                    |r| r.get(0),
                                )
                                .unwrap_or(0);
                            if exists > 0 {
                                if !penalty_upserts.is_empty() {
                                    let mut stmt = tx
                                        .prepare(
                                            "INSERT INTO scheduler_node_penalties (
                                                node_type, node_id, model_scope, reason, cooldown_until_ms, ladder_step, updated_at
                                             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                                             ON CONFLICT (node_type, node_id, model_scope) DO UPDATE SET
                                                reason = excluded.reason,
                                                cooldown_until_ms = excluded.cooldown_until_ms,
                                                ladder_step = excluded.ladder_step,
                                                updated_at = excluded.updated_at",
                                        )
                                        .map_err(|e| StoreError::Database(e.to_string()))?;
                                    for p in &penalty_upserts {
                                        let until = if p.permanent {
                                            PERMANENT_PENALTY_THRESHOLD_MS
                                        } else {
                                            p.cooldown_until_ms.max(now_ms)
                                        };
                                        let upd_iso = if p.updated_at_ms > 0 {
                                            ms_to_iso(p.updated_at_ms)
                                        } else {
                                            now_iso.clone()
                                        };
                                        let reason = if p.reason.trim().is_empty() {
                                            "cooldown"
                                        } else {
                                            p.reason.as_str()
                                        };
                                        stmt.execute(rusqlite::params![
                                            p.node_type.as_str(),
                                            p.node_id.as_str(),
                                            p.model_scope.as_str(),
                                            reason,
                                            until as i64,
                                            p.ladder_step as i64,
                                            upd_iso,
                                        ])
                                        .map_err(|e| StoreError::Database(e.to_string()))?;
                                    }
                                }
                                if !penalty_deletes.is_empty() {
                                    let mut stmt = tx
                                        .prepare(
                                            "DELETE FROM scheduler_node_penalties
                                             WHERE node_type = ?1 AND node_id = ?2 AND model_scope = ?3",
                                        )
                                        .map_err(|e| StoreError::Database(e.to_string()))?;
                                    for (nt, nid, scope) in &penalty_deletes {
                                        stmt.execute(rusqlite::params![nt, nid, scope])
                                            .map_err(|e| StoreError::Database(e.to_string()))?;
                                    }
                                }
                            }
                        }

                        if !watermarks.is_empty() {
                            let exists: i64 = tx
                                .query_row(
                                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'settings'",
                                    [],
                                    |r| r.get(0),
                                )
                                .unwrap_or(0);
                            if exists > 0 {
                                let existing_raw: Option<String> = tx
                                    .query_row(
                                        "SELECT value FROM settings WHERE key = ?1",
                                        [RESET_WATERMARKS_SETTING_KEY],
                                        |r| r.get(0),
                                    )
                                    .ok();
                                let existing_val = existing_raw
                                    .as_deref()
                                    .and_then(|s| serde_json::from_str::<Value>(s).ok());
                                let existing = parse_and_filter_watermarks(existing_val.as_ref(), now_ms);
                                let merged = merge_reset_watermarks(&existing, &watermarks, now_ms);
                                let encoded = serde_json::to_string(&merged)?;
                                tx.execute(
                                    "INSERT INTO settings (key, value, updated_at) VALUES (?1, ?2, ?3)
                                     ON CONFLICT (key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                                    rusqlite::params![RESET_WATERMARKS_SETTING_KEY, encoded, now_iso],
                                )
                                .map_err(|e| StoreError::Database(e.to_string()))?;
                            }
                        }

                        tx.commit().map_err(|e| StoreError::Database(e.to_string()))?;
                        Ok(total)
                    })
                    .await
            }
            StoreDatabase::Postgres(pool) => {
                let mut client = pool
                    .get()
                    .await
                    .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
                let tx = client
                    .transaction()
                    .await
                    .map_err(|e| StoreError::Database(e.to_string()))?;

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
                    let stood_ins: Vec<i32> = sticky_upserts
                        .iter()
                        .map(|s| i32::from(s.stood_in))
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
                    let generations: Vec<i64> = sticky_upserts
                        .iter()
                        .map(|s| s.generation.max(1) as i64)
                        .collect();

                    tx.execute(
                        "INSERT INTO scheduler_sticky_bindings (
                            scope_kind, pool_id, model_family, identity_id, node_type, node_id, machine_id,
                            stood_in, bound_at_ms, last_seen_ms, expires_at_ms, hits, generation
                         )
                         SELECT * FROM UNNEST(
                            $1::text[], $2::text[], $3::text[], $4::text[], $5::text[], $6::text[], $7::text[],
                            $8::integer[], $9::bigint[], $10::bigint[], $11::bigint[], $12::bigint[], $13::bigint[]
                         )
                         ON CONFLICT (scope_kind, pool_id, model_family, identity_id) DO UPDATE SET
                            node_type = EXCLUDED.node_type,
                            node_id = EXCLUDED.node_id,
                            machine_id = COALESCE(EXCLUDED.machine_id, scheduler_sticky_bindings.machine_id),
                            stood_in = EXCLUDED.stood_in,
                            bound_at_ms = EXCLUDED.bound_at_ms,
                            last_seen_ms = EXCLUDED.last_seen_ms,
                            expires_at_ms = EXCLUDED.expires_at_ms,
                            hits = EXCLUDED.hits,
                            generation = EXCLUDED.generation",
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
                        ],
                    )
                    .await
                    .map_err(|e| StoreError::Database(e.to_string()))?;
                }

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
                    tx.execute(
                        "DELETE FROM scheduler_sticky_bindings AS t
                         USING UNNEST($1::text[], $2::text[], $3::text[], $4::text[])
                           AS d(scope_kind, pool_id, model_family, identity_id)
                         WHERE t.scope_kind = d.scope_kind
                           AND t.pool_id = d.pool_id
                           AND t.model_family = d.model_family
                           AND t.identity_id = d.identity_id",
                        &[&scope_kinds, &pool_ids, &model_families, &identity_ids],
                    )
                    .await
                    .map_err(|e| StoreError::Database(e.to_string()))?;
                }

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
                    tx.execute(
                        "INSERT INTO scheduler_node_penalties (
                            node_type, node_id, model_scope, reason, cooldown_until_ms, ladder_step, updated_at
                         )
                         SELECT * FROM UNNEST(
                            $1::text[], $2::text[], $3::text[], $4::text[], $5::bigint[], $6::integer[], $7::text[]
                         )
                         ON CONFLICT (node_type, node_id, model_scope) DO UPDATE SET
                            reason = EXCLUDED.reason,
                            cooldown_until_ms = EXCLUDED.cooldown_until_ms,
                            ladder_step = EXCLUDED.ladder_step,
                            updated_at = EXCLUDED.updated_at",
                        &[
                            &node_types,
                            &node_ids,
                            &scopes,
                            &reasons,
                            &untils,
                            &steps,
                            &updated_ats,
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
                    let scopes: Vec<String> =
                        penalty_deletes.iter().map(|d| d.2.clone()).collect();
                    tx.execute(
                        "DELETE FROM scheduler_node_penalties AS t
                         USING UNNEST($1::text[], $2::text[], $3::text[])
                           AS d(node_type, node_id, model_scope)
                         WHERE t.node_type = d.node_type
                           AND t.node_id = d.node_id
                           AND t.model_scope = d.model_scope",
                        &[&node_types, &node_ids, &scopes],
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
                    tx.execute(
                        "INSERT INTO settings (key, value, updated_at) VALUES ($1, $2, $3)
                         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at",
                        &[&RESET_WATERMARKS_SETTING_KEY, &encoded, &now_iso],
                    )
                    .await
                    .map_err(|e| StoreError::Database(e.to_string()))?;
                }

                tx.commit()
                    .await
                    .map_err(|e| StoreError::Database(e.to_string()))?;
                Ok(total)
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
            StoreDatabase::Sqlite(sqlite) => {
                sqlite
                    .read(|conn| {
                        let exists: i64 = conn
                            .query_row(
                                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'cluster_node_direct_links'",
                                [],
                                |r| r.get(0),
                            )
                            .unwrap_or(0);
                        if exists == 0 {
                            return Ok(Vec::new());
                        }
                        let mut stmt = conn
                            .prepare(
                                "SELECT node_id, address, port, token, cert_sha256
                                 FROM cluster_node_direct_links",
                            )
                            .map_err(|e| StoreError::Database(e.to_string()))?;
                        let rows = stmt
                            .query_map([], |r| {
                                Ok(ClusterDirectLinkDbRow {
                                    node_id: r.get::<_, String>(0)?,
                                    address: r.get::<_, String>(1)?,
                                    port: r.get::<_, i64>(2).unwrap_or(7790).clamp(0, u16::MAX as i64)
                                        as u16,
                                    raw_token: r.get::<_, String>(3)?,
                                    cert_sha256: r.get::<_, Option<String>>(4)?,
                                })
                            })
                            .map_err(|e| StoreError::Database(e.to_string()))?;
                        let mut out = Vec::new();
                        for row in rows {
                            out.push(row.map_err(|e| StoreError::Database(e.to_string()))?);
                        }
                        Ok(out)
                    })
                    .await
            }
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

    async fn load_setting_json(&self, key: &str) -> Result<Option<Value>, StoreError> {
        let key_owned = key.to_owned();
        match &self.db {
            StoreDatabase::Sqlite(sqlite) => {
                sqlite
                    .read(move |conn| {
                        let exists: i64 = conn
                            .query_row(
                                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'settings'",
                                [],
                                |r| r.get(0),
                            )
                            .unwrap_or(0);
                        if exists == 0 {
                            return Ok(None);
                        }
                        let raw: Option<String> = conn
                            .query_row(
                                "SELECT value FROM settings WHERE key = ?1",
                                [&key_owned],
                                |r| r.get(0),
                            )
                            .ok();
                        Ok(raw
                            .as_deref()
                            .and_then(|s| serde_json::from_str::<Value>(s).ok()))
                    })
                    .await
            }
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
}

fn is_pg_missing_table(err: &tokio_postgres::Error) -> bool {
    err.as_db_error()
        .is_some_and(|db| db.code().code() == "42P01")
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
) -> Option<StickyBindingDto> {
    let scope = parse_sticky_scope(scope_kind)?;
    let family = parse_model_family(model_family)?;
    let nt = parse_node_type(node_type)?;
    Some(StickyBindingDto {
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
        let Some(scope_key) = obj
            .get("scope_key")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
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
