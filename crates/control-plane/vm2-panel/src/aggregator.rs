//! Dashboard usage aggregator: rolls `usage_logs` up into `usage_dashboard_hourly`, `_daily`,
//! `_hourly_users`, `_daily_users`, `_hourly_models`, `_hourly_accounts` under the PG advisory lock
//! `vm2api_dashboard_aggregator_v1` (shared with Node, so both never run at once).
//!
//! Ports `src/lib/db/pg/dashboard-aggregator.mjs` whole: `readDashboardRollupStateAsync` (:99-140),
//! `aggregateRangeInTx` (:142-491), `runChunkedBackfill` (:493-560), `markDashboardUsageDirty` /
//! idle state (:583-609), `resetWatermarkBefore` (:611-676), `runDashboardAggregation` (:678-1018),
//! `startDashboardAggregator` (:1020) as a vm2-jobs leader task (60 s, first run after 5 s); plus
//! `_buildTotalsRollupQuery` (request-log.mjs:1782-1903) for `totalsAsync`.
//!
//! Everything runs on one `heavy` pool connection; the SQL text is Node's, byte for byte except
//! the shared constants spelled out.

use crate::usage::UsageDeps;
use deadpool_postgres::GenericClient;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;
use vm2_store::jscompat_local::{iso_from_ms, parse_date_ms};

pub const AGG_LOCK_KEY: &str = "vm2api_dashboard_aggregator_v1";
pub const SCHEMA_VERSION_KEY: &str = "dashboard_rollup_schema_version";
pub const V2_WATERMARK_KEY: &str = "dashboard_rollup_v2_watermark";
pub const BACKFILL_CURSOR_KEY: &str = "dashboard_rollup_v2_backfill_cursor";
pub const SCHEMA_VERSION: i64 = 2;
pub const PRUNED_THROUGH_KEY: &str = "usage_logs_pruned_through";
/// Panel cache namespaces a finished pass invalidates.
pub const INVALIDATE_NAMESPACES: [&str; 5] = [
    "stats",
    "stats-filtered",
    "overview",
    "panel-totals",
    "logs-summary",
];
const DEFAULT_INTERVAL: Duration = Duration::from_secs(60);
const IDLE_RECONCILE_MS: i64 = 5 * 60_000;
const DEFAULT_BACKFILL_DAYS_PER_TICK: i64 = 7;
const OUTBOX_RETENTION_HOURS: i64 = 24;
const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 86_400_000;

/// Idle state of `runDashboardAggregation` (`localUsageDirty`, `lastReconcileAt`).
#[derive(Default)]
pub struct AggState {
    dirty: AtomicBool,
    last_reconcile_ms: AtomicI64,
}

impl AggState {
    pub fn new() -> Self {
        Self {
            dirty: AtomicBool::new(true),
            last_reconcile_ms: AtomicI64::new(0),
        }
    }
    /// `markDashboardUsageDirty()`.
    pub fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::SeqCst);
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct AggOptions {
    pub full_backfill: bool,
    pub allow_idle_skip: bool,
    pub reconcile_interval_ms: Option<i64>,
    pub backfill_days_per_tick: Option<i64>,
}

fn ignored_codes_sql() -> String {
    vm2_core::errors::class::ignored_error_sql_list()
}

const PROMPT_TOKENS_SQL: &str = "COALESCE(input_tokens, 0) + COALESCE(cache_read_tokens, 0) + COALESCE(cache_creation_tokens, 0)";
const TOTAL_TOKENS_SQL: &str = "COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0) + COALESCE(cache_read_tokens, 0) + COALESCE(cache_creation_tokens, 0)";
const FABLE_PRED_SQL: &str =
    "LOWER(COALESCE(NULLIF(TRIM(upstream_model), ''), TRIM(model), '')) LIKE '%fable%'";
const GEMINI_USAGE_VIA_LIST_SQL: &str = "('craggemini', 'gemini_api_key', 'gemini-images')";
const LIFETIME_ACCOUNT_SQL: &str = "COALESCE(NULLIF(usage_account_id, ''),
  NULLIF(NULLIF(COALESCE(NULLIF(final_account_id, ''), NULLIF(account_id, '')), COALESCE(vm_id, '')), '—'))";
const HAS_NEGATIVE_PRED: &str = "(COALESCE(u.input_tokens, 0) < 0 OR COALESCE(u.output_tokens, 0) < 0 OR COALESCE(u.cache_read_tokens, 0) < 0 OR COALESCE(u.cache_creation_tokens, 0) < 0 OR COALESCE(u.input_cost, 0) < 0 OR COALESCE(u.output_cost, 0) < 0 OR COALESCE(u.cache_read_cost, 0) < 0 OR COALESCE(u.cache_creation_cost, 0) < 0 OR COALESCE(u.actual_cost, 0) < 0)";

fn canonical_usage_vm_id_sql(vm: &str, via: &str) -> String {
    format!(
        "CASE WHEN LOWER(COALESCE({via}, '')) IN {GEMINI_USAGE_VIA_LIST_SQL} AND NULLIF({vm}, '') IS NOT NULL AND {vm} NOT LIKE 'gemini:%' THEN 'gemini:' || {vm} ELSE NULLIF({vm}, '') END"
    )
}

fn error_pred() -> String {
    vm2_store::usage_logs_view::error_pred()
}

fn success_pred() -> String {
    format!(
        "(status < 400 AND (error_code IS NULL OR error_code = '' OR error_code IN ({})))",
        ignored_codes_sql()
    )
}

fn sla_ok_pred() -> String {
    format!(
        "(status = 429 OR (error_code IS NOT NULL AND error_code != '' AND error_code IN ({})))",
        vm2_core::errors::class::sla_ok_error_sql_list()
    )
}

/// `parseSettingValue(raw)`.
fn parse_setting(raw: Option<&str>) -> Value {
    match raw {
        None | Some("") => Value::Null,
        Some(s) => serde_json::from_str(s).unwrap_or_else(|_| Value::String(s.to_owned())),
    }
}

/// `parseSchemaVersion(raw)`.
fn parse_schema_version(raw: Option<&str>) -> i64 {
    let n = match parse_setting(raw) {
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => vm2_store::jscompat_local::string_to_number(&s),
        Value::Bool(b) => b as i64 as f64,
        Value::Null => 0.0,
        _ => f64::NAN,
    };
    if n.is_finite() && n >= 0.0 {
        n.floor() as i64
    } else {
        0
    }
}

fn setting_str(raw: Option<&str>) -> String {
    match parse_setting(raw) {
        Value::String(s) => s.trim().to_owned(),
        _ => String::new(),
    }
}

type PgErr = tokio_postgres::Error;

/// node-postgres sends every parameter as text and lets the server cast (`$1::timestamptz`); a typed
/// client would have to bind a timestamp. Cast placeholders through text so the bound `String`s work
/// and the server performs exactly Node's conversion.
fn text_params(sql: &str) -> String {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(r"(\$\d+)::(timestamptz|date)").unwrap_or_else(|_| unreachable!())
    });
    re.replace_all(sql, "$1::text::$2").into_owned()
}

async fn upsert_setting<C: GenericClient>(
    c: &C,
    key: &str,
    value: &Value,
    now_iso: &str,
) -> Result<(), PgErr> {
    let text = vm2_store::jscompat_local::json_stringify(value);
    c.execute(
        "INSERT INTO settings (key, value, updated_at)
     VALUES ($1, $2, $3)
     ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at",
        &[&key, &text, &now_iso],
    )
    .await
    .map(|_| ())
}

async fn mark_schema_ready<C: GenericClient>(
    c: &C,
    watermark: Option<&str>,
    now_iso: &str,
) -> Result<(), PgErr> {
    upsert_setting(c, SCHEMA_VERSION_KEY, &json!(SCHEMA_VERSION), now_iso).await?;
    if let Some(w) = watermark.map(str::trim).filter(|w| !w.is_empty()) {
        upsert_setting(c, V2_WATERMARK_KEY, &json!(w), now_iso).await?;
    }
    c.execute(
        "DELETE FROM settings WHERE key = $1",
        &[&BACKFILL_CURSOR_KEY],
    )
    .await
    .map(|_| ())
}

/// Rollup readiness (`readDashboardRollupStateAsync`).
#[derive(Clone, Debug, Default)]
pub struct RollupState {
    pub version: i64,
    pub ready: bool,
    pub sealed_hour_ms: Option<i64>,
    pub sealed_day_ms: Option<i64>,
    pub pruned_through_ms: Option<i64>,
}

pub async fn read_rollup_state<C: GenericClient>(c: &C) -> Option<RollupState> {
    let row = c
        .query_one(
            "SELECT
         (SELECT last_aggregated_at FROM usage_dashboard_aggregation_watermark WHERE id = 1) AS last_aggregated_at,
         (SELECT value FROM settings WHERE key = $1) AS rollup_version,
         (SELECT value FROM settings WHERE key = $2) AS pruned_val,
         (SELECT value FROM settings WHERE key = $3) AS v2_watermark",
            &[&SCHEMA_VERSION_KEY, &PRUNED_THROUGH_KEY, &V2_WATERMARK_KEY],
        )
        .await
        .ok()?;
    let get = |i: usize| -> Option<String> { row.try_get::<_, Option<String>>(i).ok().flatten() };
    let version = parse_schema_version(get(1).as_deref());
    let wm = get(0).map(|s| s.trim().to_owned()).unwrap_or_default();
    let wm_ms = parse_date_ms(&wm);
    let v2 = setting_str(get(3).as_deref());
    let v2_ms = if v2.is_empty() {
        None
    } else {
        parse_date_ms(&v2)
    };
    let covers = matches!((wm_ms, v2_ms), (Some(a), Some(b)) if b >= a);
    let sealed_hour = wm_ms.map(|m| m.div_euclid(HOUR_MS) * HOUR_MS);
    let sealed_day = sealed_hour.map(|h| h.div_euclid(DAY_MS) * DAY_MS);
    let pruned = setting_str(get(2).as_deref());
    let pruned_ms = if pruned.is_empty() {
        None
    } else {
        parse_date_ms(&pruned)
    };
    Some(RollupState {
        version,
        ready: version >= SCHEMA_VERSION && covers && sealed_hour.is_some(),
        sealed_hour_ms: sealed_hour,
        sealed_day_ms: sealed_day,
        pruned_through_ms: pruned_ms,
    })
}

/// `aggregateRangeInTx(client, { hourlySinceIso, hourlyUntilIso, dailySinceIso, dailyUntilIso })`.
async fn aggregate_range<C: GenericClient>(
    c: &C,
    hourly_since: &str,
    hourly_until: &str,
    daily_since: &str,
    daily_until: &str,
) -> Result<(u64, u64), PgErr> {
    let mut hp: Vec<String> = Vec::new();
    let mut hc: Vec<String> = Vec::new();
    let mut ad: Vec<String> = Vec::new();
    if !hourly_since.is_empty() {
        hp.push(hourly_since.to_owned());
        hc.push(format!("u.created_at >= ${}", hp.len()));
        ad.push(format!("bucket_start >= ${}::timestamptz", hp.len()));
    }
    if !hourly_until.is_empty() {
        hp.push(hourly_until.to_owned());
        hc.push(format!("u.created_at < ${}", hp.len()));
        ad.push(format!("bucket_start < ${}::timestamptz", hp.len()));
    }
    let hourly_where_u = if hc.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", hc.join(" AND "))
    };
    let acct_del_where = if ad.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", ad.join(" AND "))
    };
    let mut dp: Vec<String> = Vec::new();
    let mut dh: Vec<String> = Vec::new();
    let mut dd: Vec<String> = Vec::new();
    if !daily_since.is_empty() {
        dp.push(daily_since.to_owned());
        dh.push(format!("bucket_start >= ${}::timestamptz", dp.len()));
        dd.push(format!(
            "bucket_date >= (${}::timestamptz AT TIME ZONE 'UTC')::date",
            dp.len()
        ));
    }
    if !daily_until.is_empty() {
        dp.push(daily_until.to_owned());
        dh.push(format!("bucket_start < ${}::timestamptz", dp.len()));
        dd.push(format!(
            "bucket_date < (${}::timestamptz AT TIME ZONE 'UTC')::date",
            dp.len()
        ));
    }
    let daily_hourly_where = if dh.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", dh.join(" AND "))
    };
    let daily_hourly_where_u = if dh.is_empty() {
        String::new()
    } else {
        format!(
            "WHERE {}",
            dh.iter()
                .map(|c| format!("u.{c}"))
                .collect::<Vec<_>>()
                .join(" AND ")
        )
    };
    let daily_date_where = if dd.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", dd.join(" AND "))
    };
    let hp_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = hp
        .iter()
        .map(|s| s as &(dyn tokio_postgres::types::ToSql + Sync))
        .collect();
    let dp_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = dp
        .iter()
        .map(|s| s as &(dyn tokio_postgres::types::ToSql + Sync))
        .collect();

    // Never execute an unbounded DELETE: preserve pre-pruned historical buckets.
    if acct_del_where.is_empty() {
        c.execute(
            "DELETE FROM usage_dashboard_hourly_accounts WHERE bucket_start >= (SELECT date_trunc('hour', MIN(created_at::timestamptz)) FROM usage_logs)",
            &[],
        )
        .await?;
    } else {
        c.execute(
            &text_params(&format!(
                "DELETE FROM usage_dashboard_hourly_accounts {acct_del_where}"
            )),
            &hp_refs,
        )
        .await?;
    }
    let ign = ignored_codes_sql();
    let agg_error = format!(
        "(u.status >= 400 OR (u.error_code IS NOT NULL AND u.error_code <> '' AND u.error_code NOT IN ({ign})))"
    );
    let sla_success = format!("({} OR {})", success_pred(), sla_ok_pred());
    let sla_error = format!("({} AND NOT ({}))", error_pred(), sla_ok_pred());
    let unpriced = format!("pricing_model = 'unpriced' AND ({TOTAL_TOKENS_SQL}) > 0");
    let canon = canonical_usage_vm_id_sql("u.vm_id", "u.via");
    let hourly_sql = format!(
        "
        WITH base AS MATERIALIZED (
          SELECT
            date_trunc('hour', u.created_at::timestamptz) AS bucket_start,
            NULLIF(u.user_id, '') AS user_id,
            COALESCE(NULLIF(u.model, ''), '__unknown__') AS model,
            COALESCE(NULLIF(u.final_account_id, ''), NULLIF(u.account_id, ''), u.vm_id, '—') AS account_id,
            COALESCE({canon}, '') AS vm_id,
            COALESCE({LIFETIME_ACCOUNT_SQL}, '') AS lifetime_account_id,
            CASE WHEN {FABLE_PRED_SQL} THEN 1 ELSE 0 END AS is_fable,
            CASE WHEN {agg_error} THEN 1 ELSE 0 END AS is_error,
            CASE WHEN {sla_success} THEN 1 ELSE 0 END AS is_sla_success,
            CASE WHEN {sla_error} THEN 1 ELSE 0 END AS is_sla_error,
            CASE WHEN {unpriced} THEN 1 ELSE 0 END AS is_unpriced,
            CASE WHEN {HAS_NEGATIVE_PRED} THEN 1 ELSE 0 END AS is_negative,
            u.input_tokens,
            u.output_tokens,
            u.cache_creation_tokens,
            u.cache_creation_5m_tokens,
            u.cache_creation_1h_tokens,
            u.cache_read_tokens,
            ({PROMPT_TOKENS_SQL}) AS prompt_tokens,
            u.input_cost,
            u.output_cost,
            u.cache_read_cost,
            u.cache_creation_cost,
            u.total_cost,
            u.actual_cost,
            u.duration_ms,
            u.first_token_ms
          FROM usage_logs u
          {hourly_where_u}
        ),
        ins_hourly_users AS (
          INSERT INTO usage_dashboard_hourly_users (bucket_start, user_id)
          SELECT DISTINCT bucket_start, user_id
          FROM base
          WHERE user_id IS NOT NULL
          ON CONFLICT (bucket_start, user_id) DO NOTHING
        ),
        ins_hourly_models AS (
          INSERT INTO usage_dashboard_hourly_models (
            bucket_start, model, total_requests, error_requests, input_tokens, output_tokens,
            cache_creation_tokens, cache_creation_5m_tokens, cache_creation_1h_tokens,
            cache_read_tokens, total_cost, actual_cost,
            total_duration_ms, duration_count, total_ttft_ms, ttft_count
          )
          SELECT
            u.bucket_start,
            u.model,
            COUNT(*)::bigint AS total_requests,
            SUM(u.is_error)::bigint AS error_requests,
            COALESCE(SUM(u.input_tokens), 0)::bigint AS input_tokens,
            COALESCE(SUM(u.output_tokens), 0)::bigint AS output_tokens,
            COALESCE(SUM(u.cache_creation_tokens), 0)::bigint AS cache_creation_tokens,
            COALESCE(SUM(u.cache_creation_5m_tokens), 0)::bigint AS cache_creation_5m_tokens,
            COALESCE(SUM(u.cache_creation_1h_tokens), 0)::bigint AS cache_creation_1h_tokens,
            COALESCE(SUM(u.cache_read_tokens), 0)::bigint AS cache_read_tokens,
            COALESCE(SUM(u.total_cost), 0)::double precision AS total_cost,
            COALESCE(SUM(u.actual_cost), 0)::double precision AS actual_cost,
            COALESCE(SUM(u.duration_ms), 0)::bigint AS total_duration_ms,
            COUNT(u.duration_ms)::bigint AS duration_count,
            COALESCE(SUM(u.first_token_ms), 0)::bigint AS total_ttft_ms,
            COUNT(u.first_token_ms)::bigint AS ttft_count
          FROM base u
          GROUP BY 1, 2
          ON CONFLICT (bucket_start, model) DO UPDATE SET
            total_requests = EXCLUDED.total_requests,
            error_requests = EXCLUDED.error_requests,
            input_tokens = EXCLUDED.input_tokens,
            output_tokens = EXCLUDED.output_tokens,
            cache_creation_tokens = EXCLUDED.cache_creation_tokens,
            cache_creation_5m_tokens = EXCLUDED.cache_creation_5m_tokens,
            cache_creation_1h_tokens = EXCLUDED.cache_creation_1h_tokens,
            cache_read_tokens = EXCLUDED.cache_read_tokens,
            total_cost = EXCLUDED.total_cost,
            actual_cost = EXCLUDED.actual_cost,
            total_duration_ms = EXCLUDED.total_duration_ms,
            duration_count = EXCLUDED.duration_count,
            total_ttft_ms = EXCLUDED.total_ttft_ms,
            ttft_count = EXCLUDED.ttft_count
        ),
        ins_hourly_accounts AS (
          INSERT INTO usage_dashboard_hourly_accounts (
            bucket_start, account_id, vm_id, lifetime_account_id, is_fable, has_negative,
            total_requests, sla_success, sla_errors, unpriced,
            input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, prompt_tokens,
            input_cost, output_cost, cache_read_cost, cache_creation_cost, total_cost,
            updated_at
          )
          SELECT
            u.bucket_start,
            u.account_id,
            u.vm_id,
            u.lifetime_account_id,
            u.is_fable::smallint AS is_fable,
            MAX(u.is_negative)::smallint AS has_negative,
            COUNT(*)::bigint AS total_requests,
            COALESCE(SUM(u.is_sla_success), 0)::bigint AS sla_success,
            COALESCE(SUM(u.is_sla_error), 0)::bigint AS sla_errors,
            COALESCE(SUM(u.is_unpriced), 0)::bigint AS unpriced,
            COALESCE(SUM(u.input_tokens), 0)::bigint AS input_tokens,
            COALESCE(SUM(u.output_tokens), 0)::bigint AS output_tokens,
            COALESCE(SUM(u.cache_read_tokens), 0)::bigint AS cache_read_tokens,
            COALESCE(SUM(u.cache_creation_tokens), 0)::bigint AS cache_creation_tokens,
            COALESCE(SUM(u.prompt_tokens), 0)::bigint AS prompt_tokens,
            COALESCE(SUM(u.input_cost), 0)::double precision AS input_cost,
            COALESCE(SUM(u.output_cost), 0)::double precision AS output_cost,
            COALESCE(SUM(u.cache_read_cost), 0)::double precision AS cache_read_cost,
            COALESCE(SUM(u.cache_creation_cost), 0)::double precision AS cache_creation_cost,
            -- Account buckets have only one spend column. Keep the settled amount after log expiry.
            COALESCE(SUM(u.actual_cost), 0)::double precision AS total_cost,
            NOW()
          FROM base u
          GROUP BY 1, 2, 3, 4, 5
          ON CONFLICT (bucket_start, account_id, vm_id, lifetime_account_id, is_fable) DO UPDATE SET
            has_negative = EXCLUDED.has_negative,
            total_requests = EXCLUDED.total_requests,
            sla_success = EXCLUDED.sla_success,
            sla_errors = EXCLUDED.sla_errors,
            unpriced = EXCLUDED.unpriced,
            input_tokens = EXCLUDED.input_tokens,
            output_tokens = EXCLUDED.output_tokens,
            cache_read_tokens = EXCLUDED.cache_read_tokens,
            cache_creation_tokens = EXCLUDED.cache_creation_tokens,
            prompt_tokens = EXCLUDED.prompt_tokens,
            input_cost = EXCLUDED.input_cost,
            output_cost = EXCLUDED.output_cost,
            cache_read_cost = EXCLUDED.cache_read_cost,
            cache_creation_cost = EXCLUDED.cache_creation_cost,
            total_cost = EXCLUDED.total_cost,
            updated_at = NOW()
        )
        INSERT INTO usage_dashboard_hourly (
          bucket_start, total_requests, error_requests, input_tokens, output_tokens,
          cache_creation_tokens, cache_creation_5m_tokens, cache_creation_1h_tokens,
          cache_read_tokens, input_cost, output_cost, cache_read_cost, cache_creation_cost,
          total_cost, actual_cost,
          total_duration_ms, duration_count, total_ttft_ms, ttft_count,
          active_users, updated_at
        )
        SELECT
          u.bucket_start,
          COUNT(*)::bigint AS total_requests,
          SUM(u.is_error)::bigint AS error_requests,
          COALESCE(SUM(u.input_tokens), 0)::bigint AS input_tokens,
          COALESCE(SUM(u.output_tokens), 0)::bigint AS output_tokens,
          COALESCE(SUM(u.cache_creation_tokens), 0)::bigint AS cache_creation_tokens,
          COALESCE(SUM(u.cache_creation_5m_tokens), 0)::bigint AS cache_creation_5m_tokens,
          COALESCE(SUM(u.cache_creation_1h_tokens), 0)::bigint AS cache_creation_1h_tokens,
          COALESCE(SUM(u.cache_read_tokens), 0)::bigint AS cache_read_tokens,
          COALESCE(SUM(u.input_cost), 0)::double precision AS input_cost,
          COALESCE(SUM(u.output_cost), 0)::double precision AS output_cost,
          COALESCE(SUM(u.cache_read_cost), 0)::double precision AS cache_read_cost,
          COALESCE(SUM(u.cache_creation_cost), 0)::double precision AS cache_creation_cost,
          COALESCE(SUM(u.total_cost), 0)::double precision AS total_cost,
          COALESCE(SUM(u.actual_cost), 0)::double precision AS actual_cost,
          COALESCE(SUM(u.duration_ms), 0)::bigint AS total_duration_ms,
          COUNT(u.duration_ms)::bigint AS duration_count,
          COALESCE(SUM(u.first_token_ms), 0)::bigint AS total_ttft_ms,
          COUNT(u.first_token_ms)::bigint AS ttft_count,
          COUNT(DISTINCT u.user_id)::bigint AS active_users,
          NOW()
        FROM base u
        GROUP BY 1
        ON CONFLICT (bucket_start) DO UPDATE SET
          total_requests = EXCLUDED.total_requests,
          error_requests = EXCLUDED.error_requests,
          input_tokens = EXCLUDED.input_tokens,
          output_tokens = EXCLUDED.output_tokens,
          cache_creation_tokens = EXCLUDED.cache_creation_tokens,
          cache_creation_5m_tokens = EXCLUDED.cache_creation_5m_tokens,
          cache_creation_1h_tokens = EXCLUDED.cache_creation_1h_tokens,
          cache_read_tokens = EXCLUDED.cache_read_tokens,
          input_cost = EXCLUDED.input_cost,
          output_cost = EXCLUDED.output_cost,
          cache_read_cost = EXCLUDED.cache_read_cost,
          cache_creation_cost = EXCLUDED.cache_creation_cost,
          total_cost = EXCLUDED.total_cost,
          actual_cost = EXCLUDED.actual_cost,
          total_duration_ms = EXCLUDED.total_duration_ms,
          duration_count = EXCLUDED.duration_count,
          total_ttft_ms = EXCLUDED.total_ttft_ms,
          ttft_count = EXCLUDED.ttft_count,
          active_users = EXCLUDED.active_users,
          updated_at = NOW()
        "
    );
    let hourly = c.execute(&text_params(&hourly_sql), &hp_refs).await?;
    c.execute(
        &text_params(&format!(
            "
        INSERT INTO usage_dashboard_daily_users (bucket_date, user_id)
        SELECT DISTINCT
          (bucket_start AT TIME ZONE 'UTC')::date AS bucket_date,
          user_id
        FROM usage_dashboard_hourly_users
        {daily_hourly_where}
        ON CONFLICT (bucket_date, user_id) DO NOTHING
        "
        )),
        &dp_refs,
    )
    .await?;
    let daily_sql = format!(
        "
        INSERT INTO usage_dashboard_daily (
          bucket_date, total_requests, error_requests, input_tokens, output_tokens,
          cache_creation_tokens, cache_creation_5m_tokens, cache_creation_1h_tokens,
          cache_read_tokens, input_cost, output_cost, cache_read_cost, cache_creation_cost,
          total_cost, actual_cost,
          total_duration_ms, duration_count, total_ttft_ms, ttft_count,
          active_users, updated_at
        )
        SELECT
          d.bucket_date,
          d.total_requests,
          d.error_requests,
          d.input_tokens,
          d.output_tokens,
          d.cache_creation_tokens,
          d.cache_creation_5m_tokens,
          d.cache_creation_1h_tokens,
          d.cache_read_tokens,
          d.input_cost,
          d.output_cost,
          d.cache_read_cost,
          d.cache_creation_cost,
          d.total_cost,
          d.actual_cost,
          d.total_duration_ms,
          d.duration_count,
          d.total_ttft_ms,
          d.ttft_count,
          COALESCE(du.active_users, 0)::bigint AS active_users,
          NOW()
        FROM (
          SELECT
            (u.bucket_start AT TIME ZONE 'UTC')::date AS bucket_date,
            COALESCE(SUM(u.total_requests), 0)::bigint AS total_requests,
            COALESCE(SUM(u.error_requests), 0)::bigint AS error_requests,
            COALESCE(SUM(u.input_tokens), 0)::bigint AS input_tokens,
            COALESCE(SUM(u.output_tokens), 0)::bigint AS output_tokens,
            COALESCE(SUM(u.cache_creation_tokens), 0)::bigint AS cache_creation_tokens,
            COALESCE(SUM(u.cache_creation_5m_tokens), 0)::bigint AS cache_creation_5m_tokens,
            COALESCE(SUM(u.cache_creation_1h_tokens), 0)::bigint AS cache_creation_1h_tokens,
            COALESCE(SUM(u.cache_read_tokens), 0)::bigint AS cache_read_tokens,
            COALESCE(SUM(u.input_cost), 0)::double precision AS input_cost,
            COALESCE(SUM(u.output_cost), 0)::double precision AS output_cost,
            COALESCE(SUM(u.cache_read_cost), 0)::double precision AS cache_read_cost,
            COALESCE(SUM(u.cache_creation_cost), 0)::double precision AS cache_creation_cost,
            COALESCE(SUM(u.total_cost), 0)::double precision AS total_cost,
            COALESCE(SUM(u.actual_cost), 0)::double precision AS actual_cost,
            COALESCE(SUM(u.total_duration_ms), 0)::bigint AS total_duration_ms,
            COALESCE(SUM(u.duration_count), 0)::bigint AS duration_count,
            COALESCE(SUM(u.total_ttft_ms), 0)::bigint AS total_ttft_ms,
            COALESCE(SUM(u.ttft_count), 0)::bigint AS ttft_count
          FROM usage_dashboard_hourly u
          {daily_hourly_where_u}
          GROUP BY 1
        ) d
        LEFT JOIN (
          SELECT bucket_date, COUNT(*)::bigint AS active_users
          FROM usage_dashboard_daily_users
          {daily_date_where}
          GROUP BY 1
        ) du ON du.bucket_date = d.bucket_date
        ON CONFLICT (bucket_date) DO UPDATE SET
          total_requests = EXCLUDED.total_requests,
          error_requests = EXCLUDED.error_requests,
          input_tokens = EXCLUDED.input_tokens,
          output_tokens = EXCLUDED.output_tokens,
          cache_creation_tokens = EXCLUDED.cache_creation_tokens,
          cache_creation_5m_tokens = EXCLUDED.cache_creation_5m_tokens,
          cache_creation_1h_tokens = EXCLUDED.cache_creation_1h_tokens,
          cache_read_tokens = EXCLUDED.cache_read_tokens,
          input_cost = EXCLUDED.input_cost,
          output_cost = EXCLUDED.output_cost,
          cache_read_cost = EXCLUDED.cache_read_cost,
          cache_creation_cost = EXCLUDED.cache_creation_cost,
          total_cost = EXCLUDED.total_cost,
          actual_cost = EXCLUDED.actual_cost,
          total_duration_ms = EXCLUDED.total_duration_ms,
          duration_count = EXCLUDED.duration_count,
          total_ttft_ms = EXCLUDED.total_ttft_ms,
          ttft_count = EXCLUDED.ttft_count,
          active_users = EXCLUDED.active_users,
          updated_at = NOW()
        "
    );
    let daily = c.execute(&text_params(&daily_sql), &dp_refs).await?;
    Ok((hourly, daily))
}

async fn first_created_at<C: GenericClient>(
    c: &C,
    sql: &str,
    params: &[&(dyn tokio_postgres::types::ToSql + Sync)],
) -> Result<Option<String>, PgErr> {
    Ok(c.query_opt(sql, params)
        .await?
        .and_then(|r| r.try_get::<_, Option<String>>(0).ok().flatten()))
}

struct Backfill {
    chunks: i64,
    hourly: u64,
    daily: u64,
    complete: bool,
}

fn resolve_full_backfill_start_ms(
    min_ms: Option<i64>,
    latest_ms: Option<i64>,
    pruned_through_ms: Option<i64>,
    schema_version: i64,
) -> Option<i64> {
    let min_hour = min_ms?.div_euclid(HOUR_MS) * HOUR_MS;
    if schema_version >= SCHEMA_VERSION
        && let Some(pruned) = pruned_through_ms
    {
        let unpruned_hour = (pruned + HOUR_MS - 1).div_euclid(HOUR_MS) * HOUR_MS;
        if latest_ms.is_none_or(|latest| unpruned_hour <= latest) {
            return Some(min_hour.max(unpruned_hour));
        }
    }
    Some(min_hour)
}

/// `runChunkedBackfill(client, { startMs, endMs, maxChunks, saveCursor })`.
async fn chunked_backfill(
    c: &mut deadpool_postgres::Object,
    start_ms: i64,
    end_ms: i64,
    max_chunks: i64,
    save_cursor: bool,
    now_iso: &str,
) -> Result<Backfill, PgErr> {
    let mut cursor = start_ms;
    let mut out = Backfill {
        chunks: 0,
        hourly: 0,
        daily: 0,
        complete: false,
    };
    let end_iso = iso_from_ms(end_ms);
    while out.chunks < max_chunks && cursor < end_ms {
        let next = first_created_at(
            &*c,
            "SELECT created_at FROM usage_logs WHERE created_at >= $1 AND created_at < $2 ORDER BY created_at ASC LIMIT 1",
            &[&iso_from_ms(cursor), &end_iso],
        )
        .await?;
        let Some(next) = next else {
            cursor = end_ms;
            break;
        };
        let Some(next_ms) = parse_date_ms(&next) else {
            break;
        };
        let chunk_start = cursor.max(next_ms.div_euclid(DAY_MS) * DAY_MS);
        let chunk_day_start = chunk_start.div_euclid(DAY_MS) * DAY_MS;
        let chunk_end = end_ms.min(chunk_day_start + DAY_MS);
        let (cs, ce, ds) = (
            iso_from_ms(chunk_start),
            iso_from_ms(chunk_end),
            iso_from_ms(chunk_day_start),
        );
        let tx = c.transaction().await?;
        let (h, d) = aggregate_range(&tx, &cs, &ce, &ds, &ce).await?;
        out.hourly += h;
        out.daily += d;
        if save_cursor && chunk_end < end_ms {
            upsert_setting(&tx, BACKFILL_CURSOR_KEY, &json!(ce), now_iso).await?;
        }
        tx.commit().await?;
        cursor = chunk_end;
        out.chunks += 1;
    }
    if cursor < end_ms {
        let rem = c
            .query_opt(
                "SELECT 1 AS ok FROM usage_logs WHERE created_at >= $1 AND created_at < $2 LIMIT 1",
                &[&iso_from_ms(cursor), &end_iso],
            )
            .await?;
        if rem.is_none() {
            cursor = end_ms;
        }
    }
    out.complete = cursor >= end_ms;
    Ok(out)
}

/// Result of one pass (`runDashboardAggregation` return value).
#[derive(Clone, Debug, PartialEq)]
pub struct AggResult {
    pub skipped: bool,
    pub reason: Option<&'static str>,
    pub hourly_buckets: u64,
    pub daily_buckets: u64,
    pub latest_at: String,
    pub schema_version: i64,
    pub backfill_complete: bool,
    pub backfill_chunks: i64,
}

impl AggResult {
    fn skipped(reason: &'static str) -> Self {
        Self {
            skipped: true,
            reason: Some(reason),
            hourly_buckets: 0,
            daily_buckets: 0,
            latest_at: String::new(),
            schema_version: 0,
            backfill_complete: false,
            backfill_chunks: 0,
        }
    }
}

/// `runDashboardAggregation(pool, opts)`.
pub async fn run_aggregation(
    d: &UsageDeps,
    state: &AggState,
    opts: AggOptions,
) -> Result<AggResult, String> {
    let now = d.store.now_ms();
    let now_iso = iso_from_ms(now);
    let reconcile_ms = opts
        .reconcile_interval_ms
        .unwrap_or(IDLE_RECONCILE_MS)
        .max(0);
    let last = state.last_reconcile_ms.load(Ordering::SeqCst);
    let reconcile_due = last == 0 || now - last >= reconcile_ms;
    let dirty = opts.full_backfill || state.dirty.load(Ordering::SeqCst);
    let mut c = d.store.db().heavy().await.map_err(|e| e.to_string())?;
    let locked: bool = c
        .query_one(
            "SELECT pg_try_advisory_lock(hashtext($1)) AS locked",
            &[&AGG_LOCK_KEY],
        )
        .await
        .map_err(|e| e.to_string())?
        .try_get(0)
        .unwrap_or(false);
    if !locked {
        return Ok(AggResult::skipped("lock_busy"));
    }
    let out = run_locked(d, state, opts, &mut c, now, &now_iso, reconcile_due, dirty).await;
    let _ = c
        .execute("SELECT pg_advisory_unlock(hashtext($1))", &[&AGG_LOCK_KEY])
        .await;
    if out.is_err() {
        state.mark_dirty();
    }
    out.map_err(|e| format!("{e}: {e:?}"))
}

#[allow(clippy::too_many_arguments)]
async fn run_locked(
    d: &UsageDeps,
    state: &AggState,
    opts: AggOptions,
    c: &mut deadpool_postgres::Object,
    now: i64,
    now_iso: &str,
    reconcile_due: bool,
    dirty: bool,
) -> Result<AggResult, PgErr> {
    let wm = c
        .query_opt(
            "SELECT last_aggregated_at, last_aggregated_id FROM usage_dashboard_aggregation_watermark WHERE id = 1",
            &[],
        )
        .await?;
    let get = |i: usize| -> String {
        wm.as_ref()
            .and_then(|r| r.try_get::<_, Option<String>>(i).ok().flatten())
            .unwrap_or_default()
    };
    let raw_prev_at = get(0);
    let raw_prev_id = get(1);
    let prev_at = if opts.full_backfill {
        String::new()
    } else {
        raw_prev_at.clone()
    };
    let meta = c
        .query(
            "SELECT key, value FROM settings WHERE key IN ($1, $2, $3, $4)",
            &[
                &SCHEMA_VERSION_KEY,
                &BACKFILL_CURSOR_KEY,
                &V2_WATERMARK_KEY,
                &PRUNED_THROUGH_KEY,
            ],
        )
        .await?;
    let mut schema_version = 0;
    let mut cursor_iso = String::new();
    let mut v2_iso = String::new();
    let mut pruned_iso = String::new();
    for r in &meta {
        let k: String = r.try_get(0).unwrap_or_default();
        let v: Option<String> = r.try_get(1).ok().flatten();
        match k.as_str() {
            SCHEMA_VERSION_KEY => schema_version = parse_schema_version(v.as_deref()),
            BACKFILL_CURSOR_KEY => cursor_iso = setting_str(v.as_deref()),
            V2_WATERMARK_KEY => v2_iso = setting_str(v.as_deref()),
            PRUNED_THROUGH_KEY => pruned_iso = setting_str(v.as_deref()),
            _ => {}
        }
    }
    let prev_ms = if prev_at.is_empty() {
        None
    } else {
        parse_date_ms(&prev_at)
    };
    let v2_ms = if v2_iso.is_empty() {
        None
    } else {
        parse_date_ms(&v2_iso)
    };
    let pruned_ms = if pruned_iso.is_empty() {
        None
    } else {
        parse_date_ms(&pruned_iso)
    };
    let mut needs_backfill = schema_version < SCHEMA_VERSION;
    if !needs_backfill && prev_ms.is_some() && v2_ms.is_none() {
        needs_backfill = true;
    }
    let drifted = !needs_backfill && matches!((prev_ms, v2_ms), (Some(p), Some(v)) if v < p);
    let (mut hourly_since, mut daily_since) = (String::new(), String::new());
    if let (false, Some(p)) = (prev_at.is_empty(), prev_ms) {
        let base = if drifted {
            p.min(v2_ms.unwrap_or(p))
        } else {
            p
        };
        let lookback = base - 2 * HOUR_MS;
        hourly_since = iso_from_ms(lookback.div_euclid(HOUR_MS) * HOUR_MS);
        daily_since = iso_from_ms(lookback.div_euclid(DAY_MS) * DAY_MS);
    }
    let latest = c
        .query_opt(
            "SELECT created_at, id FROM usage_logs ORDER BY created_at DESC, id DESC LIMIT 1",
            &[],
        )
        .await?;
    let Some(latest) = latest else {
        if needs_backfill {
            let tx = c.transaction().await?;
            mark_schema_ready(&tx, None, now_iso).await?;
            tx.commit().await?;
            schema_version = SCHEMA_VERSION;
        }
        state.dirty.store(false, Ordering::SeqCst);
        state.last_reconcile_ms.store(now, Ordering::SeqCst);
        return Ok(AggResult {
            skipped: false,
            reason: None,
            hourly_buckets: 0,
            daily_buckets: 0,
            latest_at: String::new(),
            schema_version,
            backfill_complete: schema_version >= SCHEMA_VERSION,
            backfill_chunks: 0,
        });
    };
    let latest_at: String = latest
        .try_get::<_, Option<String>>(0)
        .ok()
        .flatten()
        .unwrap_or_default();
    let latest_id: String = latest
        .try_get::<_, Option<String>>(1)
        .ok()
        .flatten()
        .unwrap_or_default();
    if opts.allow_idle_skip
        && !dirty
        && !reconcile_due
        && !needs_backfill
        && !drifted
        && !prev_at.is_empty()
        && latest_at == raw_prev_at
        && latest_id == raw_prev_id
    {
        let mut r = AggResult::skipped("idle_clean");
        r.latest_at = raw_prev_at;
        return Ok(r);
    }
    state.dirty.store(false, Ordering::SeqCst);
    const ADVANCE_CAS: &str = "
        UPDATE usage_dashboard_aggregation_watermark
        SET last_aggregated_at = $1, last_aggregated_id = $2, updated_at = NOW()
        WHERE id = 1
          AND last_aggregated_at = $3
          AND last_aggregated_id = $4
        ";
    let mut hourly = 0u64;
    let mut daily = 0u64;
    let mut chunks = 0i64;
    let mut complete = !needs_backfill;
    if hourly_since.is_empty() {
        let min_at = first_created_at(
            &*c,
            "SELECT created_at FROM usage_logs ORDER BY created_at ASC LIMIT 1",
            &[],
        )
        .await?;
        let min_ms = min_at.as_deref().and_then(parse_date_ms);
        let latest_ms = parse_date_ms(&latest_at);
        let backfill_start =
            resolve_full_backfill_start_ms(min_ms, latest_ms, pruned_ms, schema_version);
        let min_day = backfill_start.map(|m| m.div_euclid(DAY_MS) * DAY_MS);
        let end_day = latest_ms.map(|m| m.div_euclid(DAY_MS) * DAY_MS + DAY_MS);
        match (backfill_start, min_day, end_day) {
            (Some(start), Some(s_day), Some(e)) if e - s_day > DAY_MS => {
                let bf = chunked_backfill(c, start, e, i64::MAX, false, now_iso).await?;
                hourly += bf.hourly;
                daily += bf.daily;
                chunks += bf.chunks;
                let tx = c.transaction().await?;
                let n = tx
                    .execute(
                        ADVANCE_CAS,
                        &[&latest_at, &latest_id, &raw_prev_at, &raw_prev_id],
                    )
                    .await?;
                if bf.complete && n > 0 {
                    mark_schema_ready(&tx, Some(&latest_at), now_iso).await?;
                    schema_version = SCHEMA_VERSION;
                    complete = true;
                } else {
                    complete = false;
                }
                tx.commit().await?;
            }
            _ => {
                let tx = c.transaction().await?;
                let (hs, ds) = match (backfill_start, min_day) {
                    (Some(start), Some(day)) => (iso_from_ms(start), iso_from_ms(day)),
                    _ => (String::new(), String::new()),
                };
                let (h, dd) = aggregate_range(&tx, &hs, "", &ds, "").await?;
                hourly += h;
                daily += dd;
                let n = tx
                    .execute(
                        ADVANCE_CAS,
                        &[&latest_at, &latest_id, &raw_prev_at, &raw_prev_id],
                    )
                    .await?;
                if n > 0 {
                    mark_schema_ready(&tx, Some(&latest_at), now_iso).await?;
                    schema_version = SCHEMA_VERSION;
                    complete = true;
                }
                tx.commit().await?;
            }
        }
    } else {
        let tx = c.transaction().await?;
        let (h, dd) = aggregate_range(&tx, &hourly_since, "", &daily_since, "").await?;
        hourly += h;
        daily += dd;
        let n = tx
            .execute(
                ADVANCE_CAS,
                &[&latest_at, &latest_id, &raw_prev_at, &raw_prev_id],
            )
            .await?;
        if n > 0 {
            upsert_setting(&tx, V2_WATERMARK_KEY, &json!(latest_at), now_iso).await?;
        }
        tx.commit().await?;
        if needs_backfill {
            let hs_ms = parse_date_ms(&hourly_since).unwrap_or(0);
            let target_end = (hs_ms + DAY_MS - 1).div_euclid(DAY_MS) * DAY_MS;
            let parsed_cursor = if cursor_iso.is_empty() {
                None
            } else {
                parse_date_ms(&cursor_iso)
            };
            let cursor_start = match parsed_cursor {
                Some(p) => p.div_euclid(DAY_MS) * DAY_MS,
                None => {
                    let m = first_created_at(
                        &*c,
                        "SELECT created_at FROM usage_logs WHERE created_at < $1 ORDER BY created_at ASC LIMIT 1",
                        &[&iso_from_ms(target_end)],
                    )
                    .await?;
                    m.as_deref()
                        .and_then(parse_date_ms)
                        .map(|x| x.div_euclid(DAY_MS) * DAY_MS)
                        .unwrap_or(target_end)
                }
            };
            if cursor_start < target_end {
                let per_tick = opts
                    .backfill_days_per_tick
                    .unwrap_or(DEFAULT_BACKFILL_DAYS_PER_TICK)
                    .max(1);
                let bf =
                    chunked_backfill(c, cursor_start, target_end, per_tick, true, now_iso).await?;
                hourly += bf.hourly;
                daily += bf.daily;
                chunks += bf.chunks;
                complete = bf.complete;
            } else {
                complete = true;
            }
            if complete {
                let tx = c.transaction().await?;
                mark_schema_ready(&tx, Some(&latest_at), now_iso).await?;
                tx.commit().await?;
                schema_version = SCHEMA_VERSION;
            } else {
                state.mark_dirty();
            }
        }
    }
    state.last_reconcile_ms.store(now, Ordering::SeqCst);
    for ns in INVALIDATE_NAMESPACES {
        d.cache.invalidate_namespace(ns);
    }
    if opts.full_backfill {
        for sql in [
            format!(
                "DELETE FROM scheduler_outbox WHERE created_at < NOW() - INTERVAL '{OUTBOX_RETENTION_HOURS} hours'"
            ),
            format!(
                "DELETE FROM auth_cache_invalidation_outbox WHERE created_at < NOW() - INTERVAL '{OUTBOX_RETENTION_HOURS} hours'"
            ),
        ] {
            let _ = c.execute(&sql, &[]).await;
        }
    }
    Ok(AggResult {
        skipped: false,
        reason: None,
        hourly_buckets: hourly,
        daily_buckets: daily,
        latest_at,
        schema_version,
        backfill_complete: complete,
        backfill_chunks: chunks,
    })
}

/// `resetWatermarkBefore(pool, sinceIso)`.
pub async fn reset_watermark_before(
    d: &UsageDeps,
    state: &AggState,
    since_ms: Option<i64>,
) -> Result<bool, String> {
    let mut c = d.store.db().heavy().await.map_err(|e| e.to_string())?;
    let tx = c.transaction().await.map_err(|e| e.to_string())?;
    tx.execute(
        "SELECT pg_advisory_xact_lock(hashtext($1))",
        &[&AGG_LOCK_KEY],
    )
    .await
    .map_err(|e| e.to_string())?;
    let n = match since_ms {
        None => {
            tx.execute(
                "UPDATE usage_dashboard_aggregation_watermark
         SET last_aggregated_at = '', last_aggregated_id = '', updated_at = NOW()
         WHERE id = 1 AND last_aggregated_at <> ''",
                &[],
            )
            .await
        }
        Some(ms) => {
            let iso = iso_from_ms(ms);
            tx.execute(
                "UPDATE usage_dashboard_aggregation_watermark
       SET last_aggregated_at = $1, last_aggregated_id = '', updated_at = NOW()
       WHERE id = 1 AND last_aggregated_at <> '' AND last_aggregated_at > $1",
                &[&iso],
            )
            .await
        }
    }
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    if n > 0 {
        state.mark_dirty();
    }
    Ok(n > 0)
}

/// `startDashboardAggregator(pool)` as a vm2-jobs leader task (60 s; first run after 5 s;
/// `VM2API_DASHBOARD_AGGREGATOR_DISABLED=1` registers nothing, like Node).
pub fn register_job(runner: &Arc<vm2_jobs::JobRunner>, deps: Arc<UsageDeps>, state: Arc<AggState>) {
    if std::env::var("VM2API_DASHBOARD_AGGREGATOR_DISABLED").as_deref() == Ok("1") {
        return;
    }
    let spec = vm2_jobs::JobSpec::leader("dashboard-aggregator", DEFAULT_INTERVAL)
        .initial_delay(Duration::from_secs(5))
        .timeout(Duration::from_secs(600));
    runner.register(
        spec,
        vm2_jobs::job(move |_ctx| {
            let (d, s) = (deps.clone(), state.clone());
            async move {
                let opts = AggOptions {
                    allow_idle_skip: true,
                    ..Default::default()
                };
                match run_aggregation(&d, &s, opts).await {
                    Ok(r) if r.skipped => Ok(vm2_jobs::JobOutcome::Skipped(
                        r.reason.unwrap_or("skipped").to_owned(),
                    )),
                    Ok(_) => Ok(vm2_jobs::JobOutcome::Done),
                    Err(e) => Err(e),
                }
            }
        }),
    );
}

// ------------------------------------------------------------------------------ totals

/// `_buildTotalsRollupQuery(state)` + run; `None` when the rollup is not ready (raw totals).
pub async fn totals_from_rollup(d: &UsageDeps) -> Result<Option<Value>, String> {
    let c = d.store.db().heavy().await.map_err(|e| e.to_string())?;
    let Some(st) = read_rollup_state(&c).await else {
        return Ok(None);
    };
    let (Some(sealed_hour), Some(sealed_day), true) =
        (st.sealed_hour_ms, st.sealed_day_ms, st.ready)
    else {
        return Ok(None);
    };
    let unpruned_hour = st
        .pruned_through_ms
        .map(|p| (p + HOUR_MS - 1).div_euclid(HOUR_MS) * HOUR_MS);
    if unpruned_hour.is_some_and(|u| u >= sealed_hour) {
        return Ok(None);
    }
    let mut params: Vec<String> = Vec::new();
    let mut add = |v: String| {
        params.push(v);
        format!("${}", params.len())
    };
    let rollup = |table: &str, w: String| {
        format!(
            "
      SELECT COALESCE(SUM(total_requests), 0)::bigint AS requests,
             COALESCE(SUM(error_requests), 0)::bigint AS errors,
             COALESCE(SUM(input_tokens), 0)::bigint AS input_tokens,
             COALESCE(SUM(output_tokens), 0)::bigint AS output_tokens,
             COALESCE(SUM(cache_read_tokens), 0)::bigint AS cache_read_tokens,
             COALESCE(SUM(cache_creation_tokens), 0)::bigint AS cache_creation_tokens,
             (COALESCE(SUM(input_tokens), 0) + COALESCE(SUM(cache_read_tokens), 0) + COALESCE(SUM(cache_creation_tokens), 0))::bigint AS prompt_tokens,
             COALESCE(SUM(input_cost), 0)::double precision AS input_cost,
             COALESCE(SUM(output_cost), 0)::double precision AS output_cost,
             COALESCE(SUM(cache_read_cost), 0)::double precision AS cache_read_cost,
             COALESCE(SUM(cache_creation_cost), 0)::double precision AS cache_creation_cost,
             COALESCE(SUM(actual_cost), 0)::double precision AS total_cost
      FROM {table}
      WHERE {w}"
        )
    };
    let ep = error_pred();
    let raw = |w: String| {
        format!(
            "
      SELECT COUNT(*)::bigint AS requests,
             COALESCE(SUM(CASE WHEN {ep} THEN 1 ELSE 0 END), 0)::bigint AS errors,
             COALESCE(SUM(input_tokens), 0)::bigint AS input_tokens,
             COALESCE(SUM(output_tokens), 0)::bigint AS output_tokens,
             COALESCE(SUM(cache_read_tokens), 0)::bigint AS cache_read_tokens,
             COALESCE(SUM(cache_creation_tokens), 0)::bigint AS cache_creation_tokens,
             COALESCE(SUM({PROMPT_TOKENS_SQL}), 0)::bigint AS prompt_tokens,
             COALESCE(SUM(input_cost), 0)::double precision AS input_cost,
             COALESCE(SUM(output_cost), 0)::double precision AS output_cost,
             COALESCE(SUM(cache_read_cost), 0)::double precision AS cache_read_cost,
             COALESCE(SUM(cache_creation_cost), 0)::double precision AS cache_creation_cost,
             COALESCE(SUM(actual_cost), 0)::double precision AS total_cost
      FROM usage_logs
      WHERE {w}"
        )
    };
    let sealed_hour_iso = iso_from_ms(sealed_hour);
    let sealed_day_iso = iso_from_ms(sealed_day);
    let sealed_day_date = sealed_day_iso[..10].to_owned();
    let mut branches: Vec<String> = Vec::new();
    match unpruned_hour {
        None => {
            branches.push(rollup(
                "usage_dashboard_daily",
                format!("bucket_date < {}::date", add(sealed_day_date.clone())),
            ));
            if sealed_hour > sealed_day {
                let a = add(sealed_day_iso.clone());
                let b = add(sealed_hour_iso.clone());
                branches.push(rollup(
                    "usage_dashboard_hourly",
                    format!("bucket_start >= {a}::timestamptz AND bucket_start < {b}::timestamptz"),
                ));
            }
            branches.push(raw(format!(
                "created_at >= {}",
                add(sealed_hour_iso.clone())
            )));
        }
        Some(uh) => {
            let uh_iso = iso_from_ms(uh);
            let ud = (uh + DAY_MS - 1).div_euclid(DAY_MS) * DAY_MS;
            branches.push(raw(format!("created_at < {}", add(uh_iso.clone()))));
            if ud < sealed_day {
                let ud_iso = iso_from_ms(ud);
                let ud_date = ud_iso[..10].to_owned();
                if uh < ud {
                    let a = add(uh_iso.clone());
                    let b = add(ud_iso.clone());
                    branches.push(rollup(
                        "usage_dashboard_hourly",
                        format!(
                            "bucket_start >= {a}::timestamptz AND bucket_start < {b}::timestamptz"
                        ),
                    ));
                }
                let a = add(ud_date);
                let b = add(sealed_day_date.clone());
                branches.push(rollup(
                    "usage_dashboard_daily",
                    format!("bucket_date >= {a}::date AND bucket_date < {b}::date"),
                ));
                if sealed_day < sealed_hour {
                    let a = add(sealed_day_iso.clone());
                    let b = add(sealed_hour_iso.clone());
                    branches.push(rollup(
                        "usage_dashboard_hourly",
                        format!(
                            "bucket_start >= {a}::timestamptz AND bucket_start < {b}::timestamptz"
                        ),
                    ));
                }
            } else {
                let a = add(uh_iso);
                let b = add(sealed_hour_iso.clone());
                branches.push(rollup(
                    "usage_dashboard_hourly",
                    format!("bucket_start >= {a}::timestamptz AND bucket_start < {b}::timestamptz"),
                ));
            }
            branches.push(raw(format!("created_at >= {}", add(sealed_hour_iso))));
        }
    }
    let sql = format!(
        "
      SELECT COALESCE(SUM(requests), 0)::bigint AS requests,
             COALESCE(SUM(errors), 0)::bigint AS errors,
             COALESCE(SUM(input_tokens), 0)::bigint AS input_tokens,
             COALESCE(SUM(output_tokens), 0)::bigint AS output_tokens,
             COALESCE(SUM(cache_read_tokens), 0)::bigint AS cache_read_tokens,
             COALESCE(SUM(cache_creation_tokens), 0)::bigint AS cache_creation_tokens,
             COALESCE(SUM(prompt_tokens), 0)::bigint AS prompt_tokens,
             COALESCE(SUM(input_cost), 0)::double precision AS input_cost,
             COALESCE(SUM(output_cost), 0)::double precision AS output_cost,
             COALESCE(SUM(cache_read_cost), 0)::double precision AS cache_read_cost,
             COALESCE(SUM(cache_creation_cost), 0)::double precision AS cache_creation_cost,
             COALESCE(SUM(total_cost), 0)::double precision AS total_cost
      FROM ({}
      ) AS parts
    ",
        branches.join("\n      UNION ALL\n")
    );
    // `$n::date` / `::timestamptz` casts on text parameters: bind them as text.
    let refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
        .iter()
        .map(|s| s as &(dyn tokio_postgres::types::ToSql + Sync))
        .collect();
    let sql = sql
        .replace("::date", "::text::date")
        .replace("::timestamptz", "::text::timestamptz");
    let row = c.query_one(&sql, &refs).await.map_err(|e| e.to_string())?;
    Ok(Some(crate::handlers::request_logs::totals_row(
        &crate::pgrow::row_json(&row),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_backfill_start_preserves_pre_pruned_hours() {
        let min_ms = parse_date_ms("2026-12-09T06:53:10.000Z");
        let latest_ms = parse_date_ms("2026-12-17T15:00:00.000Z");
        let pruned_ms = parse_date_ms("2026-12-09T06:53:09.416Z");

        // On v2 with pruned_through mid-hour, start at ceil(pruned_through) = 07:00Z so
        // the already-aggregated 06:00Z bucket and all older pre-pruned buckets stay intact.
        assert_eq!(
            resolve_full_backfill_start_ms(min_ms, latest_ms, pruned_ms, SCHEMA_VERSION)
                .map(iso_from_ms),
            Some("2026-12-09T07:00:00.000Z".to_owned())
        );
        // On v1->v2 first backfill, start at floorHour(min_created_at) = 06:00Z (never wiping < 06:00Z).
        assert_eq!(
            resolve_full_backfill_start_ms(min_ms, latest_ms, pruned_ms, 1).map(iso_from_ms),
            Some("2026-12-09T06:00:00.000Z".to_owned())
        );
        // Without pruning, start at floorHour(min_created_at).
        assert_eq!(
            resolve_full_backfill_start_ms(min_ms, latest_ms, None, SCHEMA_VERSION)
                .map(iso_from_ms),
            Some("2026-12-09T06:00:00.000Z".to_owned())
        );
    }
}
