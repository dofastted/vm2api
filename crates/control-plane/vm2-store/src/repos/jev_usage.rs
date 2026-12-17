//! `jev_usage_events` (with the additive `phase` column of PG migration `037`) +
//! `jev_usage_totals` (upstream `(period)` primary key and `017` `fillfactor = 70`, never altered).
//! Port of `src/lib/db/repos/jev-usage-repo.mjs`; the SQL is the same as
//! `gateway_store::vm2_risk_repo::jev_usage` (M2).
//!
//! Node recorded each JEV call with a synchronous 5-round-trip transaction on the main thread.
//! `record` here is one statement: a data-modifying CTE inserts the event and the same
//! statement adds the amounts to the `'all'` and Asia/Shanghai day rows with
//! `ON CONFLICT (period) DO UPDATE SET x = t.x + EXCLUDED.x` (row-locked additions, so
//! concurrent calls never lose counts). Totals merge both phases, exactly like Node; the
//! primary / shadow split is aggregated from `jev_usage_events` (detail retention window).

use crate::Store;
use crate::error::{Result, StoreError};
use crate::jscompat_local::iso_from_ms;
use crate::time::shanghai_usage_day;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::OnceLock;
use std::sync::atomic::Ordering;
use tokio_postgres::Row;

pub const DETAIL_RETENTION_DAYS: i64 = 30;
const PRUNE_EVERY_MS: i64 = 60_000;

/// One JEV call (`FIELDS` in Node).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct JevUsageEvent {
    pub id: String,
    pub created_at: String,
    pub request_id: String,
    pub provider: String,
    pub model: String,
    pub key_fingerprint: String,
    /// `primary` | `shadow` (CHECK constraint).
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

impl JevUsageEvent {
    fn from_row(r: &Row) -> Self {
        JevUsageEvent {
            id: r.get("id"),
            created_at: r.get("created_at"),
            request_id: r.get("request_id"),
            provider: r.get("provider"),
            model: r.get("model"),
            key_fingerprint: r.get("key_fingerprint"),
            phase: r.get("phase"),
            http_status: r.get("http_status"),
            outcome: r.get("outcome"),
            duration_ms: r.get("duration_ms"),
            input_tokens: r.get("input_tokens"),
            output_tokens: r.get("output_tokens"),
            estimated_cost_nano_usd: r.get("estimated_cost_nano_usd"),
            input_nano_usd_per_token: r.get("input_nano_usd_per_token"),
            output_nano_usd_per_token: r.get("output_nano_usd_per_token"),
            pricing_basis: r.get("pricing_basis"),
        }
    }
}

/// The seven counters (`COUNTS`).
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
    /// Amounts one event adds (Node `record`'s `amounts`).
    pub fn of_event(e: &JevUsageEvent) -> Self {
        JevTotals {
            requests: 1,
            successful: (e.outcome == "success") as i64,
            input_tokens: e.input_tokens.unwrap_or(0),
            output_tokens: e.output_tokens.unwrap_or(0),
            unknown_usage_requests: (e.input_tokens.is_none() || e.output_tokens.is_none()) as i64,
            estimated_cost_nano_usd: e.estimated_cost_nano_usd.unwrap_or(0),
            unknown_cost_requests: e.estimated_cost_nano_usd.is_none() as i64,
        }
    }
    fn add_row(&mut self, r: &Row) {
        self.requests += r.get::<_, i64>("requests");
        self.successful += r.get::<_, i64>("successful");
        self.input_tokens += r.get::<_, i64>("input_tokens");
        self.output_tokens += r.get::<_, i64>("output_tokens");
        self.unknown_usage_requests += r.get::<_, i64>("unknown_usage_requests");
        self.estimated_cost_nano_usd += r.get::<_, i64>("estimated_cost_nano_usd");
        self.unknown_cost_requests += r.get::<_, i64>("unknown_cost_requests");
    }
}

/// Per-phase counters over the retained `jev_usage_events` detail rows.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct JevPhases {
    pub primary: JevTotals,
    pub shadow: JevTotals,
}

/// `overview()`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JevOverview {
    pub started_at: Option<String>,
    pub day: String,
    pub timezone: String,
    pub total: JevTotals,
    pub today: JevTotals,
    pub phases: JevPhases,
    pub detail_retention_days: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JevCursor {
    pub created_at: String,
    pub id: String,
}

/// `list()` page.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JevPage {
    pub rows: Vec<JevUsageEvent>,
    pub has_more: bool,
    pub next_cursor: Option<JevCursor>,
}

/// Per-key aggregated totals over retained `jev_usage_events` rows (`PG_CONFIGURED_KEYS_TOTALS_SQL`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JevKeyTotals {
    pub requests: i64,
    pub successful: i64,
    pub estimated_cost_nano_usd: i64,
    pub unknown_cost_requests: i64,
}

/// Most recent `jev_usage_events` row for one configured key (`PG_CONFIGURED_KEYS_LATEST_SQL`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JevKeyLatest {
    pub created_at: String,
    pub http_status: Option<i32>,
    pub outcome: String,
}

/// Aggregated per-key totals + latest attempt keyed by `key_fingerprint`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JevKeyUsageStats {
    pub totals: HashMap<String, JevKeyTotals>,
    pub latest: HashMap<String, JevKeyLatest>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct JevListQuery {
    pub limit: Option<i64>,
    pub cursor_created_at: Option<String>,
    pub cursor_id: Option<String>,
    pub key_fingerprint: Option<String>,
}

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

/// Primary / shadow split over the retained detail rows (`jev_usage_totals` has no phase).
const PHASES_SQL: &str = "SELECT phase,
  COUNT(*)::bigint AS requests,
  COUNT(*) FILTER (WHERE outcome = 'success')::bigint AS successful,
  COALESCE(SUM(input_tokens), 0)::bigint AS input_tokens,
  COALESCE(SUM(output_tokens), 0)::bigint AS output_tokens,
  COUNT(*) FILTER (WHERE input_tokens IS NULL OR output_tokens IS NULL)::bigint AS unknown_usage_requests,
  COALESCE(SUM(estimated_cost_nano_usd), 0)::bigint AS estimated_cost_nano_usd,
  COUNT(*) FILTER (WHERE estimated_cost_nano_usd IS NULL)::bigint AS unknown_cost_requests
FROM jev_usage_events GROUP BY phase";

const CONFIGURED_KEYS_TOTALS_SQL: &str = "SELECT key_fingerprint,
  COUNT(*)::bigint AS requests,
  COUNT(*) FILTER (WHERE outcome = 'success')::bigint AS successful,
  COALESCE(SUM(estimated_cost_nano_usd), 0)::bigint AS estimated_cost_nano_usd,
  COUNT(*) FILTER (WHERE estimated_cost_nano_usd IS NULL)::bigint AS unknown_cost_requests
FROM jev_usage_events
WHERE key_fingerprint = ANY($1::text[])
GROUP BY key_fingerprint";

const CONFIGURED_KEYS_LATEST_SQL: &str = "SELECT DISTINCT ON (key_fingerprint)
  key_fingerprint, created_at, http_status, outcome
FROM jev_usage_events
WHERE key_fingerprint = ANY($1::text[])
ORDER BY key_fingerprint, created_at DESC, id DESC";

fn cursor_ts_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$").expect("regex"))
}
fn cursor_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-f0-9-]{36}$").expect("regex"))
}
fn key_fp_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-f0-9]{12}$").expect("regex"))
}

pub struct JevUsageRepo {
    store: Store,
}

impl JevUsageRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    /// Record one JEV call (event + both totals rows, one statement), then the bounded prune
    /// at most once a minute per process.
    pub async fn record(&self, e: &JevUsageEvent) -> Result<()> {
        let day = shanghai_usage_day(&e.created_at)
            .filter(|d| !d.is_empty() && d != "all")
            .ok_or_else(|| StoreError::Invalid(format!("invalid created_at {:?}", e.created_at)))?;
        let phase = if e.phase == "shadow" {
            "shadow"
        } else {
            "primary"
        };
        let a = JevTotals::of_event(e);
        {
            let c = self.store.db().log().await?;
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
            .await?;
        }
        self.maybe_prune().await
    }

    /// The bounded prune, at most once a minute per process (`nextPruneAt`).
    pub async fn maybe_prune(&self) -> Result<()> {
        let now = self.store.now_ms();
        let next = &self.store.inner.jev_next_prune_at;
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

    /// Both bounded deletes (≤500 events older than 30 days, ≤32 day rows older than 90 days).
    pub async fn prune(&self, now_ms: i64) -> Result<(u64, u64)> {
        let c = self.store.db().log().await?;
        let a = c
            .execute(
                "DELETE FROM jev_usage_events WHERE id IN (SELECT id FROM jev_usage_events WHERE created_at < $1 ORDER BY created_at,id LIMIT 500)",
                &[&iso_from_ms(now_ms - DETAIL_RETENTION_DAYS * 86_400_000)],
            )
            .await?;
        let cutoff_day =
            shanghai_usage_day(&iso_from_ms(now_ms - 90 * 86_400_000)).unwrap_or_default();
        let b = c
            .execute(
                "DELETE FROM jev_usage_totals WHERE period IN (SELECT period FROM jev_usage_totals WHERE period <> 'all' AND period < $1 LIMIT 32)",
                &[&cutoff_day],
            )
            .await?;
        Ok((a, b))
    }

    /// `overview()`.
    pub async fn overview(&self) -> Result<JevOverview> {
        let today = shanghai_usage_day(&self.store.now_iso()).unwrap_or_default();
        let c = self.store.db().hot().await?;
        let rows = c
            .query(
                "SELECT * FROM jev_usage_totals WHERE period IN ('all', $1)",
                &[&today],
            )
            .await?;
        let mut total = JevTotals::default();
        let mut daily = JevTotals::default();
        for r in &rows {
            let period: String = r.get("period");
            if period == "all" {
                total.add_row(r);
            } else {
                daily.add_row(r);
            }
        }
        let mut phases = JevPhases::default();
        for r in &c.query(PHASES_SQL, &[]).await? {
            match r.get::<_, String>("phase").as_str() {
                "shadow" => phases.shadow.add_row(r),
                _ => phases.primary.add_row(r),
            }
        }
        let started_at = c
            .query_opt("SELECT started_at FROM jev_usage_meta WHERE id=1", &[])
            .await?
            .map(|r| r.get::<_, String>(0));
        Ok(JevOverview {
            started_at,
            day: today,
            timezone: "Asia/Shanghai".to_string(),
            total,
            today: daily,
            phases,
            detail_retention_days: DETAIL_RETENTION_DAYS,
        })
    }

    /// Keyset page, newest first (`list()`); invalid cursors / fingerprints are rejected.
    pub async fn list(&self, q: &JevListQuery) -> Result<JevPage> {
        let limit = match q.limit {
            Some(l) if l != 0 => l.clamp(1, 100),
            _ => 50,
        };
        let cur_ts = q.cursor_created_at.clone().unwrap_or_default();
        let cur_id = q.cursor_id.clone().unwrap_or_default();
        let fp = q.key_fingerprint.clone().unwrap_or_default();
        let mut wh: Vec<String> = Vec::new();
        let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = Vec::new();
        if !cur_ts.is_empty() || !cur_id.is_empty() {
            if !cursor_ts_re().is_match(&cur_ts) || !cursor_id_re().is_match(&cur_id) {
                return Err(StoreError::Invalid("Invalid cursor".into()));
            }
            params.push(Box::new(cur_ts));
            params.push(Box::new(cur_id));
            wh.push(format!(
                "(created_at,id) < (${},${})",
                params.len() - 1,
                params.len()
            ));
        }
        if !fp.is_empty() {
            if !key_fp_re().is_match(&fp) {
                return Err(StoreError::Invalid("Invalid key fingerprint".into()));
            }
            params.push(Box::new(fp));
            wh.push(format!("key_fingerprint=${}", params.len()));
        }
        params.push(Box::new(limit + 1));
        let sql = format!(
            "SELECT id, created_at, request_id, provider, model, key_fingerprint, phase, http_status, outcome, duration_ms, \
             input_tokens, output_tokens, estimated_cost_nano_usd, input_nano_usd_per_token, output_nano_usd_per_token, pricing_basis \
             FROM jev_usage_events {} ORDER BY created_at DESC,id DESC LIMIT ${}",
            if wh.is_empty() {
                String::new()
            } else {
                format!("WHERE {}", wh.join(" AND "))
            },
            params.len()
        );
        let refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
            .iter()
            .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();
        let c = self.store.db().heavy().await?;
        let mut rows: Vec<JevUsageEvent> = c
            .query(&sql, &refs)
            .await?
            .iter()
            .map(JevUsageEvent::from_row)
            .collect();
        let more = rows.len() as i64 > limit;
        if more {
            rows.pop();
        }
        let next_cursor = if more {
            rows.last().map(|l| JevCursor {
                created_at: l.created_at.clone(),
                id: l.id.clone(),
            })
        } else {
            None
        };
        Ok(JevPage {
            rows,
            has_more: more,
            next_cursor,
        })
    }

    /// Per-key totals + latest attempt for the configured key fingerprints (`configuredKeysAsync`).
    pub async fn key_usage_stats(&self, fingerprints: &[String]) -> Result<JevKeyUsageStats> {
        if fingerprints.is_empty() {
            return Ok(JevKeyUsageStats::default());
        }
        let c = self.store.db().hot().await?;
        let totals_rows = c
            .query(CONFIGURED_KEYS_TOTALS_SQL, &[&fingerprints])
            .await?;
        let latest_rows = c
            .query(CONFIGURED_KEYS_LATEST_SQL, &[&fingerprints])
            .await?;
        let mut out = JevKeyUsageStats::default();
        for r in &totals_rows {
            let fp: String = r.get("key_fingerprint");
            out.totals.insert(
                fp,
                JevKeyTotals {
                    requests: r.get("requests"),
                    successful: r.get("successful"),
                    estimated_cost_nano_usd: r.get("estimated_cost_nano_usd"),
                    unknown_cost_requests: r.get("unknown_cost_requests"),
                },
            );
        }
        for r in &latest_rows {
            let fp: String = r.get("key_fingerprint");
            out.latest.insert(
                fp,
                JevKeyLatest {
                    created_at: r.get("created_at"),
                    http_status: r.get("http_status"),
                    outcome: r.get("outcome"),
                },
            );
        }
        Ok(out)
    }
}
