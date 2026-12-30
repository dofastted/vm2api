//! `credential_window_summaries`: persisted statistical-result-only 5H / 7D quota cycle
//! summaries, strictly scoped per `(slot_id, credential_key, window_kind)`.
//!
//! Stores ONLY aggregate counts, tokens, settled USD cost, observed `used_ratio`, and estimated
//! cycle capacity — never raw request logs, prompts, or secrets. Survives `usage_logs` retention
//! pruning so single-credential previous-vs-current 5H & 7D comparisons and capacity projections
//! stay accurate regardless of raw log retention.

use super::Committed;
use crate::Store;
use crate::error::Result;
use crate::jscompat_local::{js_trim, parse_date_ms};
use serde::{Deserialize, Serialize};
use tokio_postgres::Row;

pub const WINDOW_KIND_5H: &str = "5h";
pub const WINDOW_KIND_7D: &str = "7d";
pub const WINDOW_STATUS_OPEN: &str = "open";
pub const WINDOW_STATUS_CLOSED: &str = "closed";

/// Half-window tolerance used to coalesce upstream `reset_at` jitter within the same cycle.
pub const HALF_WINDOW_5H_MS: i64 = 5 * 3_600_000 / 2;
pub const HALF_WINDOW_7D_MS: i64 = 7 * 86_400_000 / 2;

/// Maximum persisted cycles kept per `(slot_id, credential_key, window_kind)`.
const MAX_KEPT_CYCLES_PER_KIND: i64 = 12;

const SELECT_COLS: &str = "slot_id, credential_key, window_kind, window_start, window_end, \
     provider, owner_user_id, lifecycle_id, status, used_ratio, requests, success_requests, \
     error_requests, input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, \
     total_tokens, input_cost, output_cost, cache_read_cost, cache_creation_cost, total_cost, \
     unpriced, estimated_total_usd, coverage_complete, closed_at, updated_at";

/// Statistical summary of a single 5H or 7D quota cycle for one credential on one slot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowSummaryRecord {
    pub slot_id: String,
    pub credential_key: String,
    pub window_kind: String,
    pub window_start: String,
    pub window_end: String,
    pub provider: String,
    pub owner_user_id: Option<String>,
    pub lifecycle_id: Option<String>,
    pub status: String,
    pub used_ratio: f64,
    pub requests: i64,
    pub success_requests: i64,
    pub error_requests: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub total_tokens: i64,
    pub input_cost: f64,
    pub output_cost: f64,
    pub cache_read_cost: f64,
    pub cache_creation_cost: f64,
    pub total_cost: f64,
    pub unpriced: i64,
    pub estimated_total_usd: Option<f64>,
    pub coverage_complete: bool,
    pub closed_at: Option<String>,
    pub updated_at: String,
}

impl WindowSummaryRecord {
    fn decode(r: &Row) -> Self {
        Self {
            slot_id: r.get("slot_id"),
            credential_key: r.get("credential_key"),
            window_kind: r.get("window_kind"),
            window_start: r.get("window_start"),
            window_end: r.get("window_end"),
            provider: r.get("provider"),
            owner_user_id: r.get("owner_user_id"),
            lifecycle_id: r.get("lifecycle_id"),
            status: r.get("status"),
            used_ratio: r.get("used_ratio"),
            requests: r.get("requests"),
            success_requests: r.get("success_requests"),
            error_requests: r.get("error_requests"),
            input_tokens: r.get("input_tokens"),
            output_tokens: r.get("output_tokens"),
            cache_read_tokens: r.get("cache_read_tokens"),
            cache_creation_tokens: r.get("cache_creation_tokens"),
            total_tokens: r.get("total_tokens"),
            input_cost: r.get("input_cost"),
            output_cost: r.get("output_cost"),
            cache_read_cost: r.get("cache_read_cost"),
            cache_creation_cost: r.get("cache_creation_cost"),
            total_cost: r.get("total_cost"),
            unpriced: r.get("unpriced"),
            estimated_total_usd: r.get("estimated_total_usd"),
            coverage_complete: r.get("coverage_complete"),
            closed_at: r.get("closed_at"),
            updated_at: r.get("updated_at"),
        }
    }

    /// Recomputes `estimated_total_usd` when `coverage_complete`, `used_ratio >= 0.05`,
    /// `unpriced == 0`, and `total_cost > 0`.
    pub fn compute_estimated_total_usd(&self) -> Option<f64> {
        if !self.coverage_complete
            || !self.used_ratio.is_finite()
            || self.used_ratio < 0.05
            || self.unpriced > 0
            || !self.total_cost.is_finite()
            || self.total_cost <= 0.0
        {
            return None;
        }
        let ratio = self.used_ratio.min(1.0);
        let raw = self.total_cost / ratio;
        raw.is_finite().then(|| (raw * 1e6).round() / 1e6)
    }

    /// Monotonically merges `incoming` onto `existing` for the SAME quota cycle so raw log
    /// pruning can never reduce already-recorded counters or clear `coverage_complete`.
    pub fn merge_same_cycle(existing: &Self, incoming: &Self) -> Self {
        let requests = existing.requests.max(incoming.requests);
        let success_requests = existing.success_requests.max(incoming.success_requests);
        let error_requests = existing.error_requests.max(incoming.error_requests);
        let input_tokens = existing.input_tokens.max(incoming.input_tokens);
        let output_tokens = existing.output_tokens.max(incoming.output_tokens);
        let cache_read_tokens = existing.cache_read_tokens.max(incoming.cache_read_tokens);
        let cache_creation_tokens = existing
            .cache_creation_tokens
            .max(incoming.cache_creation_tokens);
        let total_tokens = existing
            .total_tokens
            .max(incoming.total_tokens)
            .max(input_tokens + output_tokens + cache_read_tokens + cache_creation_tokens);
        let input_cost = existing.input_cost.max(incoming.input_cost);
        let output_cost = existing.output_cost.max(incoming.output_cost);
        let cache_read_cost = existing.cache_read_cost.max(incoming.cache_read_cost);
        let cache_creation_cost = existing
            .cache_creation_cost
            .max(incoming.cache_creation_cost);
        let total_cost = existing.total_cost.max(incoming.total_cost);
        let unpriced = existing.unpriced.max(incoming.unpriced);
        let used_ratio = existing.used_ratio.max(incoming.used_ratio).clamp(0.0, 1.0);
        let coverage_complete = existing.coverage_complete || incoming.coverage_complete;
        let status =
            if existing.status == WINDOW_STATUS_CLOSED || incoming.status == WINDOW_STATUS_CLOSED {
                WINDOW_STATUS_CLOSED.to_owned()
            } else {
                WINDOW_STATUS_OPEN.to_owned()
            };
        let closed_at = existing
            .closed_at
            .clone()
            .or_else(|| incoming.closed_at.clone());
        let updated_at = if incoming.updated_at >= existing.updated_at {
            incoming.updated_at.clone()
        } else {
            existing.updated_at.clone()
        };
        let mut merged = Self {
            slot_id: existing.slot_id.clone(),
            credential_key: existing.credential_key.clone(),
            window_kind: existing.window_kind.clone(),
            window_start: existing.window_start.clone(),
            window_end: if incoming.window_end.is_empty() {
                existing.window_end.clone()
            } else {
                incoming.window_end.clone()
            },
            provider: if incoming.provider.is_empty() {
                existing.provider.clone()
            } else {
                incoming.provider.clone()
            },
            owner_user_id: incoming
                .owner_user_id
                .clone()
                .or_else(|| existing.owner_user_id.clone()),
            lifecycle_id: incoming
                .lifecycle_id
                .clone()
                .or_else(|| existing.lifecycle_id.clone()),
            status,
            used_ratio,
            requests,
            success_requests,
            error_requests,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_creation_tokens,
            total_tokens,
            input_cost,
            output_cost,
            cache_read_cost,
            cache_creation_cost,
            total_cost,
            unpriced,
            estimated_total_usd: None,
            coverage_complete,
            closed_at,
            updated_at,
        };
        merged.estimated_total_usd = if merged.unpriced > 0 {
            None
        } else {
            merged
                .compute_estimated_total_usd()
                .or(incoming.estimated_total_usd)
                .or(existing.estimated_total_usd)
        };
        merged
    }
}

/// Returns `true` when two ISO timestamps describe the same 5H or 7D cycle (tolerating upstream
/// `reset_at` jitter strictly less than half the cycle duration).
pub fn same_cycle_end(window_kind: &str, end_a: &str, end_b: &str) -> bool {
    let (Some(a), Some(b)) = (parse_date_ms(end_a), parse_date_ms(end_b)) else {
        return end_a == end_b;
    };
    let tol = if window_kind == WINDOW_KIND_5H {
        HALF_WINDOW_5H_MS
    } else {
        HALF_WINDOW_7D_MS
    };
    (a - b).abs() < tol
}

pub fn normalize_window_kind(raw: &str) -> Option<&'static str> {
    match js_trim(raw).to_ascii_lowercase().as_str() {
        "5h" => Some(WINDOW_KIND_5H),
        "7d" => Some(WINDOW_KIND_7D),
        _ => None,
    }
}

fn clean_nonempty(s: &str) -> Option<String> {
    let t = js_trim(s);
    (!t.is_empty()).then(|| t.to_owned())
}

pub struct CredentialWindowSummariesRepo {
    store: Store,
}

impl CredentialWindowSummariesRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    /// Lists all persisted cycle summaries for a single `(slot_id, credential_key)`, newest first,
    /// optionally bounded by tenant ownership (`owner_user_id`) and/or a tenant-change cutoff
    /// (`owner_since_iso`, requiring `window_start >= owner_since_iso`).
    pub async fn list_for_credential(
        &self,
        slot_id: &str,
        credential_key: &str,
        owner_since_iso: Option<&str>,
        owner_user_id: Option<&str>,
    ) -> Result<Vec<WindowSummaryRecord>> {
        let (Some(slot), Some(cred)) = (clean_nonempty(slot_id), clean_nonempty(credential_key))
        else {
            return Ok(Vec::new());
        };
        let c = self.store.db().heavy().await?;
        let mut sql = format!(
            "SELECT {SELECT_COLS} FROM credential_window_summaries \
             WHERE slot_id = $1 AND credential_key = $2"
        );
        let mut params: Vec<String> = vec![slot, cred];
        if let Some(since) = owner_since_iso.and_then(clean_nonempty) {
            params.push(since);
            sql.push_str(&format!(" AND window_start >= ${}", params.len()));
        }
        if let Some(owner) = owner_user_id.and_then(clean_nonempty) {
            params.push(owner);
            sql.push_str(&format!(
                " AND (owner_user_id IS NULL OR owner_user_id = ${})",
                params.len()
            ));
        }
        sql.push_str(" ORDER BY window_end DESC, window_start DESC LIMIT 32");
        let refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
            .iter()
            .map(|p| p as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();
        let rows = c.query(&sql, &refs).await?;
        Ok(rows.iter().map(WindowSummaryRecord::decode).collect())
    }

    /// Monotonically upserts one cycle summary, coalescing upstream `reset_at` jitter onto an
    /// existing row of the same cycle so duplicate rows never accumulate, and trims history beyond
    /// [`MAX_KEPT_CYCLES_PER_KIND`].
    pub async fn upsert(
        &self,
        raw: &WindowSummaryRecord,
    ) -> Result<Committed<WindowSummaryRecord>> {
        let Some(slot) = clean_nonempty(&raw.slot_id) else {
            return Ok(super::committed_if(
                raw.clone(),
                false,
                &["credential_window_summaries"],
            ));
        };
        let Some(cred) = clean_nonempty(&raw.credential_key) else {
            return Ok(super::committed_if(
                raw.clone(),
                false,
                &["credential_window_summaries"],
            ));
        };
        let Some(kind) = normalize_window_kind(&raw.window_kind) else {
            return Ok(super::committed_if(
                raw.clone(),
                false,
                &["credential_window_summaries"],
            ));
        };
        if raw.window_start.trim().is_empty() || raw.window_end.trim().is_empty() {
            return Ok(super::committed_if(
                raw.clone(),
                false,
                &["credential_window_summaries"],
            ));
        }
        let mut incoming = raw.clone();
        incoming.slot_id = slot.clone();
        incoming.credential_key = cred.clone();
        incoming.window_kind = kind.to_owned();
        incoming.used_ratio = if incoming.used_ratio.is_finite() {
            incoming.used_ratio.clamp(0.0, 1.0)
        } else {
            0.0
        };
        incoming.total_tokens = incoming.total_tokens.max(
            incoming.input_tokens
                + incoming.output_tokens
                + incoming.cache_read_tokens
                + incoming.cache_creation_tokens,
        );
        if incoming.updated_at.trim().is_empty() {
            incoming.updated_at = self.store.now_iso();
        }
        incoming.estimated_total_usd = if incoming.unpriced > 0 {
            None
        } else {
            incoming
                .compute_estimated_total_usd()
                .or(incoming.estimated_total_usd)
        };

        let mut conn = self.store.db().write().await?;
        let tx = conn.transaction().await?;
        let existing_rows = tx
            .query(
                &format!(
                    "SELECT {SELECT_COLS} FROM credential_window_summaries \
                     WHERE slot_id = $1 AND credential_key = $2 AND window_kind = $3 \
                     ORDER BY window_end DESC LIMIT 8 FOR UPDATE"
                ),
                &[&slot, &cred, &kind],
            )
            .await?;
        let matched = existing_rows
            .iter()
            .map(WindowSummaryRecord::decode)
            .find(|r| {
                r.window_start == incoming.window_start
                    || same_cycle_end(kind, &r.window_end, &incoming.window_end)
            });

        let final_rec = match matched {
            Some(prev) => WindowSummaryRecord::merge_same_cycle(&prev, &incoming),
            None => incoming,
        };

        tx.execute(
            "INSERT INTO credential_window_summaries (
                slot_id, credential_key, window_kind, window_start, window_end,
                provider, owner_user_id, lifecycle_id, status, used_ratio,
                requests, success_requests, error_requests,
                input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, total_tokens,
                input_cost, output_cost, cache_read_cost, cache_creation_cost, total_cost,
                unpriced, estimated_total_usd, coverage_complete, closed_at, updated_at
             ) VALUES (
                $1, $2, $3, $4, $5,
                $6, $7, $8, $9, $10,
                $11, $12, $13,
                $14, $15, $16, $17, $18,
                $19, $20, $21, $22, $23,
                $24, $25, $26, $27, $28
             )
             ON CONFLICT (slot_id, credential_key, window_kind, window_start) DO UPDATE SET
                window_end = EXCLUDED.window_end,
                provider = EXCLUDED.provider,
                owner_user_id = COALESCE(EXCLUDED.owner_user_id, credential_window_summaries.owner_user_id),
                lifecycle_id = COALESCE(EXCLUDED.lifecycle_id, credential_window_summaries.lifecycle_id),
                status = CASE
                  WHEN credential_window_summaries.status = 'closed' OR EXCLUDED.status = 'closed' THEN 'closed'
                  ELSE EXCLUDED.status
                END,
                used_ratio = GREATEST(credential_window_summaries.used_ratio, EXCLUDED.used_ratio),
                requests = GREATEST(credential_window_summaries.requests, EXCLUDED.requests),
                success_requests = GREATEST(credential_window_summaries.success_requests, EXCLUDED.success_requests),
                error_requests = GREATEST(credential_window_summaries.error_requests, EXCLUDED.error_requests),
                input_tokens = GREATEST(credential_window_summaries.input_tokens, EXCLUDED.input_tokens),
                output_tokens = GREATEST(credential_window_summaries.output_tokens, EXCLUDED.output_tokens),
                cache_read_tokens = GREATEST(credential_window_summaries.cache_read_tokens, EXCLUDED.cache_read_tokens),
                cache_creation_tokens = GREATEST(credential_window_summaries.cache_creation_tokens, EXCLUDED.cache_creation_tokens),
                total_tokens = GREATEST(credential_window_summaries.total_tokens, EXCLUDED.total_tokens),
                input_cost = GREATEST(credential_window_summaries.input_cost, EXCLUDED.input_cost),
                output_cost = GREATEST(credential_window_summaries.output_cost, EXCLUDED.output_cost),
                cache_read_cost = GREATEST(credential_window_summaries.cache_read_cost, EXCLUDED.cache_read_cost),
                cache_creation_cost = GREATEST(credential_window_summaries.cache_creation_cost, EXCLUDED.cache_creation_cost),
                total_cost = GREATEST(credential_window_summaries.total_cost, EXCLUDED.total_cost),
                unpriced = GREATEST(credential_window_summaries.unpriced, EXCLUDED.unpriced),
                estimated_total_usd = CASE
                  WHEN GREATEST(credential_window_summaries.unpriced, EXCLUDED.unpriced) > 0 THEN NULL
                  WHEN (credential_window_summaries.coverage_complete OR EXCLUDED.coverage_complete)
                    AND GREATEST(credential_window_summaries.used_ratio, EXCLUDED.used_ratio) >= 0.05
                    AND GREATEST(credential_window_summaries.total_cost, EXCLUDED.total_cost) > 0
                  THEN ROUND(
                    ((GREATEST(credential_window_summaries.total_cost, EXCLUDED.total_cost)
                      / LEAST(1.0, GREATEST(credential_window_summaries.used_ratio, EXCLUDED.used_ratio))) * 1000000.0)::numeric
                  )::double precision / 1000000.0
                  ELSE COALESCE(EXCLUDED.estimated_total_usd, credential_window_summaries.estimated_total_usd)
                END,
                coverage_complete = credential_window_summaries.coverage_complete OR EXCLUDED.coverage_complete,
                closed_at = COALESCE(credential_window_summaries.closed_at, EXCLUDED.closed_at),
                updated_at = GREATEST(credential_window_summaries.updated_at, EXCLUDED.updated_at)",
            &[
                &final_rec.slot_id,
                &final_rec.credential_key,
                &final_rec.window_kind,
                &final_rec.window_start,
                &final_rec.window_end,
                &final_rec.provider,
                &final_rec.owner_user_id,
                &final_rec.lifecycle_id,
                &final_rec.status,
                &final_rec.used_ratio,
                &final_rec.requests,
                &final_rec.success_requests,
                &final_rec.error_requests,
                &final_rec.input_tokens,
                &final_rec.output_tokens,
                &final_rec.cache_read_tokens,
                &final_rec.cache_creation_tokens,
                &final_rec.total_tokens,
                &final_rec.input_cost,
                &final_rec.output_cost,
                &final_rec.cache_read_cost,
                &final_rec.cache_creation_cost,
                &final_rec.total_cost,
                &final_rec.unpriced,
                &final_rec.estimated_total_usd,
                &final_rec.coverage_complete,
                &final_rec.closed_at,
                &final_rec.updated_at,
            ],
        )
        .await?;

        // Keep only the newest MAX_KEPT_CYCLES_PER_KIND rows per (slot, credential, window_kind).
        tx.execute(
            "DELETE FROM credential_window_summaries
             WHERE slot_id = $1 AND credential_key = $2 AND window_kind = $3
               AND window_start NOT IN (
                 SELECT window_start FROM credential_window_summaries
                 WHERE slot_id = $1 AND credential_key = $2 AND window_kind = $3
                 ORDER BY window_end DESC, window_start DESC
                 LIMIT $4
               )",
            &[&slot, &cred, &kind, &MAX_KEPT_CYCLES_PER_KIND],
        )
        .await?;

        tx.commit().await?;
        Ok(super::committed(
            final_rec,
            &["credential_window_summaries"],
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(kind: &str, start: &str, end: &str) -> WindowSummaryRecord {
        WindowSummaryRecord {
            slot_id: "vm-01".into(),
            credential_key: "anthropic:acct-1".into(),
            window_kind: kind.into(),
            window_start: start.into(),
            window_end: end.into(),
            provider: "anthropic".into(),
            owner_user_id: Some("u-1".into()),
            lifecycle_id: Some("lc-1".into()),
            status: WINDOW_STATUS_OPEN.into(),
            used_ratio: 0.4,
            requests: 20,
            success_requests: 19,
            error_requests: 1,
            input_tokens: 1000,
            output_tokens: 500,
            cache_read_tokens: 2000,
            cache_creation_tokens: 300,
            total_tokens: 3800,
            input_cost: 1.0,
            output_cost: 2.0,
            cache_read_cost: 0.5,
            cache_creation_cost: 0.5,
            total_cost: 4.0,
            unpriced: 0,
            estimated_total_usd: None,
            coverage_complete: true,
            closed_at: None,
            updated_at: "2026-12-20T10:00:00.000Z".into(),
        }
    }

    #[test]
    fn same_cycle_end_tolerates_jitter_and_separates_adjacent_cycles() {
        assert!(same_cycle_end(
            "5h",
            "2026-12-20T15:00:00.000Z",
            "2026-12-20T15:00:45.000Z"
        ));
        assert!(!same_cycle_end(
            "5h",
            "2026-12-20T15:00:00.000Z",
            "2026-12-20T20:00:00.000Z"
        ));
        assert!(same_cycle_end(
            "7d",
            "2026-12-27T00:00:00.000Z",
            "2026-12-27T00:05:00.000Z"
        ));
        assert!(!same_cycle_end(
            "7d",
            "2026-12-20T00:00:00.000Z",
            "2026-12-27T00:00:00.000Z"
        ));
    }

    #[test]
    fn merge_same_cycle_is_monotonic_across_pruning_and_promotes_closed() {
        let mut prev = sample("7d", "2026-12-13T00:00:00.000Z", "2026-12-20T00:00:00.000Z");
        prev.total_cost = 120.0;
        prev.requests = 500;
        prev.used_ratio = 0.6;
        prev.coverage_complete = true;

        // Simulate raw logs pruned so live query sees smaller numbers and coverage_complete=false
        let mut incoming = sample("7d", "2026-12-13T00:00:12.000Z", "2026-12-20T00:00:12.000Z");
        incoming.total_cost = 30.0;
        incoming.requests = 80;
        incoming.used_ratio = 0.75;
        incoming.coverage_complete = false;
        incoming.status = WINDOW_STATUS_CLOSED.into();
        incoming.closed_at = Some("2026-12-20T00:01:00.000Z".into());

        let merged = WindowSummaryRecord::merge_same_cycle(&prev, &incoming);
        assert_eq!(merged.window_start, prev.window_start);
        assert_eq!(merged.total_cost, 120.0);
        assert_eq!(merged.requests, 500);
        assert_eq!(merged.used_ratio, 0.75);
        assert!(merged.coverage_complete);
        assert_eq!(merged.status, WINDOW_STATUS_CLOSED);
        assert_eq!(merged.estimated_total_usd, Some(160.0));
    }

    #[test]
    fn compute_estimated_total_usd_guards_unpriced_and_low_usage() {
        let mut rec = sample("5h", "2026-12-20T10:00:00.000Z", "2026-12-20T15:00:00.000Z");
        assert_eq!(rec.compute_estimated_total_usd(), Some(10.0));

        rec.used_ratio = 0.04;
        assert_eq!(rec.compute_estimated_total_usd(), None);

        rec.used_ratio = 0.4;
        rec.unpriced = 1;
        assert_eq!(rec.compute_estimated_total_usd(), None);

        rec.unpriced = 0;
        rec.coverage_complete = false;
        assert_eq!(rec.compute_estimated_total_usd(), None);
    }

    #[test]
    fn merge_same_cycle_clears_estimate_when_unpriced_arrives_and_updates_when_cost_grows() {
        let mut prev = sample("5h", "2026-12-20T10:00:00.000Z", "2026-12-20T15:00:00.000Z");
        prev.used_ratio = 0.5;
        prev.total_cost = 10.0;
        prev.estimated_total_usd = prev.compute_estimated_total_usd();
        assert_eq!(prev.estimated_total_usd, Some(20.0));

        // Delayed log flush raises cost to 15.0 at same ratio -> estimate updates to 30.0.
        let mut grown = prev.clone();
        grown.total_cost = 15.0;
        grown.estimated_total_usd = None;
        let merged_grown = WindowSummaryRecord::merge_same_cycle(&prev, &grown);
        assert_eq!(merged_grown.estimated_total_usd, Some(30.0));

        // Unpriced request arrives -> estimate MUST be invalidated to None.
        let mut unpriced = grown.clone();
        unpriced.unpriced = 1;
        let merged_unpriced = WindowSummaryRecord::merge_same_cycle(&merged_grown, &unpriced);
        assert_eq!(merged_unpriced.unpriced, 1);
        assert_eq!(merged_unpriced.estimated_total_usd, None);
    }

    #[tokio::test]
    async fn pg_upsert_coalesces_jitter_preserves_monotonic_counters_and_caps_retention() {
        let Some(url) = gateway_store::test_pg_url() else {
            return;
        };
        let schema = format!(
            "cws_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        );
        let (admin, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(conn);
        admin
            .batch_execute(&format!("CREATE SCHEMA {schema}"))
            .await
            .unwrap();

        let scoped_url = if url.contains('?') {
            format!("{url}&options=-csearch_path%3D{schema}")
        } else {
            format!("{url}?options=-csearch_path%3D{schema}")
        };
        let cfg = gateway_store::StoreConfig {
            database_url: Some(scoped_url.clone()),
            ..Default::default()
        };
        crate::migrations::apply_migrations(
            &cfg,
            &crate::migrations::MigrateOptions {
                lock_scope: crate::migrations::LockScope::Schema,
                ..Default::default()
            },
        )
        .await
        .expect("apply embedded migrations including 072");

        let pool = gateway_store::build_pg_pool(&scoped_url, 2).expect("build scoped pool");
        let store = Store::new(
            crate::pool::Db::from_pool(pool),
            std::sync::Arc::new(crate::time::SystemClock),
            crate::config::CacheConfig::from_env(),
            crate::secure::SecretBox::new(None),
        );
        let repo = store.credential_window_summaries();

        // 1. Insert open 5h cycle, then upsert jittered end + lower pruned live counters + closed status.
        let mut open = sample("5h", "2026-12-20T10:00:00.000Z", "2026-12-20T15:00:00.000Z");
        open.total_cost = 18.0;
        open.requests = 45;
        open.used_ratio = 0.6;
        open.coverage_complete = true;
        let _ = repo.upsert(&open).await.expect("upsert open");

        let mut pruned_closed =
            sample("5h", "2026-12-20T10:00:25.000Z", "2026-12-20T15:00:25.000Z");
        pruned_closed.total_cost = 4.0;
        pruned_closed.requests = 10;
        pruned_closed.used_ratio = 0.75;
        pruned_closed.coverage_complete = false;
        pruned_closed.status = WINDOW_STATUS_CLOSED.into();
        pruned_closed.closed_at = Some("2026-12-20T15:01:00.000Z".into());
        let committed = repo.upsert(&pruned_closed).await.expect("upsert closed");
        let merged = committed.value();
        assert_eq!(merged.window_start, "2026-12-20T10:00:00.000Z");
        assert_eq!(merged.total_cost, 18.0);
        assert_eq!(merged.requests, 45);
        assert_eq!(merged.used_ratio, 0.75);
        assert!(merged.coverage_complete);
        assert_eq!(merged.status, WINDOW_STATUS_CLOSED);
        assert_eq!(merged.estimated_total_usd, Some(24.0));

        // Ensure coalescing did NOT create a duplicate row.
        let rows = repo
            .list_for_credential("vm-01", "anthropic:acct-1", None, Some("u-1"))
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);

        // Unpriced arrival invalidates estimated_total_usd in PostgreSQL too.
        let mut unp = pruned_closed.clone();
        unp.unpriced = 2;
        let cleared = repo.upsert(&unp).await.expect("upsert unpriced");
        assert_eq!(cleared.value().estimated_total_usd, None);

        // Credential & tenant isolation: other credential or other tenant cannot see these rows.
        assert!(
            repo.list_for_credential("vm-01", "anthropic:acct-2", None, Some("u-1"))
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            repo.list_for_credential("vm-01", "anthropic:acct-1", None, Some("u-2"))
                .await
                .unwrap()
                .is_empty()
        );

        // 2. Insert 15 distinct 7d cycles and confirm retention cap keeps newest 12.
        for i in 0..15i64 {
            let start_ms = 1_700_000_000_000i64 + i * 7 * 86_400_000;
            let end_ms = start_ms + 7 * 86_400_000;
            let rec = sample(
                "7d",
                &crate::jscompat_local::iso_from_ms(start_ms),
                &crate::jscompat_local::iso_from_ms(end_ms),
            );
            let _ = repo.upsert(&rec).await.expect("upsert 7d cycle");
        }
        let all = repo
            .list_for_credential("vm-01", "anthropic:acct-1", None, Some("u-1"))
            .await
            .unwrap();
        let seven_d: Vec<_> = all.iter().filter(|r| r.window_kind == "7d").collect();
        assert_eq!(seven_d.len(), MAX_KEPT_CYCLES_PER_KIND as usize);

        drop(store);
        let _ = admin
            .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
            .await;
    }
}
