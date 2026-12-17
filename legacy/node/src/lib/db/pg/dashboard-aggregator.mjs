/**
 * Incremental dashboard usage aggregator for PostgreSQL.
 *
 * Modeled on sub2api's `DashboardAggregationService` (`034_usage_dashboard_aggregation_tables.sql`):
 * rolls up `usage_logs` into `usage_dashboard_hourly`, `usage_dashboard_daily`,
 * `usage_dashboard_hourly_users`, `usage_dashboard_daily_users`,
 * `usage_dashboard_hourly_models`, and `usage_dashboard_hourly_accounts` under a PG advisory lock.
 */

import { ignoredErrorSqlList } from '../../admin/error-class.mjs'
import { getCacheRuntime } from '../../cache/index.mjs'
import {
  PROMPT_TOKENS_SQL,
  SLA_ERROR_PRED,
  SLA_SUCCESS_PRED,
  TOTAL_TOKENS_SQL,
  UNPRICED_MODEL,
} from '../repos/usage-log-preds.mjs'

const AGG_LOCK_KEY = 'vm2api_dashboard_aggregator_v1'
const LEADER_LOCK_NAME = 'dashboard-agg'
const LEADER_LOCK_TTL_MS = 300_000
const DEFAULT_INTERVAL_MS = 60_000
const IDLE_RECONCILE_INTERVAL_MS = 5 * 60_000
const OUTBOX_RETENTION_HOURS = 24
const DEFAULT_BACKFILL_DAYS_PER_TICK = 7
const HOUR_MS = 3_600_000
const DAY_MS = 86_400_000
const PRUNED_THROUGH_KEY = 'usage_logs_pruned_through'
const IGNORED_CODES_SQL = ignoredErrorSqlList()
const AGG_ERROR_PRED = `(u.status >= 400 OR (u.error_code IS NOT NULL AND u.error_code <> '' AND u.error_code NOT IN (${IGNORED_CODES_SQL})))`
const HAS_NEGATIVE_PRED =
  '(COALESCE(u.input_tokens, 0) < 0 OR COALESCE(u.output_tokens, 0) < 0 OR COALESCE(u.cache_read_tokens, 0) < 0 OR COALESCE(u.cache_creation_tokens, 0) < 0 OR COALESCE(u.input_cost, 0) < 0 OR COALESCE(u.output_cost, 0) < 0 OR COALESCE(u.cache_read_cost, 0) < 0 OR COALESCE(u.cache_creation_cost, 0) < 0 OR COALESCE(u.total_cost, 0) < 0)'
const REDIS_DIRTY_KEY = 'dash:agg:dirty'
const REDIS_DIRTY_TTL_MS = 10 * 60_000

export const DASHBOARD_ROLLUP_SCHEMA_VERSION_KEY = 'dashboard_rollup_schema_version'
export const DASHBOARD_ROLLUP_V2_WATERMARK_KEY = 'dashboard_rollup_v2_watermark'
export const DASHBOARD_ROLLUP_BACKFILL_CURSOR_KEY = 'dashboard_rollup_v2_backfill_cursor'
export const DASHBOARD_ROLLUP_SCHEMA_VERSION = 2
export const AGGREGATOR_INVALIDATE_NAMESPACES = ['stats', 'stats-filtered', 'overview', 'panel-totals', 'logs-summary']
export const VALID_ISO_TS_SQL =
  "(created_at IS NOT NULL AND LENGTH(created_at) >= 19 AND created_at >= '0000-01-01T00:00:00' AND created_at < '9999-12-31T23:59:59Z' AND SUBSTR(created_at, 5, 1) = '-' AND SUBSTR(created_at, 8, 1) = '-' AND SUBSTR(created_at, 11, 1) = 'T')"
export const FABLE_PRED_SQL = "LOWER(COALESCE(NULLIF(TRIM(upstream_model), ''), TRIM(model), '')) LIKE '%fable%'"
export const UNPRICED_PRED_SQL = `pricing_model = '${UNPRICED_MODEL}' AND (${TOTAL_TOKENS_SQL}) > 0`
export const LIFETIME_ACCOUNT_SQL = `COALESCE(NULLIF(usage_account_id, ''),
  NULLIF(NULLIF(COALESCE(NULLIF(final_account_id, ''), NULLIF(account_id, '')), COALESCE(vm_id, '')), '—'))`
export const GEMINI_USAGE_VIA_LIST_SQL = "('craggemini', 'gemini_api_key', 'gemini-images')"
export function canonicalUsageVmIdSql(vmCol = 'vm_id', viaCol = 'via') {
  return `CASE WHEN LOWER(COALESCE(${viaCol}, '')) IN ${GEMINI_USAGE_VIA_LIST_SQL} AND NULLIF(${vmCol}, '') IS NOT NULL AND ${vmCol} NOT LIKE 'gemini:%' THEN 'gemini:' || ${vmCol} ELSE NULLIF(${vmCol}, '') END`
}

function parseSettingValue(raw) {
  if (raw == null || raw === '') return null
  try {
    return JSON.parse(String(raw))
  } catch {
    return String(raw)
  }
}

function parseSchemaVersion(raw) {
  const n = Number(parseSettingValue(raw))
  return Number.isFinite(n) && n >= 0 ? Math.floor(n) : 0
}

async function upsertSetting(client, key, value) {
  await client.query(
    `INSERT INTO settings (key, value, updated_at)
     VALUES ($1, $2, $3)
     ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at`,
    [key, JSON.stringify(value), new Date().toISOString()],
  )
}

async function markRollupSchemaReady(client, watermarkIso = null) {
  await upsertSetting(client, DASHBOARD_ROLLUP_SCHEMA_VERSION_KEY, DASHBOARD_ROLLUP_SCHEMA_VERSION)
  if (typeof watermarkIso === 'string' && watermarkIso.trim()) {
    await upsertSetting(client, DASHBOARD_ROLLUP_V2_WATERMARK_KEY, watermarkIso.trim())
  }
  await client.query('DELETE FROM settings WHERE key = $1', [DASHBOARD_ROLLUP_BACKFILL_CURSOR_KEY])
}

async function advanceV2Watermark(client, watermarkIso) {
  if (typeof watermarkIso === 'string' && watermarkIso.trim()) {
    await upsertSetting(client, DASHBOARD_ROLLUP_V2_WATERMARK_KEY, watermarkIso.trim())
  }
}

/**
 * Read current rollup readiness (watermark + schema version + v2 exclusive watermark + retention prune boundary)
 * in a single lookup so `totalsAsync()` and `billingStatsAsync()` can decide whether
 * to read pre-aggregated tables or fall back to raw `usage_logs`.
 *
 * Blue-green safety (F02): if an older binary advanced shared `usage_dashboard_aggregation_watermark`
 * beyond `dashboard_rollup_v2_watermark` (e.g. during rollback+re-upgrade), `ready` fails closed to `false`
 * until the v2 aggregator catches up and covers the gap.
 */
export async function readDashboardRollupStateAsync(pool) {
  if (!pool || typeof pool.query !== 'function') return null
  try {
    const res = await pool.query(
      `SELECT
         (SELECT last_aggregated_at FROM usage_dashboard_aggregation_watermark WHERE id = 1) AS last_aggregated_at,
         (SELECT value FROM settings WHERE key = $1) AS rollup_version,
         (SELECT value FROM settings WHERE key = $2) AS pruned_val,
         (SELECT value FROM settings WHERE key = $3) AS v2_watermark`,
      [DASHBOARD_ROLLUP_SCHEMA_VERSION_KEY, PRUNED_THROUGH_KEY, DASHBOARD_ROLLUP_V2_WATERMARK_KEY],
    )
    const row = res?.rows?.[0]
    if (!row) return null
    const version = parseSchemaVersion(row.rollup_version)
    const watermarkIso = String(row.last_aggregated_at || '').trim()
    const watermarkMs = watermarkIso ? Date.parse(watermarkIso) : NaN
    const v2WatermarkRaw = parseSettingValue(row.v2_watermark)
    const v2WatermarkIso = typeof v2WatermarkRaw === 'string' && v2WatermarkRaw.trim() ? v2WatermarkRaw.trim() : ''
    const v2WatermarkMs = v2WatermarkIso ? Date.parse(v2WatermarkIso) : NaN
    const v2CoversWatermark =
      Number.isFinite(watermarkMs) && Number.isFinite(v2WatermarkMs) && v2WatermarkMs >= watermarkMs
    const sealedHourMs = Number.isFinite(watermarkMs) ? Math.floor(watermarkMs / HOUR_MS) * HOUR_MS : NaN
    const sealedDayMs = Number.isFinite(sealedHourMs) ? Math.floor(sealedHourMs / DAY_MS) * DAY_MS : NaN
    const prunedRaw = parseSettingValue(row.pruned_val)
    const prunedThroughIso = typeof prunedRaw === 'string' && prunedRaw.trim() ? prunedRaw.trim() : null
    const prunedMs = prunedThroughIso ? Date.parse(prunedThroughIso) : NaN
    const prunedThroughMs = Number.isFinite(prunedMs) ? prunedMs : null
    return {
      version,
      ready: version >= DASHBOARD_ROLLUP_SCHEMA_VERSION && v2CoversWatermark && Number.isFinite(sealedHourMs),
      watermarkIso,
      watermarkMs: Number.isFinite(watermarkMs) ? watermarkMs : null,
      v2WatermarkIso: v2WatermarkIso || null,
      v2WatermarkMs: Number.isFinite(v2WatermarkMs) ? v2WatermarkMs : null,
      sealedHourMs: Number.isFinite(sealedHourMs) ? sealedHourMs : null,
      sealedDayMs: Number.isFinite(sealedDayMs) ? sealedDayMs : null,
      prunedThroughIso: prunedThroughMs != null ? new Date(prunedThroughMs).toISOString() : null,
      prunedThroughMs,
    }
  } catch {
    return null
  }
}

async function aggregateRangeInTx(
  client,
  { hourlySinceIso = '', hourlyUntilIso = '', dailySinceIso = '', dailyUntilIso = '' } = {},
) {
  const hourlyParams = []
  const hourlyClauses = []
  const acctDelClauses = []
  if (hourlySinceIso) {
    hourlyParams.push(hourlySinceIso)
    hourlyClauses.push(`u.created_at >= $${hourlyParams.length}`)
    acctDelClauses.push(`bucket_start >= $${hourlyParams.length}::timestamptz`)
  }
  if (hourlyUntilIso) {
    hourlyParams.push(hourlyUntilIso)
    hourlyClauses.push(`u.created_at < $${hourlyParams.length}`)
    acctDelClauses.push(`bucket_start < $${hourlyParams.length}::timestamptz`)
  }
  const hourlyWhereU = hourlyClauses.length ? `WHERE ${hourlyClauses.join(' AND ')}` : ''
  const acctDelWhere = acctDelClauses.length ? `WHERE ${acctDelClauses.join(' AND ')}` : ''

  const dailyParams = []
  const dailyHourlyClauses = []
  const dailyDateClauses = []
  if (dailySinceIso) {
    dailyParams.push(dailySinceIso)
    dailyHourlyClauses.push(`bucket_start >= $${dailyParams.length}::timestamptz`)
    dailyDateClauses.push(`bucket_date >= ($${dailyParams.length}::timestamptz AT TIME ZONE 'UTC')::date`)
  }
  if (dailyUntilIso) {
    dailyParams.push(dailyUntilIso)
    dailyHourlyClauses.push(`bucket_start < $${dailyParams.length}::timestamptz`)
    dailyDateClauses.push(`bucket_date < ($${dailyParams.length}::timestamptz AT TIME ZONE 'UTC')::date`)
  }
  const dailyHourlyWhere = dailyHourlyClauses.length ? `WHERE ${dailyHourlyClauses.join(' AND ')}` : ''
  const dailyHourlyWhereU = dailyHourlyClauses.length
    ? `WHERE ${dailyHourlyClauses.map((c) => `u.${c}`).join(' AND ')}`
    : ''
  const dailyDateWhere = dailyDateClauses.length ? `WHERE ${dailyDateClauses.join(' AND ')}` : ''

  // Remove stale account-dimension tuples within the re-aggregated hour window so deleted
  // or reassigned rows never leave ghost balances in `usage_dashboard_hourly_accounts`.
  // Never execute an unbounded table-wide DELETE: preserve pre-pruned historical buckets.
  if (acctDelWhere) {
    await client.query(`DELETE FROM usage_dashboard_hourly_accounts ${acctDelWhere}`, hourlyParams)
  } else {
    await client.query(
      "DELETE FROM usage_dashboard_hourly_accounts WHERE bucket_start >= (SELECT date_trunc('hour', MIN(created_at::timestamptz)) FROM usage_logs)",
    )
  }

  // 1 + 3 + 5. Single-pass materialized CTE over `usage_logs` writing hourly users,
  // hourly model breakdown, hourly account breakdown, and hourly totals together.
  const hourlyRes = await client.query(
    `
        WITH base AS MATERIALIZED (
          SELECT
            date_trunc('hour', u.created_at::timestamptz) AS bucket_start,
            NULLIF(u.user_id, '') AS user_id,
            COALESCE(NULLIF(u.model, ''), '__unknown__') AS model,
            COALESCE(NULLIF(u.final_account_id, ''), NULLIF(u.account_id, ''), u.vm_id, '—') AS account_id,
            COALESCE(${canonicalUsageVmIdSql('u.vm_id', 'u.via')}, '') AS vm_id,
            COALESCE(${LIFETIME_ACCOUNT_SQL}, '') AS lifetime_account_id,
            CASE WHEN ${FABLE_PRED_SQL} THEN 1 ELSE 0 END AS is_fable,
            CASE WHEN ${AGG_ERROR_PRED} THEN 1 ELSE 0 END AS is_error,
            CASE WHEN ${SLA_SUCCESS_PRED} THEN 1 ELSE 0 END AS is_sla_success,
            CASE WHEN ${SLA_ERROR_PRED} THEN 1 ELSE 0 END AS is_sla_error,
            CASE WHEN ${UNPRICED_PRED_SQL} THEN 1 ELSE 0 END AS is_unpriced,
            CASE WHEN ${HAS_NEGATIVE_PRED} THEN 1 ELSE 0 END AS is_negative,
            u.input_tokens,
            u.output_tokens,
            u.cache_creation_tokens,
            u.cache_creation_5m_tokens,
            u.cache_creation_1h_tokens,
            u.cache_read_tokens,
            (${PROMPT_TOKENS_SQL}) AS prompt_tokens,
            u.input_cost,
            u.output_cost,
            u.cache_read_cost,
            u.cache_creation_cost,
            u.total_cost,
            u.actual_cost,
            u.duration_ms,
            u.first_token_ms
          FROM usage_logs u
          ${hourlyWhereU}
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
            COALESCE(SUM(u.total_cost), 0)::double precision AS total_cost,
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
        `,
    hourlyParams,
  )

  // 2. Daily user set (UTC) rolled up directly from `usage_dashboard_hourly_users` (zero raw scan)
  await client.query(
    `
        INSERT INTO usage_dashboard_daily_users (bucket_date, user_id)
        SELECT DISTINCT
          (bucket_start AT TIME ZONE 'UTC')::date AS bucket_date,
          user_id
        FROM usage_dashboard_hourly_users
        ${dailyHourlyWhere}
        ON CONFLICT (bucket_date, user_id) DO NOTHING
        `,
    dailyParams,
  )

  // 4. Daily aggregate (UTC) rolled up from `usage_dashboard_hourly` + `usage_dashboard_daily_users`
  const dailyRes = await client.query(
    `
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
          ${dailyHourlyWhereU}
          GROUP BY 1
        ) d
        LEFT JOIN (
          SELECT bucket_date, COUNT(*)::bigint AS active_users
          FROM usage_dashboard_daily_users
          ${dailyDateWhere}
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
        `,
    dailyParams,
  )

  return {
    hourlyBuckets: hourlyRes.rowCount || 0,
    dailyBuckets: dailyRes.rowCount || 0,
  }
}

export function resolveFullBackfillStartMs({ minMs, latestMs, prunedThroughMs, schemaVersion }) {
  if (!Number.isFinite(minMs)) return NaN
  const minHourMs = Math.floor(minMs / HOUR_MS) * HOUR_MS
  if (schemaVersion >= DASHBOARD_ROLLUP_SCHEMA_VERSION && Number.isFinite(prunedThroughMs)) {
    const unprunedHourMs = Math.ceil(prunedThroughMs / HOUR_MS) * HOUR_MS
    if (!Number.isFinite(latestMs) || unprunedHourMs <= latestMs) {
      return Math.max(minHourMs, unprunedHourMs)
    }
  }
  return minHourMs
}

async function runChunkedBackfill(
  client,
  { startMs, endMs, maxChunks = DEFAULT_BACKFILL_DAYS_PER_TICK, saveCursor = true },
) {
  let cursorMs = startMs
  let chunksRun = 0
  let hourlyBuckets = 0
  let dailyBuckets = 0
  const endIso = new Date(endMs).toISOString()

  while (chunksRun < maxChunks && cursorMs < endMs) {
    const nextRes = await client.query(
      'SELECT created_at FROM usage_logs WHERE created_at >= $1 AND created_at < $2 ORDER BY created_at ASC LIMIT 1',
      [new Date(cursorMs).toISOString(), endIso],
    )
    const nextAt = nextRes.rows?.[0]?.created_at
    if (!nextAt) {
      cursorMs = endMs
      break
    }
    const nextMs = Date.parse(String(nextAt))
    if (!Number.isFinite(nextMs)) break
    const chunkStartMs = Math.max(cursorMs, Math.floor(nextMs / DAY_MS) * DAY_MS)
    const chunkDayStartMs = Math.floor(chunkStartMs / DAY_MS) * DAY_MS
    const chunkEndMs = Math.min(endMs, chunkDayStartMs + DAY_MS)
    const chunkStartIso = new Date(chunkStartMs).toISOString()
    const chunkEndIso = new Date(chunkEndMs).toISOString()
    const chunkDailySinceIso = new Date(chunkDayStartMs).toISOString()

    await client.query('BEGIN')
    try {
      const part = await aggregateRangeInTx(client, {
        hourlySinceIso: chunkStartIso,
        hourlyUntilIso: chunkEndIso,
        dailySinceIso: chunkDailySinceIso,
        dailyUntilIso: chunkEndIso,
      })
      hourlyBuckets += part.hourlyBuckets
      dailyBuckets += part.dailyBuckets
      if (saveCursor && chunkEndMs < endMs) {
        await upsertSetting(client, DASHBOARD_ROLLUP_BACKFILL_CURSOR_KEY, chunkEndIso)
      }
      await client.query('COMMIT')
    } catch (err) {
      try {
        await client.query('ROLLBACK')
      } catch {}
      throw err
    }
    cursorMs = chunkEndMs
    chunksRun += 1
  }

  if (cursorMs < endMs) {
    const remRes = await client.query(
      'SELECT 1 AS ok FROM usage_logs WHERE created_at >= $1 AND created_at < $2 LIMIT 1',
      [new Date(cursorMs).toISOString(), endIso],
    )
    if (!remRes.rows?.length) {
      cursorMs = endMs
    }
  }

  return {
    chunksRun,
    hourlyBuckets,
    dailyBuckets,
    complete: cursorMs >= endMs,
    nextCursorIso: cursorMs < endMs ? new Date(cursorMs).toISOString() : null,
  }
}

let kickoff = null
let timer = null
let running = false
let localUsageDirty = true
let lastReconcileAt = 0

function parseBoolEnv(raw) {
  if (raw == null || raw === '') return false
  return ['1', 'true', 'yes', 'on'].includes(String(raw).trim().toLowerCase())
}

function isOutboxEnabled(kind, cacheRuntime) {
  if (kind === 'scheduler') {
    if (typeof cacheRuntime?.scheduler?.enableOutbox === 'boolean') return cacheRuntime.scheduler.enableOutbox
    return (
      parseBoolEnv(process.env.VM2API_ENABLE_SCHEDULER_OUTBOX) || parseBoolEnv(process.env.VM2API_ENABLE_CACHE_OUTBOX)
    )
  }
  if (typeof cacheRuntime?.apiKeys?.enableOutbox === 'boolean') return cacheRuntime.apiKeys.enableOutbox
  return parseBoolEnv(process.env.VM2API_ENABLE_AUTH_OUTBOX) || parseBoolEnv(process.env.VM2API_ENABLE_CACHE_OUTBOX)
}

/**
 * Mark `usage_logs` dirty so the scheduled aggregator runs on its next tick instead of
 * taking the idle fast-path. Mirrors into Redis (best-effort) for multi-instance visibility.
 */
export function markDashboardUsageDirty(cacheRuntime = null) {
  localUsageDirty = true
  try {
    const client = (cacheRuntime || getCacheRuntime())?.client
    if (client?.hasRedis && typeof client.setRaw === 'function') {
      void client.setRaw(REDIS_DIRTY_KEY, '1', REDIS_DIRTY_TTL_MS).catch(() => {})
    }
  } catch {}
}

/** Reset module-level idle/dirty state (for deterministic unit tests). */
export function _resetAggregatorIdleState({ dirty = true, lastReconciledMs = 0 } = {}) {
  localUsageDirty = Boolean(dirty)
  lastReconcileAt = Number(lastReconciledMs) || 0
}

/**
 * Rewind the dashboard aggregation watermark so the next incremental pass
 * re-aggregates all buckets at or after `sinceIso` (e.g. after historical repricing).
 *
 * - Empty/nullish `sinceIso`: resets watermark to `''` (forcing a full backfill).
 * - Valid timestamp: rewinds `last_aggregated_at` only if the current watermark is
 *   non-empty and ahead of `sinceIso` (never advances an empty or earlier watermark).
 *
 * @param {import('pg').Pool | null} pool
 * @param {string | number | Date | null} [sinceIso]
 * @returns {Promise<{ reset: boolean, watermark: string }>}
 */
export async function resetWatermarkBefore(pool, sinceIso = null) {
  if (!pool) return { reset: false, watermark: '' }
  let targetIso = ''
  if (sinceIso != null && sinceIso !== '') {
    const ms =
      sinceIso instanceof Date
        ? sinceIso.getTime()
        : typeof sinceIso === 'number'
          ? sinceIso
          : Date.parse(String(sinceIso))
    if (!Number.isFinite(ms)) {
      return { reset: false, watermark: '' }
    }
    targetIso = new Date(ms).toISOString()
  }

  const runUpdate = async (executor) => {
    if (!targetIso) {
      const res = await executor.query(
        `UPDATE usage_dashboard_aggregation_watermark
         SET last_aggregated_at = '', last_aggregated_id = '', updated_at = NOW()
         WHERE id = 1 AND last_aggregated_at <> ''`,
      )
      return { reset: (res.rowCount || 0) > 0, watermark: '' }
    }
    const res = await executor.query(
      `UPDATE usage_dashboard_aggregation_watermark
       SET last_aggregated_at = $1, last_aggregated_id = '', updated_at = NOW()
       WHERE id = 1 AND last_aggregated_at <> '' AND last_aggregated_at > $1`,
      [targetIso],
    )
    return { reset: (res.rowCount || 0) > 0, watermark: targetIso }
  }

  if (typeof pool.connect !== 'function') {
    const out = await runUpdate(pool)
    if (out.reset) markDashboardUsageDirty()
    return out
  }

  const client = await pool.connect()
  try {
    await client.query('BEGIN')
    try {
      await client.query('SELECT pg_advisory_xact_lock(hashtext($1))', [AGG_LOCK_KEY])
      const out = await runUpdate(client)
      await client.query('COMMIT')
      if (out.reset) markDashboardUsageDirty()
      return out
    } catch (err) {
      try {
        await client.query('ROLLBACK')
      } catch {}
      throw err
    }
  } finally {
    client.release()
  }
}

/**
 * Run a single incremental (or full backfill) rollup pass.
 * Re-aggregates any hour/day buckets touched since the watermark (with a 2-hour
 * overlap guard for late writes/repricing) using UTC-aligned `.000Z` lower bounds
 * pushed directly onto `u.created_at >= $1` (single-pass index scan, zero dropped
 * boundary rows).
 */
export async function runDashboardAggregation(
  pool,
  {
    fullBackfill = false,
    cacheRuntime = null,
    allowIdleSkip = false,
    reconcileIntervalMs = IDLE_RECONCILE_INTERVAL_MS,
    backfillDaysPerTick = DEFAULT_BACKFILL_DAYS_PER_TICK,
  } = {},
) {
  if (!pool) return { skipped: true, reason: 'no_pool' }
  const runtime = cacheRuntime || getCacheRuntime()
  const dashboardCache = runtime?.dashboard || null
  const cacheClient = runtime?.client || null
  let leaderLock = null
  if (typeof dashboardCache?.acquireLeaderLock === 'function') {
    leaderLock = await dashboardCache.acquireLeaderLock(LEADER_LOCK_NAME, LEADER_LOCK_TTL_MS)
    if (!leaderLock?.acquired) {
      return { skipped: true, reason: 'leader_lock_busy' }
    }
  }
  try {
    const nowMs = Date.now()
    const reconcileDue = !lastReconcileAt || nowMs - lastReconcileAt >= Math.max(0, Number(reconcileIntervalMs) || 0)
    let dirty = Boolean(fullBackfill || localUsageDirty)
    if (!dirty && allowIdleSkip && cacheClient?.hasRedis && typeof cacheClient.getRaw === 'function') {
      const remoteDirty = await cacheClient.getRaw(REDIS_DIRTY_KEY).catch(() => null)
      if (remoteDirty) dirty = true
    }
    const client = await pool.connect()
    let locked = false
    try {
      const lockRes = await client.query('SELECT pg_try_advisory_lock(hashtext($1)) AS locked', [AGG_LOCK_KEY])
      locked = Boolean(lockRes.rows?.[0]?.locked)
      if (!locked) return { skipped: true, reason: 'lock_busy' }

      const wmRes = await client.query(
        'SELECT last_aggregated_at, last_aggregated_id FROM usage_dashboard_aggregation_watermark WHERE id = 1',
      )
      const rawPrevAt = String(wmRes.rows?.[0]?.last_aggregated_at || '')
      const rawPrevId = String(wmRes.rows?.[0]?.last_aggregated_id || '')
      const prevAt = fullBackfill ? '' : rawPrevAt

      const metaRes = await client.query('SELECT key, value FROM settings WHERE key IN ($1, $2, $3, $4)', [
        DASHBOARD_ROLLUP_SCHEMA_VERSION_KEY,
        DASHBOARD_ROLLUP_BACKFILL_CURSOR_KEY,
        DASHBOARD_ROLLUP_V2_WATERMARK_KEY,
        PRUNED_THROUGH_KEY,
      ])
      let schemaVersion = 0
      let backfillCursorIso = ''
      let v2WatermarkIso = ''
      let prunedThroughIso = ''
      for (const row of metaRes.rows || []) {
        if (row.key === DASHBOARD_ROLLUP_SCHEMA_VERSION_KEY) {
          schemaVersion = parseSchemaVersion(row.value)
        } else if (row.key === DASHBOARD_ROLLUP_BACKFILL_CURSOR_KEY) {
          const parsed = parseSettingValue(row.value)
          if (typeof parsed === 'string') backfillCursorIso = parsed.trim()
        } else if (row.key === DASHBOARD_ROLLUP_V2_WATERMARK_KEY) {
          const parsed = parseSettingValue(row.value)
          if (typeof parsed === 'string') v2WatermarkIso = parsed.trim()
        } else if (row.key === PRUNED_THROUGH_KEY) {
          const parsed = parseSettingValue(row.value)
          if (typeof parsed === 'string') prunedThroughIso = parsed.trim()
        }
      }
      const prevAtMs = prevAt ? Date.parse(prevAt) : NaN
      const v2WatermarkMs = v2WatermarkIso ? Date.parse(v2WatermarkIso) : NaN
      const prunedThroughMs = prunedThroughIso ? Date.parse(prunedThroughIso) : NaN
      let needsBackfill = schemaVersion < DASHBOARD_ROLLUP_SCHEMA_VERSION
      // F02 blue-green rollback+re-upgrade guard:
      // - If v2 was already ready (`schemaVersion >= 2`) and `v2_watermark` is missing while `prevAt` exists,
      //   re-enter chunked v2 backfill instead of trusting stale `schemaVersion`.
      // - If v2 was already ready and an older binary advanced shared `prevAt` beyond `v2_watermark`,
      //   rewind lookback to `v2_watermark - 2h` so every gap hour is re-aggregated with v2 columns.
      if (!needsBackfill && Number.isFinite(prevAtMs) && !Number.isFinite(v2WatermarkMs)) {
        needsBackfill = true
      }
      const v2DriftedBehind =
        !needsBackfill && Number.isFinite(prevAtMs) && Number.isFinite(v2WatermarkMs) && v2WatermarkMs < prevAtMs

      // Look back 2 hours from watermark, then floor to whole UTC hour / UTC day
      // `.000Z` ISO-8601 constants so `u.created_at >= $1` hits idx_usage_logs_created_id
      // in a single pass and never drops `:00:00.xxxZ` rows (since ASCII '.' < 'Z').
      let hourlySinceIso = ''
      let dailySinceIso = ''
      if (prevAt && Number.isFinite(prevAtMs)) {
        const effectiveBaseMs = v2DriftedBehind ? Math.min(prevAtMs, v2WatermarkMs) : prevAtMs
        const lookbackMs = effectiveBaseMs - 2 * HOUR_MS
        hourlySinceIso = new Date(Math.floor(lookbackMs / HOUR_MS) * HOUR_MS).toISOString()
        dailySinceIso = new Date(Math.floor(lookbackMs / DAY_MS) * DAY_MS).toISOString()
      }

      const maxRes = await client.query(
        'SELECT created_at, id FROM usage_logs ORDER BY created_at DESC, id DESC LIMIT 1',
      )
      const latestRow = maxRes.rows?.[0] || null
      if (!latestRow) {
        if (needsBackfill) {
          await client.query('BEGIN')
          try {
            await markRollupSchemaReady(client)
            await client.query('COMMIT')
            schemaVersion = DASHBOARD_ROLLUP_SCHEMA_VERSION
          } catch (err) {
            try {
              await client.query('ROLLBACK')
            } catch {}
            throw err
          }
        }
        localUsageDirty = false
        lastReconcileAt = nowMs
        return {
          skipped: false,
          hourlyBuckets: 0,
          dailyBuckets: 0,
          latestAt: '',
          schemaVersion,
          backfillComplete: schemaVersion >= DASHBOARD_ROLLUP_SCHEMA_VERSION,
          backfillChunks: 0,
        }
      }

      // Idle fast-path for scheduled ticks ONLY: requires dirty flag clear (both local + Redis),
      // completed v2 rollup backfill, non-empty watermark matching latest row AND covered by v2_watermark,
      // AND within periodic reconciliation interval. Never relies solely on `latestRow` because `usage_logs.id` is TEXT.
      if (
        allowIdleSkip &&
        !dirty &&
        !reconcileDue &&
        !needsBackfill &&
        !v2DriftedBehind &&
        prevAt &&
        String(latestRow.created_at) === rawPrevAt &&
        String(latestRow.id) === rawPrevId
      ) {
        return { skipped: true, reason: 'idle_clean', latestAt: rawPrevAt }
      }

      // Snapshot dirty reset point before scanning so writes landing during this pass stay dirty.
      localUsageDirty = false
      if (cacheClient?.hasRedis && typeof cacheClient.delRaw === 'function') {
        await cacheClient.delRaw(REDIS_DIRTY_KEY).catch(() => {})
      }

      const advanceWatermarkCas = async () =>
        client.query(
          `
        UPDATE usage_dashboard_aggregation_watermark
        SET last_aggregated_at = $1, last_aggregated_id = $2, updated_at = NOW()
        WHERE id = 1
          AND last_aggregated_at = $3
          AND last_aggregated_id = $4
        `,
          [String(latestRow.created_at), String(latestRow.id), rawPrevAt, rawPrevId],
        )

      let hourlyBuckets = 0
      let dailyBuckets = 0
      let backfillChunks = 0
      let backfillComplete = !needsBackfill

      try {
        if (!hourlySinceIso) {
          // Full backfill (explicit fullBackfill, fresh DB, cleared watermark, or invalid watermark).
          // Multi-day histories are processed in 1-UTC-day transactions to stay blue-green safe.
          // Preserve all pre-pruned historical buckets in `usage_dashboard_hourly_accounts`
          // earlier than the surviving `usage_logs` range.
          const minRes = await client.query('SELECT created_at FROM usage_logs ORDER BY created_at ASC LIMIT 1')
          const minMs = minRes.rows?.[0]?.created_at ? Date.parse(String(minRes.rows[0].created_at)) : NaN
          const latestMs = Date.parse(String(latestRow.created_at))
          const backfillStartMs = resolveFullBackfillStartMs({
            minMs,
            latestMs,
            prunedThroughMs,
            schemaVersion,
          })
          const minDayMs = Number.isFinite(backfillStartMs) ? Math.floor(backfillStartMs / DAY_MS) * DAY_MS : NaN
          const endDayMs = Number.isFinite(latestMs) ? Math.floor(latestMs / DAY_MS) * DAY_MS + DAY_MS : NaN

          if (Number.isFinite(backfillStartMs) && Number.isFinite(endDayMs) && endDayMs - minDayMs > DAY_MS) {
            const bf = await runChunkedBackfill(client, {
              startMs: backfillStartMs,
              endMs: endDayMs,
              maxChunks: Infinity,
              saveCursor: false,
            })
            hourlyBuckets += bf.hourlyBuckets
            dailyBuckets += bf.dailyBuckets
            backfillChunks += bf.chunksRun
            await client.query('BEGIN')
            try {
              const wmUpdate = await advanceWatermarkCas()
              if (bf.complete && (wmUpdate.rowCount ?? 1) > 0) {
                await markRollupSchemaReady(client, String(latestRow.created_at))
                schemaVersion = DASHBOARD_ROLLUP_SCHEMA_VERSION
                backfillComplete = true
              } else {
                backfillComplete = false
              }
              await client.query('COMMIT')
            } catch (err) {
              try {
                await client.query('ROLLBACK')
              } catch {}
              throw err
            }
          } else {
            await client.query('BEGIN')
            try {
              const rangeOpts = Number.isFinite(backfillStartMs)
                ? {
                    hourlySinceIso: new Date(backfillStartMs).toISOString(),
                    dailySinceIso: new Date(minDayMs).toISOString(),
                  }
                : {}
              const part = await aggregateRangeInTx(client, rangeOpts)
              hourlyBuckets += part.hourlyBuckets
              dailyBuckets += part.dailyBuckets
              const wmUpdate = await advanceWatermarkCas()
              if ((wmUpdate.rowCount ?? 1) > 0) {
                await markRollupSchemaReady(client, String(latestRow.created_at))
                schemaVersion = DASHBOARD_ROLLUP_SCHEMA_VERSION
                backfillComplete = true
              }
              await client.query('COMMIT')
            } catch (err) {
              try {
                await client.query('ROLLBACK')
              } catch {}
              throw err
            }
          }
        } else {
          // Incremental hot-tail pass first so recent buckets & watermark stay fresh even while
          // chunked v2 historical backfill drains across ticks.
          await client.query('BEGIN')
          try {
            const part = await aggregateRangeInTx(client, { hourlySinceIso, dailySinceIso })
            hourlyBuckets += part.hourlyBuckets
            dailyBuckets += part.dailyBuckets
            // Step 6 watermark advance must use CAS matching the pre-read watermark so concurrent
            // external resets (e.g. reprice rewind) can never be overwritten.
            const wmUpdate = await advanceWatermarkCas()
            if ((wmUpdate.rowCount ?? 1) > 0) {
              await advanceV2Watermark(client, String(latestRow.created_at))
            }
            await client.query('COMMIT')
          } catch (err) {
            try {
              await client.query('ROLLBACK')
            } catch {}
            throw err
          }

          if (needsBackfill) {
            const hourlySinceMs = Date.parse(hourlySinceIso)
            const targetEndMs = Math.ceil(hourlySinceMs / DAY_MS) * DAY_MS
            const parsedCursor = backfillCursorIso ? Date.parse(backfillCursorIso) : NaN
            let cursorStartMs = Number.isFinite(parsedCursor) ? Math.floor(parsedCursor / DAY_MS) * DAY_MS : NaN
            if (!Number.isFinite(cursorStartMs)) {
              const minHist = await client.query(
                'SELECT created_at FROM usage_logs WHERE created_at < $1 ORDER BY created_at ASC LIMIT 1',
                [new Date(targetEndMs).toISOString()],
              )
              const minHistMs = minHist.rows?.[0]?.created_at ? Date.parse(String(minHist.rows[0].created_at)) : NaN
              cursorStartMs = Number.isFinite(minHistMs) ? Math.floor(minHistMs / DAY_MS) * DAY_MS : targetEndMs
            }

            if (cursorStartMs < targetEndMs) {
              const maxChunks = Math.max(1, Math.floor(Number(backfillDaysPerTick) || DEFAULT_BACKFILL_DAYS_PER_TICK))
              const bf = await runChunkedBackfill(client, {
                startMs: cursorStartMs,
                endMs: targetEndMs,
                maxChunks,
                saveCursor: true,
              })
              hourlyBuckets += bf.hourlyBuckets
              dailyBuckets += bf.dailyBuckets
              backfillChunks += bf.chunksRun
              backfillComplete = bf.complete
            } else {
              backfillComplete = true
            }

            if (backfillComplete) {
              await client.query('BEGIN')
              try {
                await markRollupSchemaReady(client, String(latestRow.created_at))
                await client.query('COMMIT')
                schemaVersion = DASHBOARD_ROLLUP_SCHEMA_VERSION
              } catch (err) {
                try {
                  await client.query('ROLLBACK')
                } catch {}
                throw err
              }
            } else {
              // Keep draining remaining historical UTC days on subsequent scheduled ticks.
              markDashboardUsageDirty(runtime)
            }
          }
        }
      } catch (err) {
        markDashboardUsageDirty(runtime)
        throw err
      }

      lastReconcileAt = nowMs

      if (typeof dashboardCache?.invalidateNamespaces === 'function') {
        await dashboardCache.invalidateNamespaces(AGGREGATOR_INVALIDATE_NAMESPACES).catch(() => {})
      }

      // Prune stale outbox rows when the corresponding outbox is enabled, or during an explicit
      // full backfill (cleans up leftover rows left behind after disabling an outbox flag).
      let outboxPruned = 0
      try {
        if (fullBackfill || isOutboxEnabled('scheduler', runtime)) {
          const schedPrune = await client.query(
            `DELETE FROM scheduler_outbox WHERE created_at < NOW() - INTERVAL '${OUTBOX_RETENTION_HOURS} hours'`,
          )
          outboxPruned += Number(schedPrune.rowCount) || 0
        }
        if (fullBackfill || isOutboxEnabled('auth', runtime)) {
          const authPrune = await client.query(
            `DELETE FROM auth_cache_invalidation_outbox WHERE created_at < NOW() - INTERVAL '${OUTBOX_RETENTION_HOURS} hours'`,
          )
          outboxPruned += Number(authPrune.rowCount) || 0
        }
      } catch {}

      return {
        skipped: false,
        hourlyBuckets,
        dailyBuckets,
        outboxPruned,
        latestAt: String(latestRow.created_at),
        schemaVersion,
        backfillComplete,
        backfillChunks,
      }
    } finally {
      if (locked) {
        try {
          await client.query('SELECT pg_advisory_unlock(hashtext($1))', [AGG_LOCK_KEY])
        } catch {}
      }
      client.release()
    }
  } finally {
    if (leaderLock?.acquired && typeof dashboardCache?.releaseLeaderLock === 'function') {
      await dashboardCache.releaseLeaderLock(LEADER_LOCK_NAME, leaderLock).catch(() => {})
    }
  }
}

export function startDashboardAggregator(pool, { intervalMs = DEFAULT_INTERVAL_MS, cacheRuntime = null } = {}) {
  stopDashboardAggregator()
  if (!pool) return
  const tick = async () => {
    if (running) return
    running = true
    try {
      await runDashboardAggregation(pool, { cacheRuntime, allowIdleSkip: true })
    } catch (err) {
      console.warn('[dashboard-aggregator]', err?.message || err)
    } finally {
      running = false
    }
  }
  // Initial non-blocking catch-up after startup settles
  kickoff = setTimeout(() => {
    kickoff = null
    void tick()
  }, 5_000)
  kickoff.unref?.()
  timer = setInterval(tick, Math.max(10_000, Number(intervalMs) || DEFAULT_INTERVAL_MS))
  timer.unref?.()
}

export function stopDashboardAggregator() {
  if (kickoff) {
    clearTimeout(kickoff)
    kickoff = null
  }
  if (timer) {
    clearInterval(timer)
    timer = null
  }
}
