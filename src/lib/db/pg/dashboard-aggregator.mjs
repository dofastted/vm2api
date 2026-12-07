/**
 * Incremental dashboard usage aggregator for PostgreSQL.
 *
 * Modeled on sub2api's `DashboardAggregationService` (`034_usage_dashboard_aggregation_tables.sql`):
 * rolls up `usage_logs` into `usage_dashboard_hourly`, `usage_dashboard_daily`,
 * `usage_dashboard_hourly_users`, `usage_dashboard_daily_users`, and
 * `usage_dashboard_hourly_models` under a PG advisory lock.
 */

import { ignoredErrorSqlList } from '../../admin/error-class.mjs'
import { getCacheRuntime } from '../../cache/index.mjs'

const AGG_LOCK_KEY = 'vm2api_dashboard_aggregator_v1'
const LEADER_LOCK_NAME = 'dashboard-agg'
const LEADER_LOCK_TTL_MS = 300_000
const DEFAULT_INTERVAL_MS = 60_000
const IDLE_RECONCILE_INTERVAL_MS = 5 * 60_000
const OUTBOX_RETENTION_HOURS = 24
const HOUR_MS = 3_600_000
const DAY_MS = 86_400_000
const IGNORED_CODES_SQL = ignoredErrorSqlList()
const AGG_ERROR_PRED = `(u.status >= 400 OR (u.error_code IS NOT NULL AND u.error_code <> '' AND u.error_code NOT IN (${IGNORED_CODES_SQL})))`
const REDIS_DIRTY_KEY = 'dash:agg:dirty'
const REDIS_DIRTY_TTL_MS = 10 * 60_000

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

      // Look back 2 hours from watermark, then floor to whole UTC hour / UTC day
      // `.000Z` ISO-8601 constants so `u.created_at >= $1` hits idx_usage_logs_created_id
      // in a single pass and never drops `:00:00.xxxZ` rows (since ASCII '.' < 'Z').
      let hourlySinceIso = ''
      let dailySinceIso = ''
      if (prevAt) {
        const parsed = Date.parse(prevAt)
        if (Number.isFinite(parsed)) {
          const lookbackMs = parsed - 2 * HOUR_MS
          hourlySinceIso = new Date(Math.floor(lookbackMs / HOUR_MS) * HOUR_MS).toISOString()
          dailySinceIso = new Date(Math.floor(lookbackMs / DAY_MS) * DAY_MS).toISOString()
        }
      }

      const maxRes = await client.query(
        'SELECT created_at, id FROM usage_logs ORDER BY created_at DESC, id DESC LIMIT 1',
      )
      const latestRow = maxRes.rows?.[0] || null
      if (!latestRow) {
        localUsageDirty = false
        lastReconcileAt = nowMs
        return { skipped: false, hourlyBuckets: 0, dailyBuckets: 0, latestAt: '' }
      }

      // Idle fast-path for scheduled ticks ONLY: requires dirty flag clear (both local + Redis),
      // non-empty watermark matching latest row, AND within periodic reconciliation interval.
      // Never relies solely on `latestRow` because `usage_logs.id` is TEXT (non-monotonic).
      if (
        allowIdleSkip &&
        !dirty &&
        !reconcileDue &&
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

      const hourlyWhereU = hourlySinceIso ? 'WHERE u.created_at >= $1' : ''
      const hourlyParams = hourlySinceIso ? [hourlySinceIso] : []
      const dailyParams = dailySinceIso ? [dailySinceIso] : []

      await client.query('BEGIN')
      try {
        // 1 + 3 + 5. Single-pass materialized CTE over `usage_logs` writing hourly users,
        // hourly model breakdown, and hourly totals together (3 index scans -> 1).
        const hourlyRes = await client.query(
          `
        WITH base AS MATERIALIZED (
          SELECT
            date_trunc('hour', u.created_at::timestamptz) AS bucket_start,
            NULLIF(u.user_id, '') AS user_id,
            COALESCE(NULLIF(u.model, ''), '__unknown__') AS model,
            CASE WHEN ${AGG_ERROR_PRED} THEN 1 ELSE 0 END AS is_error,
            u.input_tokens,
            u.output_tokens,
            u.cache_creation_tokens,
            u.cache_creation_5m_tokens,
            u.cache_creation_1h_tokens,
            u.cache_read_tokens,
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
        )
        INSERT INTO usage_dashboard_hourly (
          bucket_start, total_requests, error_requests, input_tokens, output_tokens,
          cache_creation_tokens, cache_creation_5m_tokens, cache_creation_1h_tokens,
          cache_read_tokens, total_cost, actual_cost,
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
        ${dailySinceIso ? 'WHERE bucket_start >= $1::timestamptz' : ''}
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
          cache_read_tokens, total_cost, actual_cost,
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
            COALESCE(SUM(u.total_cost), 0)::double precision AS total_cost,
            COALESCE(SUM(u.actual_cost), 0)::double precision AS actual_cost,
            COALESCE(SUM(u.total_duration_ms), 0)::bigint AS total_duration_ms,
            COALESCE(SUM(u.duration_count), 0)::bigint AS duration_count,
            COALESCE(SUM(u.total_ttft_ms), 0)::bigint AS total_ttft_ms,
            COALESCE(SUM(u.ttft_count), 0)::bigint AS ttft_count
          FROM usage_dashboard_hourly u
          ${dailySinceIso ? 'WHERE u.bucket_start >= $1::timestamptz' : ''}
          GROUP BY 1
        ) d
        LEFT JOIN (
          SELECT bucket_date, COUNT(*)::bigint AS active_users
          FROM usage_dashboard_daily_users
          ${dailySinceIso ? "WHERE bucket_date >= ($1::timestamptz AT TIME ZONE 'UTC')::date" : ''}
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

        // 6. Advance watermark conditionally (CAS) so an external rewind (e.g. migration 016
        // or direct SQL reset while this pass ran) can never be overwritten.
        await client.query(
          `
        UPDATE usage_dashboard_aggregation_watermark
        SET last_aggregated_at = $1, last_aggregated_id = $2, updated_at = NOW()
        WHERE id = 1
          AND last_aggregated_at = $3
          AND last_aggregated_id = $4
        `,
          [String(latestRow.created_at), String(latestRow.id), rawPrevAt, rawPrevId],
        )

        await client.query('COMMIT')
        lastReconcileAt = nowMs

        if (typeof dashboardCache?.invalidateNamespaces === 'function') {
          await dashboardCache.invalidateNamespaces(['stats', 'stats-filtered', 'overview']).catch(() => {})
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
          hourlyBuckets: hourlyRes.rowCount || 0,
          dailyBuckets: dailyRes.rowCount || 0,
          outboxPruned,
          latestAt: String(latestRow.created_at),
        }
      } catch (err) {
        markDashboardUsageDirty(runtime)
        try {
          await client.query('ROLLBACK')
        } catch {}
        throw err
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
