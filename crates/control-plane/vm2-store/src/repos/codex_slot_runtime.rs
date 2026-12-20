//! `codex_slot_runtime`: dedicated high-frequency runtime/quota/health state table for Codex VMs.
//!
//! Port of `src/lib/db/repos/codex-runtime-repo.mjs` (`013_codex_slot_runtime.sql`).
//! OAuth `access_token`, `refresh_token`, and `id_token` are NEVER persisted here.

use super::{Committed, committed, committed_if};
use crate::Store;
use crate::error::Result;
use gateway_store::codex_grant::{CodexGrant, claim_codex_grant};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

const SECRET_KEYS: &[&str] = &[
    "access_token",
    "refresh_token",
    "id_token",
    "accessToken",
    "refreshToken",
    "idToken",
];

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CodexSlotRuntimeRecord {
    pub vm_id: String,
    pub chatgpt_account_id: Option<String>,
    pub email: Option<String>,
    pub plan_type: Option<String>,
    pub chatgpt_plan_type: Option<String>,
    pub subscription_active_until: Option<String>,
    pub extra: Value,
    pub credits: Option<Value>,
    pub reset_credits: Option<Value>,
    pub window_history: Option<Value>,
    pub used_5h_pct: Option<f64>,
    pub used_7d_pct: Option<f64>,
    pub reset_5h_at: Option<String>,
    pub reset_7d_at: Option<String>,
    pub limited_until_ms: Option<i64>,
    pub temp_unschedulable_until_ms: Option<i64>,
    pub temp_unschedulable_reason: Option<String>,
    pub refresh_error: Option<String>,
    pub refresh_error_at: Option<String>,
    pub usage_updated_at: Option<String>,
    pub updated_at: String,
}

fn sanitize_json(val: &Value, depth: usize) -> Value {
    if depth > 12 {
        return Value::Null;
    }
    match val {
        Value::Array(arr) => {
            Value::Array(arr.iter().map(|v| sanitize_json(v, depth + 1)).collect())
        }
        Value::Object(obj) => {
            let mut out = Map::new();
            for (k, v) in obj {
                if SECRET_KEYS.contains(&k.as_str())
                    || matches!(k.as_str(), "__proto__" | "constructor" | "prototype")
                {
                    continue;
                }
                out.insert(k.clone(), sanitize_json(v, depth + 1));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn clean_opt_str(v: Option<&str>) -> Option<String> {
    v.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn clean_pct(v: Option<f64>) -> Option<f64> {
    let n = v?;
    if !n.is_finite() || n < 0.0 {
        return None;
    }
    Some(((n * 10.0).round() / 10.0).clamp(0.0, 100.0))
}

fn decode_row(row: &tokio_postgres::Row) -> CodexSlotRuntimeRecord {
    let extra_raw: String = row.get(6);
    let credits_raw: Option<String> = row.get(7);
    let reset_credits_raw: Option<String> = row.get(8);
    let window_history_raw: Option<String> = row.get(9);
    CodexSlotRuntimeRecord {
        vm_id: row.get(0),
        chatgpt_account_id: row.get(1),
        email: row.get(2),
        plan_type: row.get(3),
        chatgpt_plan_type: row.get(4),
        subscription_active_until: row.get(5),
        extra: serde_json::from_str(&extra_raw).unwrap_or_else(|_| Value::Object(Map::new())),
        credits: credits_raw.and_then(|s| serde_json::from_str(&s).ok()),
        reset_credits: reset_credits_raw.and_then(|s| serde_json::from_str(&s).ok()),
        window_history: window_history_raw.and_then(|s| serde_json::from_str(&s).ok()),
        used_5h_pct: row.get(10),
        used_7d_pct: row.get(11),
        reset_5h_at: row.get(12),
        reset_7d_at: row.get(13),
        limited_until_ms: row.get(14),
        temp_unschedulable_until_ms: row.get(15),
        temp_unschedulable_reason: row.get(16),
        refresh_error: row.get(17),
        refresh_error_at: row.get(18),
        usage_updated_at: row.get(19),
        updated_at: row.get(20),
    }
}

#[cfg(test)]
const SELECT_COLUMNS: &str = "\
vm_id, chatgpt_account_id, email, plan_type, chatgpt_plan_type, \
subscription_active_until, extra_json, credits_json, reset_credits_json, \
window_history_json, used_5h_pct, used_7d_pct, reset_5h_at, reset_7d_at, \
limited_until_ms, temp_unschedulable_until_ms, temp_unschedulable_reason, \
refresh_error, refresh_error_at, usage_updated_at, updated_at";

const SELECT_SQL: &str = "SELECT vm_id, chatgpt_account_id, email, plan_type, chatgpt_plan_type, \
 subscription_active_until, extra_json, credits_json, reset_credits_json, \
 window_history_json, used_5h_pct, used_7d_pct, reset_5h_at, reset_7d_at, \
 limited_until_ms, temp_unschedulable_until_ms, temp_unschedulable_reason, \
 refresh_error, refresh_error_at, usage_updated_at, updated_at \
 FROM codex_slot_runtime";

const CLEAR_COOLDOWN_SELECT_FOR_UPDATE_SQL: &str = "\
SELECT vm_id, chatgpt_account_id, email, plan_type, chatgpt_plan_type, \
subscription_active_until, extra_json, credits_json, reset_credits_json, \
window_history_json, used_5h_pct, used_7d_pct, reset_5h_at, reset_7d_at, \
limited_until_ms, temp_unschedulable_until_ms, temp_unschedulable_reason, \
refresh_error, refresh_error_at, usage_updated_at, updated_at \
FROM codex_slot_runtime WHERE vm_id = $1 FOR UPDATE";

const CLEAR_COOLDOWN_SQL: &str = "\
UPDATE codex_slot_runtime \
SET extra_json = $2, \
    limited_until_ms = NULL, \
    temp_unschedulable_until_ms = NULL, \
    temp_unschedulable_reason = NULL, \
    updated_at = GREATEST(updated_at, $3) \
WHERE vm_id = $1";

const UPSERT_SQL: &str = "INSERT INTO codex_slot_runtime ( \
               vm_id, chatgpt_account_id, email, plan_type, chatgpt_plan_type, \
               subscription_active_until, extra_json, credits_json, reset_credits_json, \
               window_history_json, used_5h_pct, used_7d_pct, reset_5h_at, reset_7d_at, \
               limited_until_ms, temp_unschedulable_until_ms, temp_unschedulable_reason, \
               refresh_error, refresh_error_at, usage_updated_at, updated_at \
             ) VALUES ( \
               $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21 \
             ) \
             ON CONFLICT (vm_id) DO UPDATE SET \
               chatgpt_account_id = EXCLUDED.chatgpt_account_id, \
               email = EXCLUDED.email, \
               plan_type = EXCLUDED.plan_type, \
               chatgpt_plan_type = EXCLUDED.chatgpt_plan_type, \
               subscription_active_until = EXCLUDED.subscription_active_until, \
               extra_json = EXCLUDED.extra_json, \
               credits_json = EXCLUDED.credits_json, \
               reset_credits_json = EXCLUDED.reset_credits_json, \
               window_history_json = EXCLUDED.window_history_json, \
               used_5h_pct = EXCLUDED.used_5h_pct, \
               used_7d_pct = EXCLUDED.used_7d_pct, \
               reset_5h_at = EXCLUDED.reset_5h_at, \
               reset_7d_at = EXCLUDED.reset_7d_at, \
               limited_until_ms = EXCLUDED.limited_until_ms, \
               temp_unschedulable_until_ms = EXCLUDED.temp_unschedulable_until_ms, \
               temp_unschedulable_reason = EXCLUDED.temp_unschedulable_reason, \
               refresh_error = EXCLUDED.refresh_error, \
               refresh_error_at = EXCLUDED.refresh_error_at, \
               usage_updated_at = EXCLUDED.usage_updated_at, \
               updated_at = EXCLUDED.updated_at \
             WHERE codex_slot_runtime.updated_at <= EXCLUDED.updated_at";

/// [`UPSERT_SQL`] without the row-level time guard: the caller holds the row lock and has merged
/// field by field (`merge_with`).
const UPSERT_LOCKED_SQL: &str = "INSERT INTO codex_slot_runtime ( \
               vm_id, chatgpt_account_id, email, plan_type, chatgpt_plan_type, \
               subscription_active_until, extra_json, credits_json, reset_credits_json, \
               window_history_json, used_5h_pct, used_7d_pct, reset_5h_at, reset_7d_at, \
               limited_until_ms, temp_unschedulable_until_ms, temp_unschedulable_reason, \
               refresh_error, refresh_error_at, usage_updated_at, updated_at \
             ) VALUES ( \
               $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21 \
             ) \
             ON CONFLICT (vm_id) DO UPDATE SET \
               chatgpt_account_id = EXCLUDED.chatgpt_account_id, \
               email = EXCLUDED.email, \
               plan_type = EXCLUDED.plan_type, \
               chatgpt_plan_type = EXCLUDED.chatgpt_plan_type, \
               subscription_active_until = EXCLUDED.subscription_active_until, \
               extra_json = EXCLUDED.extra_json, \
               credits_json = EXCLUDED.credits_json, \
               reset_credits_json = EXCLUDED.reset_credits_json, \
               window_history_json = EXCLUDED.window_history_json, \
               used_5h_pct = EXCLUDED.used_5h_pct, \
               used_7d_pct = EXCLUDED.used_7d_pct, \
               reset_5h_at = EXCLUDED.reset_5h_at, \
               reset_7d_at = EXCLUDED.reset_7d_at, \
               limited_until_ms = EXCLUDED.limited_until_ms, \
               temp_unschedulable_until_ms = EXCLUDED.temp_unschedulable_until_ms, \
               temp_unschedulable_reason = EXCLUDED.temp_unschedulable_reason, \
               refresh_error = EXCLUDED.refresh_error, \
               refresh_error_at = EXCLUDED.refresh_error_at, \
               usage_updated_at = EXCLUDED.usage_updated_at, \
               updated_at = EXCLUDED.updated_at";

const CLEAR_REFRESH_ERROR_SQL: &str = "\
UPDATE codex_slot_runtime \
SET refresh_error = NULL, \
    refresh_error_at = NULL, \
    updated_at = $2 \
WHERE vm_id = $1 \
  AND (refresh_error IS NOT NULL OR refresh_error_at IS NOT NULL) \
  AND updated_at <= $2 \
  AND (refresh_error_at IS NULL OR refresh_error_at <= $2)";

/// The `extra_json` key naming the account (`account_session_key`) a refresh error belongs to.
/// Same literal as `vm2_schedcfg::codex_quota_record::REFRESH_ERROR_ACCOUNT_KEY`.
pub const REFRESH_ERROR_ACCOUNT_KEY: &str = "codex_refresh_error_account";

// The owner is recorded next to the error in the same statement, so the error and its account
// can never be paired with another write. A malformed legacy `extra_json` is replaced.
const SET_REFRESH_ERROR_SQL: &str = "\
INSERT INTO codex_slot_runtime (vm_id, refresh_error, refresh_error_at, updated_at, extra_json) \
VALUES ($1, $2, $3, $3, \
  jsonb_strip_nulls(jsonb_build_object('codex_refresh_error_account', $4::text, 'codex_grant_version', $5::text::numeric))::text) \
ON CONFLICT (vm_id) DO UPDATE SET \
  refresh_error = EXCLUDED.refresh_error, \
  refresh_error_at = EXCLUDED.refresh_error_at, \
  extra_json = CASE \
    WHEN NOT pg_input_is_valid(codex_slot_runtime.extra_json, 'jsonb') THEN EXCLUDED.extra_json \
    WHEN jsonb_typeof(codex_slot_runtime.extra_json::jsonb) <> 'object' THEN EXCLUDED.extra_json \
    ELSE ((codex_slot_runtime.extra_json::jsonb - 'codex_refresh_error_account') \
      || EXCLUDED.extra_json::jsonb)::text END, \
  updated_at = EXCLUDED.updated_at \
WHERE codex_slot_runtime.updated_at <= EXCLUDED.updated_at";

/// The `extra_json` key of a row's commit revision: each locked quota merge ([`CodexSlotRuntimeRepo::merge_with`])
/// writes the revision it read plus one, so two committed readings of the same sample time are
/// ordered (#4680 review P1-2 / P1-3). Same literal as
/// `vm2_schedcfg::codex_quota_record::ROW_REVISION_KEY`.
pub const ROW_REVISION_KEY: &str = "codex_row_rev";

/// The commit revision of `row` (`0` without a row or for a row written before revisions).
pub fn row_revision(row: Option<&CodexSlotRuntimeRecord>) -> u64 {
    row.and_then(|r| r.extra.get(ROW_REVISION_KEY))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

/// Stamp the revision a merge commits.
pub fn set_row_revision(row: &mut CodexSlotRuntimeRecord, revision: u64) {
    // A metadata-only row has no reading to order. Preserve its legacy extra verbatim,
    // but never lose the high-water mark of a slot that already had a revision.
    if revision == 1
        && row.used_5h_pct.is_none()
        && row.used_7d_pct.is_none()
        && row.reset_5h_at.is_none()
        && row.reset_7d_at.is_none()
        && row.credits.is_none()
        && row.usage_updated_at.is_none()
    {
        return;
    }
    if !row.extra.is_object() {
        row.extra = Value::Object(Map::new());
    }
    if let Some(extra) = row.extra.as_object_mut() {
        extra.insert(ROW_REVISION_KEY.to_owned(), Value::from(revision));
    }
}

fn resolve_refresh_error_at_iso(at_iso: &str, fallback: impl FnOnce() -> String) -> String {
    let trimmed = at_iso.trim();
    if trimmed.is_empty() {
        fallback()
    } else {
        trimmed.to_owned()
    }
}

/// Strip transient cooldown / temp-park fields from a `CodexSlotRuntimeRecord`, returning `true`
/// if any field changed.
pub fn strip_codex_runtime_cooldown_fields(rec: &mut CodexSlotRuntimeRecord) -> bool {
    let mut changed = rec.limited_until_ms.take().is_some();
    if rec.temp_unschedulable_until_ms.take().is_some() {
        changed = true;
    }
    if rec.temp_unschedulable_reason.take().is_some() {
        changed = true;
    }
    if let Value::Object(map) = &mut rec.extra {
        for key in [
            "codex_limited_until",
            "temp_unschedulable_until",
            "temp_unschedulable_reason",
        ] {
            if map.remove(key).is_some() {
                changed = true;
            }
        }
    }
    changed
}

async fn write_row<C: deadpool_postgres::GenericClient>(
    c: &C,
    sql: &str,
    rec: &CodexSlotRuntimeRecord,
    now_iso: impl FnOnce() -> String,
) -> Result<CodexSlotRuntimeRecord> {
    let vm_id = rec.vm_id.trim().to_owned();
    let updated_at = if rec.updated_at.trim().is_empty() {
        now_iso()
    } else {
        rec.updated_at.trim().to_owned()
    };
    let extra_sanitized = match sanitize_json(&rec.extra, 0) {
        Value::Object(m) => Value::Object(m),
        _ => Value::Object(Map::new()),
    };
    let extra_json = extra_sanitized.to_string();
    let credits_json = rec
        .credits
        .as_ref()
        .map(|v| sanitize_json(v, 0).to_string());
    let reset_credits_json = rec
        .reset_credits
        .as_ref()
        .map(|v| sanitize_json(v, 0).to_string());
    let window_history_json = rec
        .window_history
        .as_ref()
        .map(|v| sanitize_json(v, 0).to_string());
    let chatgpt_account_id = clean_opt_str(rec.chatgpt_account_id.as_deref());
    let email = clean_opt_str(rec.email.as_deref());
    let plan_type = clean_opt_str(rec.plan_type.as_deref());
    let chatgpt_plan_type = clean_opt_str(rec.chatgpt_plan_type.as_deref());
    let subscription_active_until = clean_opt_str(rec.subscription_active_until.as_deref());
    let used_5h_pct = clean_pct(rec.used_5h_pct);
    let used_7d_pct = clean_pct(rec.used_7d_pct);
    let reset_5h_at = clean_opt_str(rec.reset_5h_at.as_deref());
    let reset_7d_at = clean_opt_str(rec.reset_7d_at.as_deref());
    let limited_until_ms = rec.limited_until_ms.filter(|v| *v > 0);
    let temp_unschedulable_until_ms = rec.temp_unschedulable_until_ms.filter(|v| *v > 0);
    let temp_unschedulable_reason = clean_opt_str(rec.temp_unschedulable_reason.as_deref());
    let refresh_error = clean_opt_str(rec.refresh_error.as_deref());
    let refresh_error_at = clean_opt_str(rec.refresh_error_at.as_deref());
    let usage_updated_at = clean_opt_str(rec.usage_updated_at.as_deref());

    c.execute(
        sql,
        &[
            &vm_id,
            &chatgpt_account_id,
            &email,
            &plan_type,
            &chatgpt_plan_type,
            &subscription_active_until,
            &extra_json,
            &credits_json,
            &reset_credits_json,
            &window_history_json,
            &used_5h_pct,
            &used_7d_pct,
            &reset_5h_at,
            &reset_7d_at,
            &limited_until_ms,
            &temp_unschedulable_until_ms,
            &temp_unschedulable_reason,
            &refresh_error,
            &refresh_error_at,
            &usage_updated_at,
            &updated_at,
        ],
    )
    .await?;

    let saved = CodexSlotRuntimeRecord {
        vm_id,
        chatgpt_account_id,
        email,
        plan_type,
        chatgpt_plan_type,
        subscription_active_until,
        extra: extra_sanitized,
        credits: rec.credits.as_ref().map(|v| sanitize_json(v, 0)),
        reset_credits: rec.reset_credits.as_ref().map(|v| sanitize_json(v, 0)),
        window_history: rec.window_history.as_ref().map(|v| sanitize_json(v, 0)),
        used_5h_pct,
        used_7d_pct,
        reset_5h_at,
        reset_7d_at,
        limited_until_ms,
        temp_unschedulable_until_ms,
        temp_unschedulable_reason,
        refresh_error,
        refresh_error_at,
        usage_updated_at,
        updated_at,
    };
    Ok(saved)
}

pub struct CodexSlotRuntimeRepo {
    store: Store,
}

fn stamp_grant(row: &mut CodexSlotRuntimeRecord, grant: &CodexGrant) {
    if let Some(version) = grant.version {
        if !row.extra.is_object() {
            row.extra = Value::Object(Map::new());
        }
        row.extra["codex_grant_version"] = Value::from(version);
    }
}

// FOR UPDATE cannot lock a missing row. Both paths that can create it must take this lock first.
async fn lock_slot(tx: &deadpool_postgres::Transaction<'_>, id: &str) -> Result<()> {
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtext('codex_slot_runtime'), hashtext($1))",
        &[&id],
    )
    .await?;
    Ok(())
}

/// Keep the generation reserved through the kernel/file write. Dropping the
/// guard on a failed write rolls back without retiring the previous grant.
pub struct CodexReplacement<'a> {
    tx: deadpool_postgres::Transaction<'a>,
    id: &'a str,
    version: f64,
}

impl<'a> CodexReplacement<'a> {
    pub async fn begin(
        connection: &'a mut deadpool_postgres::Object,
        id: &'a str,
        candidate: f64,
    ) -> Result<Self> {
        let tx = connection.transaction().await?;
        lock_slot(&tx, id).await?;
        let row = tx
            .query_opt(
                "SELECT (grant_version + 1)::float8 FROM codex_slot_revision
             WHERE vm_id=$1 AND grant_version IS NOT NULL FOR UPDATE",
                &[&id],
            )
            .await?;
        let version = row.map_or(candidate, |row| candidate.max(row.get(0)));
        // vm.json passes through a JS number, so an increment must remain exact.
        if !(1.0..=9_007_199_254_740_991.0).contains(&version) || version.fract() != 0.0 {
            return Err(crate::StoreError::Invalid(
                "invalid Codex grant generation".into(),
            ));
        }
        Ok(Self { tx, id, version })
    }

    pub fn version(&self) -> f64 {
        self.version
    }

    /// A pre-fix recreation left the old revision but removed its runtime.
    /// Recheck under the replacement fence before touching the file. A new
    /// runtime (even for the same revision) invalidates the startup scan.
    pub async fn is_retired_slot(&self, previous: &CodexGrant) -> Result<bool> {
        let Some(version) = previous.version else {
            return Ok(false);
        };
        Ok(self
            .tx
            .query_opt(
                "SELECT 1 FROM codex_slot_revision WHERE vm_id=$1 AND grant_account=$2
             AND grant_version=$3::text::numeric AND grant_version>1
             AND NOT EXISTS (SELECT FROM codex_slot_runtime WHERE vm_id=$1)",
                &[
                    &self.id,
                    &previous.account_key.as_str(),
                    &version.to_string(),
                ],
            )
            .await?
            .is_some())
    }

    pub async fn commit(self, grant: &CodexGrant) -> Result<Committed<bool>> {
        let accepted = grant.version == Some(self.version as u64)
            && gateway_store::codex_grant::replace_codex_grant(&self.tx, self.id, grant).await?;
        self.tx.commit().await?;
        Ok(committed_if(accepted, accepted, &["codex_slot_runtime"]))
    }
}

impl CodexSlotRuntimeRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    pub async fn get(&self, vm_id: &str) -> Result<Option<CodexSlotRuntimeRecord>> {
        let id = vm_id.trim();
        if id.is_empty() {
            return Ok(None);
        }
        let c = self.store.db().hot().await?;
        let row = c
            .query_opt(&format!("{SELECT_SQL} WHERE vm_id = $1"), &[&id])
            .await?;
        Ok(row.as_ref().map(decode_row))
    }

    pub async fn list_all(&self) -> Result<Vec<CodexSlotRuntimeRecord>> {
        let c = self.store.db().hot().await?;
        let rows = c
            .query(&format!("{SELECT_SQL} ORDER BY vm_id"), &[])
            .await?;
        Ok(rows.iter().map(decode_row).collect())
    }

    /// [`Self::get`] for many slots in one statement (the VM list reads every Codex slot).
    pub async fn list_by_ids(
        &self,
        vm_ids: &[String],
    ) -> Result<std::collections::HashMap<String, CodexSlotRuntimeRecord>> {
        let mut ids: Vec<String> = vm_ids
            .iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        ids.sort_unstable();
        ids.dedup();
        if ids.is_empty() {
            return Ok(Default::default());
        }
        let c = self.store.db().hot().await?;
        let rows = c
            .query(
                &format!("{SELECT_SQL} WHERE vm_id = ANY($1::text[])"),
                &[&ids],
            )
            .await?;
        Ok(rows
            .iter()
            .map(decode_row)
            .map(|r| (r.vm_id.clone(), r))
            .collect())
    }

    pub async fn upsert(
        &self,
        rec: &CodexSlotRuntimeRecord,
        grant: &CodexGrant,
    ) -> Result<Committed<Option<CodexSlotRuntimeRecord>>> {
        let mut c = self.store.db().write().await?;
        let tx = c.transaction().await?;
        if !claim_codex_grant(&tx, rec.vm_id.trim(), grant).await? {
            return Ok(Committed::new(None, super::Invalidation::none()));
        }
        let mut next = rec.clone();
        stamp_grant(&mut next, grant);
        let saved = write_row(&tx, UPSERT_SQL, &next, || self.store.now_iso()).await?;
        tx.commit().await?;
        Ok(committed(Some(saved), &["codex_slot_runtime"]))
    }

    /// Read-modify-write of one row under its row lock: `merge` gets the current row (`None` when
    /// there is none) and returns the row to write, or `None` to leave it. Two writers of the
    /// same slot (an official probe and the data plane's write-behind) serialize here, so neither
    /// overwrites a field the other merged in between. The merge itself decides which value is
    /// newer field by field; there is no row-level time guard.
    pub async fn merge_with<F>(
        &self,
        vm_id: &str,
        grant: &CodexGrant,
        merge: F,
    ) -> Result<Committed<Option<CodexSlotRuntimeRecord>>>
    where
        F: FnOnce(Option<CodexSlotRuntimeRecord>) -> Option<CodexSlotRuntimeRecord>,
    {
        self.merge_locked(vm_id, grant, false, |held, _| merge(held))
            .await
    }

    /// A queued passive observation can predate the authenticated binding. Resolve
    /// it against the locked revision before merging even if no runtime row exists.
    pub async fn merge_passive<F>(
        &self,
        vm_id: &str,
        grant: &CodexGrant,
        merge: F,
    ) -> Result<Committed<Option<CodexSlotRuntimeRecord>>>
    where
        F: FnOnce(Option<CodexSlotRuntimeRecord>, &CodexGrant) -> Option<CodexSlotRuntimeRecord>,
    {
        self.merge_locked(vm_id, grant, true, merge).await
    }

    async fn merge_locked<F>(
        &self,
        vm_id: &str,
        grant: &CodexGrant,
        passive: bool,
        merge: F,
    ) -> Result<Committed<Option<CodexSlotRuntimeRecord>>>
    where
        F: FnOnce(Option<CodexSlotRuntimeRecord>, &CodexGrant) -> Option<CodexSlotRuntimeRecord>,
    {
        let id = vm_id.trim();
        if id.is_empty() {
            return Ok(Committed::new(None, super::Invalidation::none()));
        }
        let mut c = self.store.db().write().await?;
        let tx = c.transaction().await?;
        let owner = if claim_codex_grant(&tx, id, grant).await? {
            Some(grant.clone())
        } else if passive && let Some(version) = grant.version {
            tx.query_opt(
                "SELECT grant_account FROM codex_slot_revision WHERE vm_id=$1
                AND grant_version=$2::text::numeric AND grant_account IS NOT NULL FOR UPDATE",
                &[&id, &version.to_string()],
            )
            .await?
            .map(|row| CodexGrant {
                account_key: row.get::<_, String>(0).into(),
                version: Some(version),
            })
            .filter(|g| g.completes(grant))
        } else {
            None
        };
        let Some(owner) = owner else {
            tx.rollback().await?;
            return Ok(Committed::new(None, super::Invalidation::none()));
        };
        let row = tx
            .query_opt(
                "SELECT vm_id, chatgpt_account_id, email, plan_type, chatgpt_plan_type, \
                 subscription_active_until, extra_json, credits_json, reset_credits_json, \
                 window_history_json, used_5h_pct, used_7d_pct, reset_5h_at, reset_7d_at, \
                 limited_until_ms, temp_unschedulable_until_ms, temp_unschedulable_reason, \
                 refresh_error, refresh_error_at, usage_updated_at, updated_at \
                 FROM codex_slot_runtime WHERE vm_id = $1 FOR UPDATE",
                &[&id],
            )
            .await?;
        let held = row.as_ref().map(decode_row);
        let mut revision = row_revision(held.as_ref());
        let Some(mut next) = merge(held, &owner) else {
            tx.rollback().await?;
            return Ok(Committed::new(None, super::Invalidation::none()));
        };
        next.vm_id = id.to_owned();
        if revision == 0
            && let Some(high) = tx
                .query_opt(
                    "SELECT last_deleted FROM codex_slot_revision WHERE vm_id = $1",
                    &[&id],
                )
                .await?
        {
            revision = high.get::<_, i64>(0) as u64;
        }
        set_row_revision(&mut next, revision.saturating_add(1));
        stamp_grant(&mut next, &owner);
        let saved = write_row(&tx, UPSERT_LOCKED_SQL, &next, || self.store.now_iso()).await?;
        tx.commit().await?;
        Ok(committed(Some(saved), &["codex_slot_runtime"]))
    }

    /// Only an authenticated refresh/probe may resolve the slot fallback. Never
    /// let an ordinary observation choose an account for a claimed generation.
    pub async fn bind_refresh_account(&self, id: &str, grant: &CodexGrant) -> Result<bool> {
        let Some(version) = grant.version else {
            return Ok(false);
        };
        if !grant.account_key.starts_with("openai:") {
            return Ok(false);
        }
        let mut c = self.store.db().write().await?;
        let tx = c.transaction().await?;
        // claim holds both the advisory and revision locks even on mismatch.
        if claim_codex_grant(&tx, id, grant).await? {
            tx.commit().await?;
            return Ok(true);
        }
        let accepted = tx
            .execute(
                "UPDATE codex_slot_revision SET grant_account=$3 WHERE vm_id=$1
             AND grant_version=$2::text::numeric AND grant_account IS NULL",
                &[&id, &version.to_string(), &grant.account_key.as_str()],
            )
            .await?
            == 1;
        if accepted {
            gateway_store::codex_grant::adopt_legacy_state(
                &tx,
                id,
                &serde_json::json!(grant).to_string(),
            )
            .await?;
            // Windows accumulated before identity discovery belong to this same
            // generation. Tag them before a partial frame merges into the row.
            tx.execute(
                "UPDATE codex_slot_runtime SET extra_json=jsonb_set(extra_json::jsonb,
                '{codex_quota_account}',to_jsonb($3::text))::text WHERE vm_id=$1
                AND extra_json::jsonb->>'codex_grant_version'=$2
                AND extra_json::jsonb->>'codex_quota_account' IS NULL",
                &[&id, &version.to_string(), &grant.account_key.as_str()],
            )
            .await?;
        }
        tx.commit().await?;
        Ok(accepted)
    }

    /// An explicitly requested name can outlive both the VM file and the deletion queue.
    pub async fn has_slot_history(&self, id: &str) -> Result<bool> {
        let db = self.store.db().write().await?;
        let row = db.query_one(
            "SELECT EXISTS(SELECT FROM codex_slot_revision WHERE vm_id=$1)
                OR EXISTS(SELECT FROM codex_slot_runtime WHERE vm_id=$1)
                OR EXISTS(SELECT FROM scheduler_node_penalties WHERE node_type='codex_vm' AND node_id=$1)
                OR EXISTS(SELECT FROM scheduler_credential_health_states WHERE node_type='codex_vm' AND node_id=$1)",
            &[&id],
        ).await?;
        Ok(row.get(0))
    }

    /// Preview only. Writers must keep `CodexReplacement` until commit.
    pub async fn replacement_version(&self, id: &str, candidate: f64) -> Result<f64> {
        let mut db = self.store.db().write().await?;
        Ok(CodexReplacement::begin(&mut db, id, candidate)
            .await?
            .version())
    }

    pub async fn replace_grant(&self, id: &str, grant: &CodexGrant) -> Result<Committed<bool>> {
        let mut c = self.store.db().write().await?;
        let tx = c.transaction().await?;
        let accepted = gateway_store::codex_grant::replace_codex_grant(&tx, id, grant).await?;
        tx.commit().await?;
        Ok(committed_if(accepted, accepted, &["codex_slot_runtime"]))
    }

    pub async fn delete(&self, vm_id: &str) -> Result<Committed<bool>> {
        let id = vm_id.trim();
        if id.is_empty() {
            return Ok(Committed::new(false, super::Invalidation::none()));
        }
        let mut c = self.store.db().write().await?;
        let tx = c.transaction().await?;
        lock_slot(&tx, id).await?;
        let deleted = tx
            .query_opt(
                "DELETE FROM codex_slot_runtime WHERE vm_id = $1 RETURNING extra_json",
                &[&id],
            )
            .await?;
        if let Some(row) = &deleted {
            let extra = row.get::<_, Option<String>>(0);
            if let Some(rev) = extra
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .and_then(|extra| extra[ROW_REVISION_KEY].as_i64())
                .filter(|v| *v > 0)
            {
                tx.execute("INSERT INTO codex_slot_revision (vm_id,last_deleted) VALUES ($1,$2) ON CONFLICT (vm_id) DO UPDATE SET last_deleted=GREATEST(codex_slot_revision.last_deleted,EXCLUDED.last_deleted)", &[&id,&rev]).await?;
            }
        }
        tx.commit().await?;
        Ok(committed_if(
            deleted.is_some(),
            deleted.is_some(),
            &["codex_slot_runtime"],
        ))
    }

    pub async fn clear_refresh_error(
        &self,
        vm_id: &str,
        at_iso: &str,
        grant: &CodexGrant,
    ) -> Result<Committed<bool>> {
        let id = vm_id.trim();
        if id.is_empty() {
            return Ok(Committed::new(false, super::Invalidation::none()));
        }
        let updated_at = resolve_refresh_error_at_iso(at_iso, || self.store.now_iso());
        let mut c = self.store.db().write().await?;
        let tx = c.transaction().await?;
        if !claim_codex_grant(&tx, id, grant).await? {
            return Ok(committed_if(false, false, &["codex_slot_runtime"]));
        }
        let n = tx
            .execute(CLEAR_REFRESH_ERROR_SQL, &[&id, &updated_at])
            .await?;
        tx.commit().await?;
        Ok(committed_if(n > 0, n > 0, &["codex_slot_runtime"]))
    }

    /// Record a refresh error of the account `account` (its `account_session_key`; `None` when
    /// the writer does not know it). Readers show the error only to that account.
    pub async fn set_refresh_error(
        &self,
        vm_id: &str,
        code: &str,
        at_iso: &str,
        grant: &CodexGrant,
    ) -> Result<Committed<bool>> {
        let id = vm_id.trim();
        let err_code = code.trim();
        if id.is_empty() || err_code.is_empty() {
            return Ok(Committed::new(false, super::Invalidation::none()));
        }
        let at_val = resolve_refresh_error_at_iso(at_iso, || self.store.now_iso());
        let mut c = self.store.db().write().await?;
        let tx = c.transaction().await?;
        if !claim_codex_grant(&tx, id, grant).await? {
            return Ok(committed_if(false, false, &["codex_slot_runtime"]));
        }
        let account = grant
            .account_key
            .as_str()
            .strip_prefix("openai:")
            .map(|_| grant.account_key.as_str());
        let n = tx
            .execute(
                SET_REFRESH_ERROR_SQL,
                &[
                    &id,
                    &err_code,
                    &at_val,
                    &account,
                    &grant.version.map(|v| v.to_string()),
                ],
            )
            .await?;
        tx.commit().await?;
        Ok(committed_if(n > 0, n > 0, &["codex_slot_runtime"]))
    }

    pub async fn clear_cooldown(&self, vm_id: &str, grant: &CodexGrant) -> Result<Committed<bool>> {
        Ok(self
            .clear_cooldown_for_grant(vm_id, grant)
            .await?
            .unwrap_or_else(|| Committed::new(false, super::Invalidation::none())))
    }

    /// Distinguish a rejected grant from an accepted clear with no row to update.
    pub async fn clear_cooldown_for_grant(
        &self,
        vm_id: &str,
        grant: &CodexGrant,
    ) -> Result<Option<Committed<bool>>> {
        let id = vm_id.trim();
        if id.is_empty() {
            return Ok(None);
        }
        let mut c = self.store.db().write().await?;
        let tx = c.transaction().await?;
        if !claim_codex_grant(&tx, id, grant).await? {
            return Ok(None);
        }
        let Some(row) = tx
            .query_opt(CLEAR_COOLDOWN_SELECT_FOR_UPDATE_SQL, &[&id])
            .await?
        else {
            tx.commit().await?;
            return Ok(Some(Committed::new(false, super::Invalidation::none())));
        };
        let mut rec = decode_row(&row);
        if !strip_codex_runtime_cooldown_fields(&mut rec) {
            tx.commit().await?;
            return Ok(Some(Committed::new(false, super::Invalidation::none())));
        }
        let extra_sanitized = match sanitize_json(&rec.extra, 0) {
            Value::Object(m) => Value::Object(m),
            _ => Value::Object(Map::new()),
        };
        let extra_json = extra_sanitized.to_string();
        let updated_at = self.store.now_iso();
        let n = tx
            .execute(CLEAR_COOLDOWN_SQL, &[&id, &extra_json, &updated_at])
            .await?;
        tx.commit().await?;
        Ok(Some(committed_if(n > 0, n > 0, &["codex_slot_runtime"])))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_error_sql_enforces_monotonic_updated_at_and_caller_timestamp() {
        assert!(
            SET_REFRESH_ERROR_SQL
                .contains("WHERE codex_slot_runtime.updated_at <= EXCLUDED.updated_at"),
            "set_refresh_error must guard ON CONFLICT updates with monotonic updated_at: {SET_REFRESH_ERROR_SQL}"
        );
        assert!(
            SET_REFRESH_ERROR_SQL.contains("updated_at = EXCLUDED.updated_at"),
            "set_refresh_error must advance updated_at monotonically via EXCLUDED.updated_at: {SET_REFRESH_ERROR_SQL}"
        );
        assert!(
            CLEAR_REFRESH_ERROR_SQL.contains("AND updated_at <= $2"),
            "clear_refresh_error must reject delayed clears older than updated_at: {CLEAR_REFRESH_ERROR_SQL}"
        );
        assert!(
            CLEAR_REFRESH_ERROR_SQL
                .contains("AND (refresh_error_at IS NULL OR refresh_error_at <= $2)"),
            "clear_refresh_error must reject delayed clears older than refresh_error_at: {CLEAR_REFRESH_ERROR_SQL}"
        );
        assert!(
            CLEAR_REFRESH_ERROR_SQL.contains("updated_at = $2"),
            "clear_refresh_error must stamp the caller-supplied timestamp: {CLEAR_REFRESH_ERROR_SQL}"
        );

        let caller_ts = "2026-12-18T10:00:00.000Z";
        let resolved = resolve_refresh_error_at_iso(&format!("  {caller_ts}  "), || {
            panic!("caller-supplied timestamp must not fall back to current wall clock");
        });
        assert_eq!(resolved, caller_ts);

        let fallback = resolve_refresh_error_at_iso("   ", || "2026-12-18T10:00:01.000Z".into());
        assert_eq!(fallback, "2026-12-18T10:00:01.000Z");
    }

    #[test]
    fn strip_codex_runtime_cooldown_fields_clears_db_and_extra_keys() {
        let mut rec = CodexSlotRuntimeRecord {
            vm_id: "cx-1".into(),
            limited_until_ms: Some(1_800_000_060_000),
            temp_unschedulable_until_ms: Some(1_800_000_120_000),
            temp_unschedulable_reason: Some("rate_limited".into()),
            extra: serde_json::json!({
                "codex_limited_until": "2026-12-19T00:01:00.000Z",
                "temp_unschedulable_until": 1_800_000_120_000_i64,
                "temp_unschedulable_reason": "rate_limited",
                "codex_7d_reset_at": "2026-12-25T00:00:00.000Z"
            }),
            ..Default::default()
        };
        assert!(strip_codex_runtime_cooldown_fields(&mut rec));
        assert!(rec.limited_until_ms.is_none());
        assert!(rec.temp_unschedulable_until_ms.is_none());
        assert!(rec.temp_unschedulable_reason.is_none());
        assert!(rec.extra.get("codex_limited_until").is_none());
        assert!(rec.extra.get("temp_unschedulable_until").is_none());
        assert!(rec.extra.get("temp_unschedulable_reason").is_none());
        assert_eq!(
            rec.extra.get("codex_7d_reset_at"),
            Some(&serde_json::json!("2026-12-25T00:00:00.000Z"))
        );
        // Second call is idempotent no-op.
        assert!(!strip_codex_runtime_cooldown_fields(&mut rec));
        assert!(CLEAR_COOLDOWN_SELECT_FOR_UPDATE_SQL.contains(SELECT_COLUMNS));
        assert!(CLEAR_COOLDOWN_SELECT_FOR_UPDATE_SQL.ends_with("WHERE vm_id = $1 FOR UPDATE"));
        assert!(CLEAR_COOLDOWN_SQL.contains("limited_until_ms = NULL"));
        assert!(CLEAR_COOLDOWN_SQL.contains("temp_unschedulable_until_ms = NULL"));
        assert!(CLEAR_COOLDOWN_SQL.contains("temp_unschedulable_reason = NULL"));
        assert!(CLEAR_COOLDOWN_SQL.contains("updated_at = GREATEST(updated_at, $3)"));
    }
}
