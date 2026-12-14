//! `jev_usage_events` (with additive `phase` column from PG migration `037`) +
//! `jev_usage_totals` (strictly preserving upstream `(period)` primary key and `017` `fillfactor = 70`).

use super::js_compat::{iso_from_ms, shanghai_usage_day};
use super::{Vm2Result, Vm2RiskStore, map_pg_err};
use crate::error::StoreError;
use serde::{Deserialize, Serialize};
use std::sync::atomic::Ordering;

pub const DETAIL_RETENTION_DAYS: i64 = 30;
const PRUNE_EVERY_MS: i64 = 60_000;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct JevUsageEvent {
    pub id: String,
    pub created_at: String,
    pub request_id: String,
    pub provider: String,
    pub model: String,
    pub key_fingerprint: String,
    /// `primary` | `shadow` (`jev_usage_events.phase` CHECK constraint).
    pub phase: String,
    pub http_status: Option<i32>,
    pub outcome: String,
    pub duration_ms: i64,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub estimated_cost_nano_usd: Option<i64>,
    pub input_nano_usd_per_token: Option<i64>,
    pub output_nano_usd_per_token: Option<i64>,
    pub pricing_basis: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JevTotals {
    pub requests: i64,
    pub successful: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub unknown_usage_requests: i64,
    pub estimated_cost_nano_usd: i64,
    pub unknown_cost_requests: i64,
}

impl JevTotals {
    pub fn of_event(e: &JevUsageEvent) -> Self {
        JevTotals {
            requests: 1,
            successful: i64::from(e.outcome == "success"),
            input_tokens: e.input_tokens.unwrap_or(0),
            output_tokens: e.output_tokens.unwrap_or(0),
            unknown_usage_requests: i64::from(
                e.input_tokens.is_none() || e.output_tokens.is_none(),
            ),
            estimated_cost_nano_usd: e.estimated_cost_nano_usd.unwrap_or(0),
            unknown_cost_requests: i64::from(e.estimated_cost_nano_usd.is_none()),
        }
    }
}

/// Inserts one `jev_usage_events` row (including `phase`) and merges into `jev_usage_totals`
/// strictly keyed by `(period)` (`'all'` + Asia/Shanghai day).
const RECORD_SQL: &str = "WITH ev AS (
  INSERT INTO jev_usage_events (id, created_at, request_id, provider, model, key_fingerprint, phase,
    http_status, outcome, duration_ms, input_tokens, output_tokens, estimated_cost_nano_usd,
    input_nano_usd_per_token, output_nano_usd_per_token, pricing_basis)
  VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)
)
INSERT INTO jev_usage_totals AS t (period, requests, successful, input_tokens, output_tokens,
  unknown_usage_requests, estimated_cost_nano_usd, unknown_cost_requests)
VALUES ('all', $18, $19, $20, $21, $22, $23, $24),
       ($17, $18, $19, $20, $21, $22, $23, $24)
ON CONFLICT (period) DO UPDATE SET
  requests = t.requests + excluded.requests,
  successful = t.successful + excluded.successful,
  input_tokens = t.input_tokens + excluded.input_tokens,
  output_tokens = t.output_tokens + excluded.output_tokens,
  unknown_usage_requests = t.unknown_usage_requests + excluded.unknown_usage_requests,
  estimated_cost_nano_usd = t.estimated_cost_nano_usd + excluded.estimated_cost_nano_usd,
  unknown_cost_requests = t.unknown_cost_requests + excluded.unknown_cost_requests";

#[derive(Clone)]
pub struct JevUsageRepo {
    store: Vm2RiskStore,
}

impl JevUsageRepo {
    pub fn new(store: Vm2RiskStore) -> Self {
        Self { store }
    }

    pub async fn record(&self, e: &JevUsageEvent) -> Vm2Result<()> {
        let day = shanghai_usage_day(&e.created_at)
            .filter(|d| !d.is_empty() && d != "all")
            .ok_or_else(|| {
                StoreError::Database(format!("invalid jev usage created_at {:?}", e.created_at))
            })?;
        let phase = if e.phase == "shadow" {
            "shadow"
        } else {
            "primary"
        };
        let a = JevTotals::of_event(e);
        {
            let c = self.store.get_conn().await?;
            c.execute(
                RECORD_SQL,
                &[
                    &e.id,
                    &e.created_at,
                    &e.request_id,
                    &e.provider,
                    &e.model,
                    &e.key_fingerprint,
                    &phase,
                    &e.http_status,
                    &e.outcome,
                    &e.duration_ms,
                    &e.input_tokens,
                    &e.output_tokens,
                    &e.estimated_cost_nano_usd,
                    &e.input_nano_usd_per_token,
                    &e.output_nano_usd_per_token,
                    &e.pricing_basis,
                    &day,
                    &a.requests,
                    &a.successful,
                    &a.input_tokens,
                    &a.output_tokens,
                    &a.unknown_usage_requests,
                    &a.estimated_cost_nano_usd,
                    &a.unknown_cost_requests,
                ],
            )
            .await
            .map_err(map_pg_err)?;
        }
        self.maybe_prune().await
    }

    pub async fn maybe_prune(&self) -> Vm2Result<()> {
        let now = self.store.now_ms();
        let next = self.store.jev_next_prune_at();
        let due = next.load(Ordering::SeqCst);
        if now >= due
            && next
                .compare_exchange(
                    due,
                    now + PRUNE_EVERY_MS,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .is_ok()
        {
            self.prune(now).await?;
        }
        Ok(())
    }

    pub async fn prune(&self, now_ms: i64) -> Vm2Result<(u64, u64)> {
        let c = self.store.get_conn().await?;
        let a = c
            .execute(
                "DELETE FROM jev_usage_events WHERE id IN (SELECT id FROM jev_usage_events WHERE created_at < $1 ORDER BY created_at, id LIMIT 500)",
                &[&iso_from_ms(now_ms - DETAIL_RETENTION_DAYS * 86_400_000)],
            )
            .await
            .map_err(map_pg_err)?;
        let cutoff_day =
            shanghai_usage_day(&iso_from_ms(now_ms - 90 * 86_400_000)).unwrap_or_default();
        let b = c
            .execute(
                "DELETE FROM jev_usage_totals WHERE period IN (SELECT period FROM jev_usage_totals WHERE period <> 'all' AND period < $1 LIMIT 32)",
                &[&cutoff_day],
            )
            .await
            .map_err(map_pg_err)?;
        Ok((a, b))
    }
}
