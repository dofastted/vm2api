//! PANELSTATS: the usage-log reads behind the stats dialogs.
//!
//! Ports usage-logs-repo.mjs (2.0.148.3):
//! - `costByModel({ vmId, accountId, since, until })` (:1690) — settled cost grouped by upstream
//!   model and billing band (slot detail `billing.by_model`, Gemini `/environments/:id/stats`);
//! - `vmUsageStats({ vmId, days })` (:1746) and `keyUsageStats({ apiKeyId, days })` (:1757) over the
//!   shared `_usageWindow` (:1929) — per-Shanghai-day history plus model / endpoint / slot ranks
//!   (Gemini stats dialog `usage_stats`, `GET /api/panel/api-keys/:id/stats`);
//! - `filterCond` (:463) / `timeCond` (:350) / `vmIdMatchCond` (:449, vm2-store `usage_health`).
//!
//! Node runs these on its synchronous PG path (`pg-sync-worker.mjs` → `translateSqliteToPg`): `?` →
//! `$n` in order and `strftime('%Y-%m-%d', created_at, '+8 hours')` →
//! `to_char((created_at)::timestamptz AT TIME ZONE 'Asia/Shanghai', 'YYYY-MM-DD')`
//! (sql-compat.mjs:322-356). The statements below are that translated text; parameters are text
//! (node-postgres sends strings untyped and every compared column is TEXT), so the same indexes
//! serve them: `idx_reqlog_key (api_key_id, created_at DESC)` for a key, `idx_reqlog_vm (vm_id,
//! created_at DESC)` for a slot (a `gemini:` id is a BitmapOr of two `vm_id` probes), with the same
//! time window (`created_at >= <Shanghai day start - (days-1)>`; `costByModel` has no window in Node
//! and none here). Rows go through [`crate::pgrow`] (node-postgres' INT8 / NUMERIC → number) and the
//! `Number(x || 0)` shaping of Node, in Node's key order.
//!
//! Differences: the three `_usageWindow` statements (and `costByModel`, which has no time window)
//! run in one read-only READ COMMITTED transaction with `SET LOCAL jit = off` (BILLPERF,
//! 75a841b0f): a heavy key's 30-day aggregate can cross `jit_above_cost`, and JIT only adds the LLVM
//! compile — the plan, row order and every sum are the same. READ COMMITTED gives each statement its
//! own snapshot, like Node's separate pool queries.

use crate::pgrow::rows_json;
use serde_json::{Map, Value, json};
use tokio_postgres::types::ToSql;
use vm2_store::Store;
use vm2_store::jscompat_local::{iso_from_ms, number_value, to_number, truthy};
use vm2_store::usage_health::{sla_error_pred, vm_id_match_cond};

const PROMPT_TOKENS_SQL: &str = "COALESCE(input_tokens, 0) + COALESCE(cache_read_tokens, 0) + COALESCE(cache_creation_tokens, 0)";
const TOTAL_TOKENS_SQL: &str = "COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0) + COALESCE(cache_read_tokens, 0) + COALESCE(cache_creation_tokens, 0)";
/// `UNPRICED_MODEL` (usage-log-preds.mjs:12).
const UNPRICED_MODEL: &str = "unpriced";
/// The model column of `costByModel` / `_usageWindow`'s `models` rank.
pub(crate) const MODEL_EXPR: &str =
    "COALESCE(NULLIF(upstream_model, ''), NULLIF(model, ''), NULLIF(requested_model, ''), '—')";
const DAY_MS: i64 = 86_400_000;

/// A filter of `filterCond({ since, until, vmId, accountId, apiKeyId })`.
#[derive(Clone, Copy, Debug, Default)]
pub struct Filter<'a> {
    pub since: Option<&'a str>,
    pub until: Option<&'a str>,
    pub vm_id: Option<&'a str>,
    pub account_id: Option<&'a str>,
    pub api_key_id: Option<&'a str>,
}

/// `new Date(x).toISOString()` of a bound (`None` = `Invalid Date` → Node's `toISOString` throws).
fn iso_bound(s: &str) -> Option<String> {
    vm2_store::jscompat_local::parse_date_ms(s).and_then(vm2_store::jscompat_local::try_iso_from_ms)
}

/// `filterCond(...)` → `(cond, params)` with `$n` placeholders from `$1`; `Err` where Node's
/// `new Date(bound).toISOString()` throws.
pub fn filter_cond(f: &Filter<'_>) -> Result<(String, Vec<String>), String> {
    let mut parts: Vec<String> = Vec::new();
    let mut params: Vec<String> = Vec::new();
    // `timeCond`: `if (since)` / `if (until)` (empty string is falsy).
    if let Some(s) = f.since.filter(|s| !s.is_empty()) {
        params.push(iso_bound(s).ok_or("Invalid time value")?);
        parts.push(format!("created_at >= ${}", params.len()));
    }
    if let Some(u) = f.until.filter(|s| !s.is_empty()) {
        params.push(iso_bound(u).ok_or("Invalid time value")?);
        parts.push(format!("created_at <= ${}", params.len()));
    }
    if let Some(v) = f.vm_id.filter(|s| !s.is_empty()) {
        let (sql, p) = vm_id_match_cond(v, params.len() + 1);
        parts.push(sql);
        params.extend(p);
    }
    if let Some(k) = f.api_key_id.filter(|s| !s.is_empty()) {
        params.push(k.to_owned());
        parts.push(format!("api_key_id = ${}", params.len()));
    }
    if let Some(a) = f.account_id.filter(|s| !s.is_empty()) {
        params.push(a.to_owned());
        params.push(a.to_owned());
        parts.push(format!(
            "(account_id = ${} OR final_account_id = ${})",
            params.len() - 1,
            params.len()
        ));
    }
    let cond = if parts.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", parts.join(" AND "))
    };
    Ok((cond, params))
}

/// The `costByModel` statement for a filter condition.
pub fn cost_by_model_sql(cond: &str) -> String {
    format!(
        "
      SELECT {MODEL_EXPR} AS model,
             CASE
               WHEN service_tier IS NULL OR service_tier IN ('', 'default', 'auto', 'standard') THEN NULL
               WHEN service_tier IN ('priority', 'fast') THEN 'fast'
               ELSE service_tier
             END AS service_tier,
             CASE WHEN speed = 'fast' THEN 'fast' ELSE NULL END AS speed,
             COALESCE(long_context, 0) AS long_context,
             COUNT(*) AS requests,
             SUM(CASE WHEN pricing_model = '{UNPRICED_MODEL}' THEN 1 ELSE 0 END) AS unpriced_requests,
             COALESCE(SUM(input_tokens), 0) AS input_tokens,
             COALESCE(SUM(output_tokens), 0) AS output_tokens,
             COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
             COALESCE(SUM(cache_creation_tokens), 0) AS cache_creation_tokens,
             COALESCE(SUM({PROMPT_TOKENS_SQL}), 0) AS prompt_tokens,
             COALESCE(SUM(input_cost), 0) AS input_cost,
             COALESCE(SUM(output_cost), 0) AS output_cost,
             COALESCE(SUM(cache_read_cost), 0) AS cache_read_cost,
             COALESCE(SUM(cache_creation_cost), 0) AS cache_creation_cost,
             COALESCE(SUM(actual_cost), 0) AS total_cost
      FROM usage_logs {cond}
      GROUP BY 1, 2, 3, 4
      ORDER BY total_cost DESC, requests DESC
      LIMIT 24
    "
    )
}

/// `_usageWindow`'s per-day history statement (after `translateSqliteToPg`).
pub fn history_sql(cond: &str) -> String {
    format!(
        "
      SELECT to_char((created_at)::timestamptz AT TIME ZONE 'Asia/Shanghai', 'YYYY-MM-DD') AS day,
             COUNT(*) AS requests,
             SUM(CASE WHEN {err} THEN 1 ELSE 0 END) AS errors,
             COALESCE(SUM(input_tokens), 0) AS input_tokens,
             COALESCE(SUM(output_tokens), 0) AS output_tokens,
             COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
             COALESCE(SUM(cache_creation_tokens), 0) AS cache_creation_tokens,
             COALESCE(SUM({PROMPT_TOKENS_SQL}), 0) AS prompt_tokens,
             COALESCE(SUM(actual_cost), 0) AS total_cost,
             COALESCE(SUM(duration_ms), 0) AS duration_ms_sum,
             SUM(CASE WHEN duration_ms IS NOT NULL THEN 1 ELSE 0 END) AS duration_n
      FROM usage_logs {cond}
      GROUP BY day ORDER BY day
    ",
        err = sla_error_pred()
    )
}

/// `_usageWindow`'s `group(expr, limit)` statement.
pub fn group_sql(expr: &str, cond: &str, limit: u32) -> String {
    format!(
        "
      SELECT {expr} AS name,
             COUNT(*) AS requests,
             COALESCE(SUM({TOTAL_TOKENS_SQL}), 0) AS tokens,
             COALESCE(SUM(actual_cost), 0) AS total_cost
      FROM usage_logs {cond}
      GROUP BY name ORDER BY requests DESC, total_cost DESC LIMIT {limit}
    "
    )
}

/// The third rank of `_usageWindow`: `endpoints` (slot) or `vms` (key).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rank {
    /// `vmUsageStats`: `COALESCE(NULLIF(path, ''), '—')`, 8 rows.
    Endpoints,
    /// `keyUsageStats`: `COALESCE(NULLIF(vm_id, ''), '—')`, 12 rows.
    Vms,
}

impl Rank {
    fn key(self) -> &'static str {
        match self {
            Rank::Endpoints => "endpoints",
            Rank::Vms => "vms",
        }
    }
    fn expr(self) -> &'static str {
        match self {
            Rank::Endpoints => "COALESCE(NULLIF(path, ''), '—')",
            Rank::Vms => "COALESCE(NULLIF(vm_id, ''), '—')",
        }
    }
    fn limit(self) -> u32 {
        match self {
            Rank::Endpoints => 8,
            Rank::Vms => 12,
        }
    }
}

/// `Math.max(1, Math.min(90, Math.floor(Number(days)) || 30))`.
pub fn window_span(days: f64) -> i64 {
    let f = days.floor();
    let d = if f == 0.0 || f.is_nan() { 30.0 } else { f };
    d.clamp(1.0, 90.0) as i64
}

/// `new Date(Date.parse(shanghaiDayStartIso()) - (span - 1) * 86400_000).toISOString()`.
pub fn window_since(now_ms: i64, span: i64) -> String {
    let day_start = crate::billing_stats::shanghai_day_start_iso(now_ms);
    let start = vm2_store::jscompat_local::parse_date_ms(&day_start).unwrap_or(0);
    iso_from_ms(start - (span - 1) * DAY_MS)
}

/// `Number(r[k] || 0)`.
fn n(r: &Value, k: &str) -> Value {
    match r.get(k) {
        Some(v) if truthy(v) => number_value(to_number(v)),
        _ => json!(0),
    }
}

/// `r[k] || null`.
fn or_null(r: &Value, k: &str) -> Value {
    match r.get(k) {
        Some(v) if truthy(v) => v.clone(),
        _ => Value::Null,
    }
}

fn obj(pairs: Vec<(&str, Value)>) -> Value {
    let mut m = Map::new();
    for (k, v) in pairs {
        m.insert(k.to_owned(), v);
    }
    Value::Object(m)
}

/// `costByModel`'s row mapping.
pub(crate) fn cost_row(r: &Value) -> Value {
    obj(vec![
        ("model", r.get("model").cloned().unwrap_or(Value::Null)),
        ("service_tier", or_null(r, "service_tier")),
        ("speed", or_null(r, "speed")),
        ("long_context", n(r, "long_context")),
        ("requests", n(r, "requests")),
        ("unpriced_requests", n(r, "unpriced_requests")),
        ("input_tokens", n(r, "input_tokens")),
        ("output_tokens", n(r, "output_tokens")),
        ("cache_read_tokens", n(r, "cache_read_tokens")),
        ("cache_creation_tokens", n(r, "cache_creation_tokens")),
        ("prompt_tokens", n(r, "prompt_tokens")),
        ("input_cost", n(r, "input_cost")),
        ("output_cost", n(r, "output_cost")),
        ("cache_read_cost", n(r, "cache_read_cost")),
        ("cache_creation_cost", n(r, "cache_creation_cost")),
        ("total_cost", n(r, "total_cost")),
    ])
}

pub(crate) fn history_row(r: &Value) -> Value {
    obj(vec![
        ("day", r.get("day").cloned().unwrap_or(Value::Null)),
        ("requests", n(r, "requests")),
        ("errors", n(r, "errors")),
        ("input_tokens", n(r, "input_tokens")),
        ("output_tokens", n(r, "output_tokens")),
        ("cache_read_tokens", n(r, "cache_read_tokens")),
        ("cache_creation_tokens", n(r, "cache_creation_tokens")),
        ("prompt_tokens", n(r, "prompt_tokens")),
        ("total_cost", n(r, "total_cost")),
        ("duration_ms_sum", n(r, "duration_ms_sum")),
        ("duration_n", n(r, "duration_n")),
    ])
}

pub(crate) fn group_row(r: &Value) -> Value {
    obj(vec![
        ("name", r.get("name").cloned().unwrap_or(Value::Null)),
        ("requests", n(r, "requests")),
        ("tokens", n(r, "tokens")),
        ("total_cost", n(r, "total_cost")),
    ])
}

/// `{ days: 0, since: null, history: [], models: [], [rankKey]: [] }`.
fn empty_window(rank: Rank) -> Value {
    obj(vec![
        ("days", json!(0)),
        ("since", Value::Null),
        ("history", json!([])),
        ("models", json!([])),
        (rank.key(), json!([])),
    ])
}

async fn query<C: deadpool_postgres::GenericClient>(
    c: &C,
    sql: &str,
    params: &[String],
) -> Result<Vec<Value>, String> {
    let refs: Vec<&(dyn ToSql + Sync)> = params.iter().map(|s| s as &(dyn ToSql + Sync)).collect();
    let rows = c.query(sql, &refs).await.map_err(|e| e.to_string())?;
    Ok(rows_json(&rows))
}

/// A read-only READ COMMITTED transaction with `SET LOCAL jit = off` (BILLPERF, 75a841b0f): each
/// statement still takes its own snapshot like Node's separate pool queries, the plan and every sum
/// are the same, only the LLVM compile of a large aggregate goes; `SET LOCAL` ends with the
/// transaction, so the pooled connection goes back clean.
async fn jit_off_tx(
    conn: &mut deadpool_postgres::Object,
) -> Result<deadpool_postgres::Transaction<'_>, String> {
    let tx = conn
        .build_transaction()
        .read_only(true)
        .start()
        .await
        .map_err(|e| e.to_string())?;
    tx.batch_execute("SET LOCAL jit = off")
        .await
        .map_err(|e| e.to_string())?;
    Ok(tx)
}

/// The stats reads over the store's heavy pool (the pool the other dashboard aggregates use).
#[derive(Clone)]
pub struct UsageStats {
    store: Store,
}

impl UsageStats {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    /// `costByModel(filter)` (`Err` where Node's statement / `toISOString` throws). No time window
    /// (Node has none: the slot's whole retained history), so it runs with `jit = off` too.
    pub async fn cost_by_model(&self, f: &Filter<'_>) -> Result<Value, String> {
        let (cond, params) = filter_cond(f)?;
        let mut conn = self.store.db().heavy().await.map_err(|e| e.to_string())?;
        let tx = jit_off_tx(&mut conn).await?;
        let rows = query(&tx, &cost_by_model_sql(&cond), &params).await?;
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(Value::Array(rows.iter().map(cost_row).collect()))
    }

    /// `vmUsageStats({ vmId, days })`.
    pub async fn vm_usage_stats(&self, vm_id: Option<&str>, days: f64) -> Result<Value, String> {
        self.usage_window(vm_id, None, days, Rank::Endpoints).await
    }

    /// `keyUsageStats({ apiKeyId, days })`.
    pub async fn key_usage_stats(
        &self,
        api_key_id: Option<&str>,
        days: f64,
    ) -> Result<Value, String> {
        self.usage_window(None, api_key_id, days, Rank::Vms).await
    }

    /// `_usageWindow({ vmId, apiKeyId, days, rankExpr, rankKey, rankLimit })`.
    pub async fn usage_window(
        &self,
        vm_id: Option<&str>,
        api_key_id: Option<&str>,
        days: f64,
        rank: Rank,
    ) -> Result<Value, String> {
        let vm_id = vm_id.filter(|s| !s.is_empty());
        let api_key_id = api_key_id.filter(|s| !s.is_empty());
        if vm_id.is_none() && api_key_id.is_none() {
            return Ok(empty_window(rank));
        }
        let span = window_span(days);
        let since = window_since(self.store.now_ms(), span);
        let (cond, params) = filter_cond(&Filter {
            since: Some(&since),
            vm_id,
            api_key_id,
            ..Default::default()
        })?;
        let mut conn = self.store.db().heavy().await.map_err(|e| e.to_string())?;
        let tx = jit_off_tx(&mut conn).await?;
        let history = query(&tx, &history_sql(&cond), &params).await?;
        let models = query(&tx, &group_sql(MODEL_EXPR, &cond, 12), &params).await?;
        let ranked = query(&tx, &group_sql(rank.expr(), &cond, rank.limit()), &params).await?;
        // Read-only: ending it either way changes nothing; commit keeps the pooled connection clean.
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(obj(vec![
            ("days", json!(span)),
            ("since", Value::String(since)),
            (
                "history",
                Value::Array(history.iter().map(history_row).collect()),
            ),
            (
                "models",
                Value::Array(models.iter().map(group_row).collect()),
            ),
            (
                rank.key(),
                Value::Array(ranked.iter().map(group_row).collect()),
            ),
        ]))
    }
}

/// `requestLog.keyUsageStats({ apiKeyId, days })` for `GET /api/panel/api-keys/:id/stats`.
pub struct PgKeyUsage(pub UsageStats);

#[async_trait::async_trait]
impl crate::services::KeyUsageStats for PgKeyUsage {
    async fn key_usage_stats(&self, api_key_id: &str, days: u32) -> Result<Value, String> {
        self.0
            .key_usage_stats(Some(api_key_id), f64::from(days))
            .await
    }
}
