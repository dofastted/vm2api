//! `slot_identities`: stable provider-scoped slot codes (`vm-a-01`, `g-01`) for physical slot ids.
//! Port of `src/lib/db/repos/slot-identities-repo.mjs`. Retired rows stay with `active = 0` so old
//! logs keep resolving to their code.

use super::{Committed, committed, committed_if};
use crate::Store;
use crate::error::Result;
use crate::jscompat_local::{js_trim, to_js_string, to_number, truthy};
use crate::loose::clean_str;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use tokio_postgres::Row;

const SELECT_COLS: &str = "slot_id, raw_id, provider, slot_seq, slot_code, email, display_name, active, created_at, updated_at";

/// `cleanProvider(val)`.
pub fn clean_provider(v: &str) -> &'static str {
    match js_trim(v).to_lowercase().as_str() {
        "anthropic" | "claude" => "anthropic",
        "openai" | "codex" | "chatgpt" | "gpt" => "openai",
        "gemini" | "google" | "antigravity" => "gemini",
        _ => "",
    }
}

/// `cleanPositiveInt(val)`.
fn clean_positive_int(v: Option<&Value>) -> Option<i64> {
    let n = to_number(v?);
    (n.is_finite() && n >= 1.0).then(|| n.floor() as i64)
}

fn clean_val(v: Option<&Value>) -> Option<String> {
    match v {
        None | Some(Value::Null) => None,
        Some(v) => clean_str(Some(&to_js_string(v))),
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SlotIdentity {
    pub slot_id: String,
    pub raw_id: String,
    pub provider: String,
    pub slot_seq: i64,
    pub slot_code: String,
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub active: bool,
    pub created_at: String,
    pub updated_at: String,
}

/// Input row for [`SlotIdentitiesRepo::ensure_missing_for_provider`].
#[derive(Clone, Debug)]
pub struct NewSlotIdentity {
    pub slot_id: String,
    pub raw_id: String,
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub created_at: Option<String>,
}

/// `decodeSlotIdentityRow(row)` (`None` for rows missing provider / seq / code).
fn decode(r: &Row, now_iso: &str) -> Option<SlotIdentity> {
    let slot_id: String = r.get("slot_id");
    if slot_id.is_empty() {
        return None;
    }
    let provider = clean_provider(&r.get::<_, String>("provider"));
    let seq = r.get::<_, i32>("slot_seq") as i64;
    let code = clean_str(Some(&r.get::<_, String>("slot_code")))?;
    if provider.is_empty() || seq < 1 {
        return None;
    }
    Some(SlotIdentity {
        raw_id: clean_str(Some(&r.get::<_, String>("raw_id"))).unwrap_or_else(|| slot_id.clone()),
        slot_id,
        provider: provider.into(),
        slot_seq: seq,
        slot_code: code,
        email: clean_str(r.get::<_, Option<&str>>("email")),
        display_name: clean_str(r.get::<_, Option<&str>>("display_name")),
        active: r.get::<_, i32>("active") == 1,
        created_at: clean_str(Some(&r.get::<_, String>("created_at")))
            .unwrap_or_else(|| now_iso.into()),
        updated_at: clean_str(Some(&r.get::<_, String>("updated_at")))
            .unwrap_or_else(|| now_iso.into()),
    })
}

/// Normalized record ready to write (`normalizeSlotIdentityRecord`).
#[derive(Clone, Debug, PartialEq)]
struct Norm {
    slot_id: String,
    raw_id: String,
    provider: String,
    slot_seq: i32,
    slot_code: String,
    email: Option<String>,
    display_name: Option<String>,
    active: i32,
    created_at: String,
    updated_at: String,
}

fn normalize(rec: &Map<String, Value>, now_iso: &str) -> Option<Norm> {
    let g = |a: &str, b: &str| rec.get(a).filter(|v| !v.is_null()).or_else(|| rec.get(b));
    let slot_id = clean_val(g("slot_id", "slotId"))?;
    let raw_id = clean_val(g("raw_id", "rawId")).unwrap_or_else(|| slot_id.clone());
    let provider = clean_provider(
        &rec.get("provider")
            .filter(|v| truthy(v))
            .map(to_js_string)
            .unwrap_or_default(),
    );
    let seq = clean_positive_int(g("slot_seq", "slotSeq"))?;
    let code = clean_val(g("slot_code", "slotCode"))?;
    if provider.is_empty() {
        return None;
    }
    let active = match rec.get("active") {
        None => 1,
        Some(v) => truthy(v) as i32,
    };
    Some(Norm {
        slot_id,
        raw_id,
        provider: provider.into(),
        slot_seq: seq.min(i32::MAX as i64) as i32,
        slot_code: code,
        email: clean_val(rec.get("email")),
        display_name: clean_val(g("display_name", "displayName")),
        active,
        created_at: clean_val(g("created_at", "createdAt")).unwrap_or_else(|| now_iso.into()),
        updated_at: clean_val(g("updated_at", "updatedAt")).unwrap_or_else(|| now_iso.into()),
    })
}

const UNNEST_UPSERT: &str = "INSERT INTO slot_identities (slot_id, raw_id, provider, slot_seq, slot_code, email, \
     display_name, active, created_at, updated_at) SELECT * FROM UNNEST($1::text[], $2::text[], $3::text[], \
     $4::integer[], $5::text[], $6::text[], $7::text[], $8::integer[], $9::text[], $10::text[]) \
     ON CONFLICT (slot_id) DO UPDATE SET raw_id = EXCLUDED.raw_id, provider = EXCLUDED.provider, \
     slot_seq = EXCLUDED.slot_seq, slot_code = EXCLUDED.slot_code, ";

pub struct SlotIdentitiesRepo {
    store: Store,
}

impl SlotIdentitiesRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    async fn one(&self, sql: &str, arg: &str) -> Result<Option<SlotIdentity>> {
        let now = self.store.now_iso();
        let c = self.store.db().hot().await?;
        Ok(c.query_opt(sql, &[&arg])
            .await?
            .and_then(|r| decode(&r, &now)))
    }

    pub async fn get(&self, slot_id: &str) -> Result<Option<SlotIdentity>> {
        if slot_id.is_empty() {
            return Ok(None);
        }
        self.one(
            &format!("SELECT {SELECT_COLS} FROM slot_identities WHERE slot_id = $1"),
            slot_id,
        )
        .await
    }

    pub async fn get_by_raw_id(&self, raw_id: &str) -> Result<Option<SlotIdentity>> {
        if raw_id.is_empty() {
            return Ok(None);
        }
        self.one(
            &format!("SELECT {SELECT_COLS} FROM slot_identities WHERE raw_id = $1 ORDER BY active DESC, updated_at DESC LIMIT 1"),
            raw_id,
        )
        .await
    }

    /// `getByCode(slotCode, { activeOnly })`.
    pub async fn get_by_code(&self, code: &str, active_only: bool) -> Result<Option<SlotIdentity>> {
        if code.is_empty() {
            return Ok(None);
        }
        let sql = if active_only {
            format!(
                "SELECT {SELECT_COLS} FROM slot_identities WHERE slot_code = $1 AND active = 1 ORDER BY updated_at DESC LIMIT 1"
            )
        } else {
            format!(
                "SELECT {SELECT_COLS} FROM slot_identities WHERE slot_code = $1 ORDER BY active DESC, updated_at DESC LIMIT 1"
            )
        };
        self.one(&sql, js_trim(code)).await
    }

    /// `list({ provider, activeOnly })` / `listAllSlotIdentitiesPgAsync`.
    pub async fn list(
        &self,
        provider: Option<&str>,
        active_only: bool,
    ) -> Result<Vec<SlotIdentity>> {
        let p = clean_provider(provider.unwrap_or(""));
        let mut wh = Vec::new();
        if !p.is_empty() {
            wh.push("provider = $1");
        }
        if active_only {
            wh.push("active = 1");
        }
        let sql = format!(
            "SELECT {SELECT_COLS} FROM slot_identities{} ORDER BY provider ASC, active DESC, slot_seq ASC, created_at ASC",
            if wh.is_empty() {
                String::new()
            } else {
                format!(" WHERE {}", wh.join(" AND "))
            }
        );
        let now = self.store.now_iso();
        let c = self.store.db().heavy().await?;
        let rows = if p.is_empty() {
            c.query(&sql, &[]).await?
        } else {
            c.query(&sql, &[&p]).await?
        };
        Ok(rows.iter().filter_map(|r| decode(r, &now)).collect())
    }

    /// `listSlotIdentitiesByIdsPgAsync(ids)`: exact `slot_id` matches win over `raw_id` matches.
    pub async fn list_by_ids(&self, ids: &[String]) -> Result<BTreeMap<String, SlotIdentity>> {
        let mut cleaned: Vec<String> = Vec::new();
        for id in ids {
            if let Some(c) = clean_str(Some(id)) {
                if !cleaned.contains(&c) {
                    cleaned.push(c);
                }
            }
        }
        let mut map = BTreeMap::new();
        if cleaned.is_empty() {
            return Ok(map);
        }
        let now = self.store.now_iso();
        let c = self.store.db().heavy().await?;
        let rows = c
            .query(
                &format!(
                    "SELECT {SELECT_COLS} FROM slot_identities WHERE slot_id = ANY($1::text[]) OR raw_id = ANY($1::text[]) \
                     ORDER BY active DESC, updated_at DESC"
                ),
                &[&cleaned],
            )
            .await?;
        let decoded: Vec<SlotIdentity> = rows.iter().filter_map(|r| decode(r, &now)).collect();
        for d in &decoded {
            map.entry(d.slot_id.clone()).or_insert_with(|| d.clone());
        }
        for d in &decoded {
            map.entry(d.raw_id.clone()).or_insert_with(|| d.clone());
        }
        Ok(map)
    }

    /// `maxSeqByProvider()`.
    pub async fn max_seq_by_provider(&self) -> Result<BTreeMap<String, i64>> {
        let mut out: BTreeMap<String, i64> = [
            ("anthropic".to_string(), 0),
            ("openai".to_string(), 0),
            ("gemini".to_string(), 0),
        ]
        .into();
        let c = self.store.db().hot().await?;
        for r in c
            .query(
                "SELECT provider, MAX(slot_seq) AS max_seq FROM slot_identities GROUP BY provider",
                &[],
            )
            .await?
        {
            let p = clean_provider(&r.get::<_, String>(0));
            let seq = r.get::<_, Option<i32>>(1).unwrap_or(0) as i64;
            if !p.is_empty() && seq > *out.get(p).unwrap_or(&0) {
                out.insert(p.into(), seq);
            }
        }
        Ok(out)
    }

    async fn write(&self, list: Vec<Norm>, replace_metadata: bool) -> Result<usize> {
        if list.is_empty() {
            return Ok(0);
        }
        let meta = if replace_metadata {
            "email = EXCLUDED.email, display_name = EXCLUDED.display_name, "
        } else {
            "email = COALESCE(EXCLUDED.email, slot_identities.email), display_name = COALESCE(EXCLUDED.display_name, slot_identities.display_name), "
        };
        let sql = format!(
            "{UNNEST_UPSERT}{meta}active = EXCLUDED.active, updated_at = EXCLUDED.updated_at"
        );
        // Last record per slot id wins (one UNNEST statement cannot touch a row twice).
        let mut by_id: Vec<Norm> = Vec::new();
        for n in list {
            match by_id.iter_mut().find(|x| x.slot_id == n.slot_id) {
                Some(slot) => *slot = n,
                None => by_id.push(n),
            }
        }
        let col = |f: &dyn Fn(&Norm) -> Option<String>| by_id.iter().map(f).collect::<Vec<_>>();
        let c = self.store.db().write().await?;
        c.execute(
            &sql,
            &[
                &col(&|n| Some(n.slot_id.clone())),
                &col(&|n| Some(n.raw_id.clone())),
                &col(&|n| Some(n.provider.clone())),
                &by_id.iter().map(|n| n.slot_seq).collect::<Vec<i32>>(),
                &col(&|n| Some(n.slot_code.clone())),
                &col(&|n| n.email.clone()),
                &col(&|n| n.display_name.clone()),
                &by_id.iter().map(|n| n.active).collect::<Vec<i32>>(),
                &col(&|n| Some(n.created_at.clone())),
                &col(&|n| Some(n.updated_at.clone())),
            ],
        )
        .await?;
        Ok(by_id.len())
    }

    /// `upsert(record, { replaceMetadata })`.
    pub async fn upsert(
        &self,
        rec: &Map<String, Value>,
        replace_metadata: bool,
    ) -> Result<Committed<Option<SlotIdentity>>> {
        let Some(n) = normalize(rec, &self.store.now_iso()) else {
            return Ok(Committed::new(None, super::Invalidation::none()));
        };
        let id = n.slot_id.clone();
        self.write(vec![n], replace_metadata).await?;
        Ok(committed(self.get(&id).await?, &["slot_identities"]))
    }

    /// `upsertMany(records, { replaceMetadata })` / `upsertSlotIdentitiesBatchPgAsync`.
    pub async fn upsert_many(
        &self,
        recs: &[Map<String, Value>],
        replace_metadata: bool,
    ) -> Result<Committed<usize>> {
        let now = self.store.now_iso();
        let list: Vec<Norm> = recs.iter().filter_map(|r| normalize(r, &now)).collect();
        let n = self.write(list, replace_metadata).await?;
        Ok(committed_if(n, n > 0, &["slot_identities"]))
    }

    /// `updateMetadata(slotId, { email, display_name|displayName, updated_at })`.
    pub async fn update_metadata(
        &self,
        slot_id: &str,
        patch: &Map<String, Value>,
    ) -> Result<Committed<Option<SlotIdentity>>> {
        if slot_id.is_empty() {
            return Ok(Committed::new(None, super::Invalidation::none()));
        }
        let mut sets: Vec<String> = Vec::new();
        let mut params: Vec<Option<String>> = Vec::new();
        if let Some(e) = patch.get("email") {
            params.push(clean_val(Some(e)));
            sets.push(format!("email = ${}", params.len()));
        }
        let display = patch
            .get("display_name")
            .or_else(|| patch.get("displayName"));
        if let Some(d) = display {
            params.push(clean_val(Some(d)));
            sets.push(format!("display_name = ${}", params.len()));
        }
        if sets.is_empty() {
            return Ok(Committed::new(
                self.get(slot_id).await?,
                super::Invalidation::none(),
            ));
        }
        params.push(Some(
            clean_val(patch.get("updated_at")).unwrap_or_else(|| self.store.now_iso()),
        ));
        sets.push(format!("updated_at = ${}", params.len()));
        params.push(Some(slot_id.to_string()));
        let sql = format!(
            "UPDATE slot_identities SET {} WHERE slot_id = ${}",
            sets.join(", "),
            params.len()
        );
        let refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
            .iter()
            .map(|p| p as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();
        {
            let c = self.store.db().write().await?;
            c.execute(&sql, &refs).await?;
        }
        Ok(committed(self.get(slot_id).await?, &["slot_identities"]))
    }

    /// [`Self::update_metadata`] for many slots in one statement, touching only rows whose
    /// `email` / `display_name` actually change (`None` keeps the stored value). Returns the
    /// number of rows written: 0 when everything already matches.
    pub async fn sync_metadata_many(
        &self,
        rows: &[(String, Option<String>, Option<String>)],
    ) -> Result<Committed<u64>> {
        let mut ids: Vec<String> = Vec::new();
        let mut emails: Vec<Option<String>> = Vec::new();
        let mut names: Vec<Option<String>> = Vec::new();
        for (id, email, name) in rows {
            let email = email.as_deref().and_then(|e| clean_str(Some(e)));
            let name = name.as_deref().and_then(|n| clean_str(Some(n)));
            if id.is_empty() || (email.is_none() && name.is_none()) || ids.contains(id) {
                continue;
            }
            ids.push(id.clone());
            emails.push(email);
            names.push(name);
        }
        if ids.is_empty() {
            return Ok(Committed::new(0, super::Invalidation::none()));
        }
        let c = self.store.db().write().await?;
        let n = c
            .execute(
                "UPDATE slot_identities s SET email = COALESCE(v.email, s.email), \
                 display_name = COALESCE(v.display_name, s.display_name), updated_at = $4 \
                 FROM unnest($1::text[], $2::text[], $3::text[]) AS v(slot_id, email, display_name) \
                 WHERE s.slot_id = v.slot_id \
                 AND (s.email IS DISTINCT FROM COALESCE(v.email, s.email) \
                   OR s.display_name IS DISTINCT FROM COALESCE(v.display_name, s.display_name))",
                &[&ids, &emails, &names, &self.store.now_iso()],
            )
            .await?;
        Ok(committed_if(n, n > 0, &["slot_identities"]))
    }

    /// Insert only truly missing rows for `provider` inside a single transaction serialized by a
    /// provider-scoped advisory lock (`pg_advisory_xact_lock`), so concurrent callers never
    /// allocate duplicate `slot_seq` / `slot_code` values or overwrite an existing row. Returns
    /// the exact number of rows actually inserted.
    pub async fn ensure_missing_for_provider(
        &self,
        provider: &str,
        rows: &[NewSlotIdentity],
        format_code: impl Fn(i64) -> String,
    ) -> Result<Committed<usize>> {
        let provider = clean_provider(provider);
        if provider.is_empty() || rows.is_empty() {
            return Ok(Committed::new(0, super::Invalidation::none()));
        }
        let mut seen = std::collections::HashSet::new();
        let mut deduped: Vec<&NewSlotIdentity> = Vec::new();
        for r in rows {
            if !r.slot_id.is_empty() && seen.insert(r.slot_id.as_str()) {
                deduped.push(r);
            }
        }
        if deduped.is_empty() {
            return Ok(Committed::new(0, super::Invalidation::none()));
        }
        let now = self.store.now_iso();
        let mut conn = self.store.db().write().await?;
        let tx = conn.transaction().await?;
        let lock_key = format!("slot_identities:seq:{provider}");
        tx.execute(
            "SELECT pg_advisory_xact_lock(hashtext($1)::bigint)",
            &[&lock_key],
        )
        .await?;
        let ids: Vec<String> = deduped.iter().map(|r| r.slot_id.clone()).collect();
        let existing: std::collections::HashSet<String> = tx
            .query(
                "SELECT slot_id FROM slot_identities WHERE slot_id = ANY($1::text[])",
                &[&ids],
            )
            .await?
            .into_iter()
            .map(|r| r.get::<_, String>(0))
            .collect();
        let to_insert: Vec<&NewSlotIdentity> = deduped
            .into_iter()
            .filter(|r| !existing.contains(&r.slot_id))
            .collect();
        if to_insert.is_empty() {
            tx.commit().await?;
            return Ok(Committed::new(0, super::Invalidation::none()));
        }
        let max_row = tx
            .query_one(
                "SELECT COALESCE(MAX(slot_seq), 0) FROM slot_identities WHERE provider = $1",
                &[&provider],
            )
            .await?;
        let mut next_seq = max_row.get::<_, i32>(0) as i64;
        let mut inserted = 0usize;
        for row in to_insert {
            next_seq += 1;
            let seq_i32 = next_seq.min(i32::MAX as i64) as i32;
            let slot_code = format_code(next_seq);
            let raw_id = clean_str(Some(&row.raw_id)).unwrap_or_else(|| row.slot_id.clone());
            let email = row.email.as_deref().and_then(|e| clean_str(Some(e)));
            let display_name = row.display_name.as_deref().and_then(|d| clean_str(Some(d)));
            let created_at = row
                .created_at
                .as_deref()
                .and_then(|c| clean_str(Some(c)))
                .unwrap_or_else(|| now.clone());
            let n = tx
                .execute(
                    "INSERT INTO slot_identities (slot_id, raw_id, provider, slot_seq, slot_code, \
                     email, display_name, active, created_at, updated_at) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, 1, $8, $9) \
                     ON CONFLICT (slot_id) DO NOTHING",
                    &[
                        &row.slot_id,
                        &raw_id,
                        &provider,
                        &seq_i32,
                        &slot_code,
                        &email,
                        &display_name,
                        &created_at,
                        &now,
                    ],
                )
                .await?;
            inserted += n as usize;
        }
        tx.commit().await?;
        Ok(committed_if(inserted, inserted > 0, &["slot_identities"]))
    }

    /// `markInactive(slotId, nowIso)`.
    pub async fn mark_inactive(
        &self,
        slot_id: &str,
        now_iso: Option<&str>,
    ) -> Result<Committed<bool>> {
        if slot_id.is_empty() {
            return Ok(Committed::new(false, super::Invalidation::none()));
        }
        let now = now_iso
            .map(str::to_string)
            .unwrap_or_else(|| self.store.now_iso());
        let c = self.store.db().write().await?;
        let n = c
            .execute(
                "UPDATE slot_identities SET active = 0, updated_at = $1 WHERE slot_id = $2",
                &[&now, &slot_id],
            )
            .await?;
        Ok(committed_if(n > 0, n > 0, &["slot_identities"]))
    }

    /// `retargetSlotId(from, to, { rawId, nowIso })`.
    pub async fn retarget_slot_id(
        &self,
        from: &str,
        to: &str,
        raw_id: Option<&str>,
        now_iso: Option<&str>,
    ) -> Result<Committed<bool>> {
        if from.is_empty() || to.is_empty() || from == to {
            return Ok(Committed::new(false, super::Invalidation::none()));
        }
        let now = now_iso
            .map(str::to_string)
            .unwrap_or_else(|| self.store.now_iso());
        let raw = clean_str(raw_id).unwrap_or_else(|| to.to_string());
        let c = self.store.db().write().await?;
        let n = c
            .execute(
                "UPDATE slot_identities SET slot_id = $1, raw_id = $2, updated_at = $3 WHERE slot_id = $4",
                &[&to, &raw, &now, &from],
            )
            .await?;
        Ok(committed_if(n > 0, n > 0, &["slot_identities"]))
    }
}
