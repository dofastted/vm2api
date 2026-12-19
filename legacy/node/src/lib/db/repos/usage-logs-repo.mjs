/**
 * Repository for `usage_logs` and `request_log_debug`.
 * Normal summaries (always, unless mode=off) and full redacted debug records.
 *
 * Usage log columns include created_at, ip_address, user_id/group_id,
 * actual_cost, and rate_multiplier. Records returned to callers keep the
 * historical `ts` / `ip` aliases so the panel API shape is unchanged; writers
 * may pass either name.
 */

import { DB_INSTANCE_ID, getDb, getPgPool, isDbOpen } from '../database.mjs'
import { resolveRepoPgPool } from '../pg/repo-helper.mjs'
import { readAll, usagePoolEnabled } from '../sqlite-pool.mjs'
import { sanitizePgParams, translateSqliteToPg } from '../pg/sql-compat.mjs'
import {
  FABLE_PRED_SQL,
  GEMINI_USAGE_VIA_LIST_SQL,
  LIFETIME_ACCOUNT_SQL,
  UNPRICED_PRED_SQL,
  VALID_ISO_TS_SQL,
  canonicalUsageVmIdSql,
  markDashboardUsageDirty,
  readDashboardRollupStateAsync,
  resetWatermarkBefore,
  runDashboardAggregation,
} from '../pg/dashboard-aggregator.mjs'
import { USAGE_LOG_COLUMNS, usageLogToRow } from '../pg/pg-log-writer.mjs'
import {
  archiveReferencedRefusalEvidence,
  evidenceSummaryBelongsToOwner,
  getRefusalEvidenceDebug,
  getRefusalEvidenceSummary,
  pruneOrphanedRefusalEvidence,
} from './refusal-evidence-logs-repo.mjs'
import { getCacheRuntime } from '../../cache/index.mjs'
import { collectErrors, enrichLogRow, excludeErrorClassSql, ingressAuthSql } from '../../admin/error-class.mjs'
import {
  costColumnsFromUsage,
  emptyCostBucket,
  positiveAmount,
  round8,
  shanghaiDayStartIso,
  sumCostBuckets as sumCostColumns,
  UNPRICED_MODEL,
} from '../../admin/pricing.mjs'
import { cacheHitStats } from '../../admin/cache-metrics.mjs'
import { extraWindowSince, WINDOW_5H_MS, WINDOW_7D_MS } from '../../pool/quota-window.mjs'
import {
  ERROR_PRED,
  SUCCESS_PRED,
  SLA_ERROR_PRED,
  SLA_SUCCESS_PRED,
  ownerPred,
  ownerPredPg,
  PROMPT_TOKENS_SQL,
  TOTAL_TOKENS_SQL,
  totalTokens,
} from './usage-log-preds.mjs'
import { foldInterceptRows } from '../../protocol/intercept-stats.mjs'
import { isStickySelectionReason } from '../../protocol/log-fields.mjs'

// Key self-service rows name the model the client sent; mapping targets stay internal.
const CLIENT_MODEL_SQL = "COALESCE(NULLIF(model, ''), NULLIF(requested_model, ''), NULLIF(upstream_model, ''))"
const KEY_SELF_MODELS = 50
const KEY_SELF_RECENT_MAX = 100

function emptyKeyUsage() {
  return {
    requests: 0,
    input_tokens: 0,
    output_tokens: 0,
    cache_read_tokens: 0,
    cache_creation_tokens: 0,
    total_tokens: 0,
    cost: 0,
  }
}

function addKeyUsage(into, row) {
  for (const k of ['requests', 'input_tokens', 'output_tokens', 'cache_read_tokens', 'cache_creation_tokens', 'cost']) {
    into[k] += Number(row[k] || 0)
  }
  into.total_tokens = into.input_tokens + into.output_tokens + into.cache_read_tokens + into.cache_creation_tokens
  into.cost = Math.round(into.cost * 1e6) / 1e6
}

/** settings key: ISO instant before which usage_logs rows may have been pruned. Monotonic. */
const DB_CREATED_AT_KEY = 'usage_logs_db_created_at'
const PRUNED_THROUGH_KEY = 'usage_logs_pruned_through'
const BILLING_STATS_CACHE_TTL_MS = 10_000
const BILLING_BACKFILL_INTERVAL_MS = 60_000
const MAX_INLINE_ALIGNED_WINDOWS = 250
const ROLLUP_HOUR_MS = 3_600_000
// VALID_ISO_TS_SQL on the health query's minute bucket (`SUBSTR(created_at, 1, 16)`): the same
// prefix/length checks, run on the bucket text (Rust billing_stats.rs `VALID_ISO_TS_BUCKET`).
const VALID_ISO_TS_BUCKET_SQL =
  "(LENGTH(bucket) = 16 AND bucket >= '0000-01-01T00:00' AND bucket < '9999-12-31T23:59' AND SUBSTR(bucket, 5, 1) = '-' AND SUBSTR(bucket, 8, 1) = '-' AND SUBSTR(bucket, 11, 1) = 'T')"

function posSql(col) {
  return `GREATEST(COALESCE(${col}, 0), 0)`
}

function buildAlignedWindowValuesCte(name, cols, rows, params, { pgNative = false } = {}) {
  if (!rows.length) return null
  const tuples = rows.map((row, idx) => {
    const placeholders = row.map((val) => {
      params.push(val)
      const ph = pgNative ? `$${params.length}` : '?'
      return idx === 0 ? `CAST(${ph} AS TEXT)` : ph
    })
    return `(${placeholders.join(', ')})`
  })
  return `${name}(${cols.join(', ')}) AS MATERIALIZED (VALUES ${tuples.join(', ')})`
}

function buildAlignedWindowJoins(accountWindows, { fiveHStart, sevenDStart, now, pgNative = false, params = null }) {
  const list = Array.isArray(accountWindows) ? accountWindows : []
  const exactRules = []
  const exactSeen = new Set()
  const accRules = []
  const accSeen = new Set()
  const vmRules = []
  const vmSeen = new Set()
  const boundaryInstantsMs = []
  const fiveHMs = Date.parse(fiveHStart)
  const sevenDMs = Date.parse(sevenDStart)
  let hasCustomW5 = false
  let hasCustomW7 = false
  let hasCustomFable = false

  for (const w of list) {
    const w5Ms = extraWindowSince(w?.reset_5h, WINDOW_5H_MS, now) ?? fiveHMs
    const w7Ms = extraWindowSince(w?.reset_7d, WINDOW_7D_MS, now) ?? sevenDMs
    const wfMs = w?.reset_7d_oi ? (extraWindowSince(w.reset_7d_oi, WINDOW_7D_MS, now) ?? sevenDMs) : null
    const w5 = new Date(w5Ms).toISOString()
    const w7 = new Date(w7Ms).toISOString()
    const wf = wfMs != null ? new Date(wfMs).toISOString() : null
    boundaryInstantsMs.push(w5Ms, w7Ms)
    if (wfMs != null) boundaryInstantsMs.push(wfMs)
    if (w5 !== fiveHStart) hasCustomW5 = true
    if (w7 !== sevenDStart) hasCustomW7 = true
    if (wf != null) hasCustomFable = true

    const acc = w?.account_id || ''
    const vm = w?.vm_id || ''
    const exactKey = `${acc}\0${vm}`
    if (!exactSeen.has(exactKey)) {
      exactSeen.add(exactKey)
      exactRules.push([acc, vm, w5, w7, wf])
    }
    if (acc && !accSeen.has(acc)) {
      accSeen.add(acc)
      accRules.push([acc, w5, w7, wf])
    }
    if (vm && !vmSeen.has(vm)) {
      vmSeen.add(vm)
      vmRules.push([vm, w5, w7, wf])
    }
  }

  const pushTextParam = (target, val) => {
    target.push(val)
    return pgNative ? `CAST($${target.length} AS TEXT)` : 'CAST(? AS TEXT)'
  }

  if (!hasCustomW5 && !hasCustomW7 && !hasCustomFable) {
    const w5Target = pgNative && params ? params : []
    const w7Target = pgNative && params ? params : []
    return {
      ctes: [],
      joins: [],
      cteParams: [],
      w5Expr: pushTextParam(w5Target, fiveHStart),
      w5Params: pgNative && params ? [] : w5Target,
      w7Expr: pushTextParam(w7Target, sevenDStart),
      w7Params: pgNative && params ? [] : w7Target,
      wfExpr: null,
      wantFable: false,
      boundaryInstantsMs,
    }
  }

  const ctes = []
  const joins = []
  const cteParams = pgNative && params ? params : []
  const exactCte = buildAlignedWindowValuesCte('win_exact', ['acc', 'vm', 'w5', 'w7', 'wf'], exactRules, cteParams, {
    pgNative,
  })
  if (exactCte) {
    ctes.push(exactCte)
    joins.push("LEFT JOIN win_exact we ON we.acc = base.account_id AND we.vm = COALESCE(base.vm_id, '')")
  }
  const accCte = buildAlignedWindowValuesCte('win_acc', ['acc', 'w5', 'w7', 'wf'], accRules, cteParams, { pgNative })
  if (accCte) {
    ctes.push(accCte)
    joins.push('LEFT JOIN win_acc wa ON wa.acc = base.account_id')
  }
  const vmCte = buildAlignedWindowValuesCte('win_vm', ['vm', 'w5', 'w7', 'wf'], vmRules, cteParams, { pgNative })
  if (vmCte) {
    ctes.push(vmCte)
    joins.push('LEFT JOIN win_vm wv ON wv.vm = base.vm_id')
  }

  const w5Target = pgNative && params ? params : []
  const w7Target = pgNative && params ? params : []
  const w5Fallback = pushTextParam(w5Target, fiveHStart)
  const w7Fallback = pushTextParam(w7Target, sevenDStart)
  const w5Parts = [exactCte && 'we.w5', accCte && 'wa.w5', vmCte && 'wv.w5', w5Fallback].filter(Boolean)
  const w7Parts = [exactCte && 'we.w7', accCte && 'wa.w7', vmCte && 'wv.w7', w7Fallback].filter(Boolean)
  const wfBranches = [
    exactCte && 'WHEN we.w5 IS NOT NULL THEN we.wf',
    accCte && 'WHEN wa.w5 IS NOT NULL THEN wa.wf',
    vmCte && 'WHEN wv.w5 IS NOT NULL THEN wv.wf',
  ].filter(Boolean)

  return {
    ctes,
    joins,
    cteParams: pgNative && params ? [] : cteParams,
    w5Expr: `COALESCE(${w5Parts.join(', ')})`,
    w5Params: pgNative && params ? [] : w5Target,
    w7Expr: `COALESCE(${w7Parts.join(', ')})`,
    w7Params: pgNative && params ? [] : w7Target,
    wfExpr: hasCustomFable ? `CASE ${wfBranches.join(' ')} ELSE CAST(NULL AS TEXT) END` : null,
    wantFable: hasCustomFable,
    boundaryInstantsMs,
  }
}

// Hourly rollup rows replaced by their raw `usage_logs` rows (`split_keys`) are excluded from the
// rollup branch by their full primary key.
const SPLIT_KEY_ANTI_JOIN_SQL =
  'NOT EXISTS (SELECT 1 FROM split_keys k WHERE k.k_bucket = r.bucket_start AND k.k_acc = r.account_id AND k.k_vm = r.vm_id AND k.k_life = r.lifetime_account_id AND k.k_fable = r.is_fable)'

// A raw `usage_logs u` row of hour `sh` belongs to a replaced rollup tuple; the key expressions are
// the aggregator's (`dashboard-aggregator.mjs` hourly accounts insert), so every raw row maps onto
// exactly the rollup row that summed it.
const SPLIT_KEY_MATCH_SQL = `EXISTS (SELECT 1 FROM split_keys k WHERE k.k_bucket = sh.bucket_start \
AND k.k_acc = COALESCE(NULLIF(u.final_account_id, ''), NULLIF(u.account_id, ''), u.vm_id, '—') \
AND k.k_vm = COALESCE(${canonicalUsageVmIdSql('u.vm_id', 'u.via')}, '') \
AND k.k_life = COALESCE(${LIFETIME_ACCOUNT_SQL}, '') \
AND k.k_fable = CASE WHEN ${FABLE_PRED_SQL} THEN 1 ELSE 0 END)`

const hourIsoSql = (e) => `to_char(${e} AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"')`

/**
 * `split_keys` / `split_hours` / `split_hours_novm`: the hourly rollup tuples whose own effective
 * window boundary (resolved through the same `win_exact` / `win_acc` / `win_vm` joins as `scoped`)
 * falls strictly inside their hour, plus aligned negative tuples. Only those tuples are recomputed
 * from `usage_logs`; every other account keeps its hourly row, so one account's mid-hour reset no
 * longer re-reads the whole hour of every account. Mirrors Rust `billing_stats::split_ctes`.
 */
function buildSplitCtes({ splitHoursPh, negative, sealedTsPh, unprunedTsPh, winJoinSql, bounds }) {
  const scope = []
  const keep = []
  if (splitHoursPh) {
    scope.push(`r.bucket_start = ANY(${splitHoursPh}::timestamptz[])`)
    const inside = (e) => `((${e}) > base.lo_iso AND (${e}) < base.hi_iso)`
    const [today, w5, w7, wf] = bounds
    const any = [today, w5, w7].filter(Boolean).map(inside)
    if (wf) any.push(`(base.k_fable = 1 AND ${inside(wf)})`)
    // Every effective boundary is one of the instants the split hours were built from, so a boundary
    // strictly inside a scoped tuple's hour implies that hour is a split hour.
    keep.push(`(${any.join(' OR ')})`)
  }
  if (negative) {
    const c = ['has_negative = 1', `bucket_start < ${sealedTsPh}`]
    if (unprunedTsPh) c.push(`bucket_start >= ${unprunedTsPh}`)
    scope.push(`(${c.map((x) => `r.${x}`).join(' AND ')})`)
    keep.push(`(${c.map((x) => `base.${x}`).join(' AND ')})`)
  }
  return [
    `split_keys(k_bucket, k_acc, k_vm, k_life, k_fable) AS MATERIALIZED (
        SELECT DISTINCT base.bucket_start, base.k_acc, base.k_vm, base.k_life, base.k_fable
        FROM (
          SELECT
            r.bucket_start,
            r.has_negative,
            r.account_id,
            NULLIF(r.vm_id, '') AS vm_id,
            r.account_id AS k_acc,
            r.vm_id AS k_vm,
            r.lifetime_account_id AS k_life,
            r.is_fable AS k_fable,
            ${hourIsoSql('r.bucket_start')} AS lo_iso,
            ${hourIsoSql("(r.bucket_start + INTERVAL '1 hour')")} AS hi_iso
          FROM usage_dashboard_hourly_accounts r
          WHERE ${scope.join(' OR ')}
        ) base${winJoinSql}
        WHERE ${keep.join(' OR ')}
      )`,
    `split_hours(bucket_start, lo_iso, hi_iso, vm_ids) AS MATERIALIZED (
        SELECT k.k_bucket, ${hourIsoSql('k.k_bucket')}, ${hourIsoSql("(k.k_bucket + INTERVAL '1 hour')")}, array_agg(DISTINCT v.vm)
        FROM split_keys k
        CROSS JOIN LATERAL (VALUES (k.k_vm), (CASE WHEN k.k_vm LIKE 'gemini:%' THEN substr(k.k_vm, 8) END)) v(vm)
        WHERE v.vm IS NOT NULL AND v.vm <> ''
        GROUP BY k.k_bucket
      )`,
    `split_hours_novm(bucket_start, lo_iso, hi_iso) AS MATERIALIZED (
        SELECT DISTINCT k.k_bucket, ${hourIsoSql('k.k_bucket')}, ${hourIsoSql("(k.k_bucket + INTERVAL '1 hour')")}
        FROM split_keys k
        WHERE k.k_vm = ''
      )`,
  ]
}

function rollupBucketColumnsSql(prefix, filterExpr, { clampPositive = false, sumReqCount = false } = {}) {
  const num = (col) => (clampPositive ? `GREATEST(${col}, 0)` : col)
  const reqExpr = sumReqCount
    ? `COALESCE(SUM(req_count) FILTER (WHERE ${filterExpr}), 0)`
    : `COUNT(*) FILTER (WHERE ${filterExpr})`
  return `
      ${reqExpr} AS ${prefix}_requests,
      COALESCE(SUM(is_success) FILTER (WHERE ${filterExpr}), 0) AS ${prefix}_success,
      COALESCE(SUM(is_error) FILTER (WHERE ${filterExpr}), 0) AS ${prefix}_errors,
      COALESCE(SUM(${num('input_tokens')}) FILTER (WHERE ${filterExpr}), 0) AS ${prefix}_input_tokens,
      COALESCE(SUM(${num('output_tokens')}) FILTER (WHERE ${filterExpr}), 0) AS ${prefix}_output_tokens,
      COALESCE(SUM(${num('cache_read_tokens')}) FILTER (WHERE ${filterExpr}), 0) AS ${prefix}_cache_read_tokens,
      COALESCE(SUM(${num('cache_creation_tokens')}) FILTER (WHERE ${filterExpr}), 0) AS ${prefix}_cache_creation_tokens,
      COALESCE(SUM(prompt_tokens) FILTER (WHERE ${filterExpr}), 0) AS ${prefix}_prompt_tokens,
      COALESCE(SUM(${num('input_cost')}) FILTER (WHERE ${filterExpr}), 0) AS ${prefix}_input_cost,
      COALESCE(SUM(${num('output_cost')}) FILTER (WHERE ${filterExpr}), 0) AS ${prefix}_output_cost,
      COALESCE(SUM(${num('cache_read_cost')}) FILTER (WHERE ${filterExpr}), 0) AS ${prefix}_cache_read_cost,
      COALESCE(SUM(${num('cache_creation_cost')}) FILTER (WHERE ${filterExpr}), 0) AS ${prefix}_cache_creation_cost,
      COALESCE(SUM(${num('total_cost')}) FILTER (WHERE ${filterExpr}), 0) AS ${prefix}_total_cost,
      COALESCE(SUM(is_unpriced) FILTER (WHERE ${filterExpr}), 0) AS ${prefix}_unpriced`
}

function readRollupBucket(row, prefix, { roundCosts = false, emptyWithoutPrompt = false } = {}) {
  const requests = Number(row?.[`${prefix}_requests`] || 0)
  if (emptyWithoutPrompt && requests === 0) {
    return { ...emptyCostBucket(), unpriced: 0 }
  }
  const costVal = (key) => {
    const n = Number(row?.[`${prefix}_${key}`] || 0)
    return roundCosts ? round8(n) : n
  }
  return {
    requests,
    success: Number(row?.[`${prefix}_success`] || 0),
    errors: Number(row?.[`${prefix}_errors`] || 0),
    input_tokens: Number(row?.[`${prefix}_input_tokens`] || 0),
    output_tokens: Number(row?.[`${prefix}_output_tokens`] || 0),
    cache_read_tokens: Number(row?.[`${prefix}_cache_read_tokens`] || 0),
    cache_creation_tokens: Number(row?.[`${prefix}_cache_creation_tokens`] || 0),
    prompt_tokens: Number(row?.[`${prefix}_prompt_tokens`] || 0),
    input_cost: costVal('input_cost'),
    output_cost: costVal('output_cost'),
    cache_read_cost: costVal('cache_read_cost'),
    cache_creation_cost: costVal('cache_creation_cost'),
    total_cost: costVal('total_cost'),
    unpriced: Number(row?.[`${prefix}_unpriced`] || 0),
  }
}

function mergeCostBucketPair(a, b, { roundCosts = false, emptyWithoutPrompt = false } = {}) {
  if (!a) return b
  if (!b) return a
  const requests = Number(a.requests || 0) + Number(b.requests || 0)
  if (emptyWithoutPrompt && requests === 0) {
    return { ...emptyCostBucket(), unpriced: 0 }
  }
  const merged = {
    ...sumCostBuckets([a, b]),
    unpriced: Number(a.unpriced || 0) + Number(b.unpriced || 0),
  }
  if (roundCosts) {
    merged.input_cost = round8(merged.input_cost)
    merged.output_cost = round8(merged.output_cost)
    merged.cache_read_cost = round8(merged.cache_read_cost)
    merged.cache_creation_cost = round8(merged.cache_creation_cost)
    merged.total_cost = round8(merged.total_cost)
  }
  return merged
}

function billingStatsCacheKey(accountWindows) {
  if (!Array.isArray(accountWindows) || accountWindows.length === 0) return 'rolling'
  const normalized = accountWindows
    .map((win) => ({
      account_id: win?.account_id || '',
      vm_id: win?.vm_id || '',
      reset_5h: win?.reset_5h || null,
      reset_7d: win?.reset_7d || null,
      reset_7d_oi: win?.reset_7d_oi || null,
    }))
    .sort((a, b) =>
      `${a.account_id}\0${a.vm_id}`.localeCompare(`${b.account_id}\0${b.vm_id}`, 'en', { sensitivity: 'case' }),
    )
  return JSON.stringify(normalized)
}

// Preserve per-row prompt denominators when aligning account quota windows.
// Do not re-apply a single Anthropic formula on the mixed SUM (homepage/usage
// billing). Database-page PromptCacheMetricsPanel still uses input+read+write.
function sumCostBuckets(rows) {
  return {
    ...sumCostColumns(rows),
    prompt_tokens: rows.reduce((sum, row) => sum + (Number(row.prompt_tokens) || 0), 0),
  }
}

const SUMMARY_COLUMNS = USAGE_LOG_COLUMNS

function parseErrorDetails(value) {
  if (value == null || value === '') return null
  if (typeof value === 'object' && !Array.isArray(value)) return value
  try {
    const parsed = JSON.parse(String(value))
    return parsed && typeof parsed === 'object' && !Array.isArray(parsed) ? parsed : null
  } catch {
    return null
  }
}

const toRow = usageLogToRow

function fromRow(row) {
  if (!row) return null
  return {
    ...row,
    ts: row.created_at,
    ip: row.ip_address,
    stream: !!row.stream,
    has_tools: row.has_tools == null ? null : !!row.has_tools,
    upstream_type: row.upstream_type ?? null,
    error_details: parseErrorDetails(row.error_details),
  }
}

function timeCond(since, until) {
  const where = []
  const params = []
  if (since) {
    where.push('created_at >= ?')
    params.push(new Date(since).toISOString())
  }
  if (until) {
    where.push('created_at <= ?')
    params.push(new Date(until).toISOString())
  }
  return { cond: where.length ? `WHERE ${where.join(' AND ')}` : '', params }
}

function accountEventKey(row) {
  return `${row?.account_id || ''}\0${row?.vm_id || ''}`
}

function resolveAccountWindow(windows, row) {
  const list = Array.isArray(windows) ? windows : []
  return (
    list.find((w) => w.account_id === row.account_id && (w.vm_id || null) === (row.vm_id || null)) ||
    list.find((w) => w.account_id && w.account_id === row.account_id) ||
    list.find((w) => w.vm_id && w.vm_id === row.vm_id) ||
    null
  )
}

/**
 * Each account's rows are bucketed up to three times below (5h, 7d, fable), and
 * `Date.parse` on an ISO string is not free. Parse once while grouping and hang
 * the result off the row under a symbol: internal to _computeBillingStats, so it
 * never reaches JSON or a spread (#1497).
 */
const EVENT_AT = Symbol('cost_event_at_ms')

function groupCostEvents(rows = []) {
  const map = new Map()
  for (const row of rows) {
    row[EVENT_AT] = Date.parse(row.created_at)
    const key = accountEventKey(row)
    const list = map.get(key) || []
    list.push(row)
    map.set(key, list)
  }
  return map
}

/** Both flags are decided by _costEventsSince; see the comment on that query. */
function isFableRow(row) {
  return row?.fable === 1
}

/**
 * Sum one account's rows for one window in a single pass.
 *
 * The previous shape was `filter` -> `map` to a 13-field object per row ->
 * `sumCostBuckets` -> `filter` again for the unpriced count: three arrays and a
 * row-shaped object per event, repeated for every window of every account while
 * three settings pages poll `/api/panel/vms` every 5s (#1497). Nothing here is
 * materialised but the bucket itself.
 *
 * Accumulation order, the per-row coercions and the per-row `round8` on costs
 * are unchanged, so the sums are identical -- including the empty bucket, which
 * carries no `prompt_tokens` key.
 *
 * @param {object[]} rows      one account's cost events, in query order
 * @param {number} sinceMs     window start; a non-finite value takes every row
 * @param {((row: object) => boolean)|null} keep extra row test (the Fable window)
 */
function bucketEventsSince(rows = [], sinceMs, keep = null) {
  const since = Number(sinceMs)
  const openEnded = !Number.isFinite(since)
  const out = { ...emptyCostBucket(), prompt_tokens: 0, unpriced: 0 }
  let picked = 0
  for (const row of rows) {
    const at = row[EVENT_AT] ?? Date.parse(row.created_at)
    if (!Number.isFinite(at)) continue
    if (!openEnded && at < since) continue
    if (keep && !keep(row)) continue
    picked += 1
    out.requests += 1
    out.success += positiveAmount(Number(row.success || 0))
    out.errors += positiveAmount(Number(row.errors || 0))
    out.input_tokens += positiveAmount(Number(row.input_tokens || 0))
    out.output_tokens += positiveAmount(Number(row.output_tokens || 0))
    out.cache_read_tokens += positiveAmount(Number(row.cache_read_tokens || 0))
    out.cache_creation_tokens += positiveAmount(Number(row.cache_creation_tokens || 0))
    out.input_cost = round8(out.input_cost + positiveAmount(Number(row.input_cost || 0)))
    out.output_cost = round8(out.output_cost + positiveAmount(Number(row.output_cost || 0)))
    out.cache_read_cost = round8(out.cache_read_cost + positiveAmount(Number(row.cache_read_cost || 0)))
    out.cache_creation_cost = round8(out.cache_creation_cost + positiveAmount(Number(row.cache_creation_cost || 0)))
    out.total_cost = round8(out.total_cost + positiveAmount(Number(row.total_cost || 0)))
    out.prompt_tokens += Number(row.prompt_tokens) || 0
    if (row.unpriced === 1) out.unpriced += 1
  }
  return picked ? out : { ...emptyCostBucket(), unpriced: 0 }
}

function vmIdMatchCond(vmId, { col = 'vm_id', viaCol = 'via' } = {}) {
  const s = String(vmId || '').trim()
  if (s.startsWith('gemini:')) {
    const raw = s.slice('gemini:'.length).trim()
    if (raw) {
      return {
        sql: `(${col} = ? OR (${col} = ? AND LOWER(COALESCE(${viaCol}, '')) IN ${GEMINI_USAGE_VIA_LIST_SQL}))`,
        params: [s, raw],
      }
    }
  }
  return { sql: `${col} = ?`, params: [s] }
}

function filterCond({ since = null, until = null, vmId = null, accountId = null, apiKeyId = null } = {}) {
  const { cond, params } = timeCond(since, until)
  const parts = cond ? [cond.replace(/^WHERE /, '')] : []
  if (vmId) {
    const m = vmIdMatchCond(vmId)
    parts.push(m.sql)
    params.push(...m.params)
  }
  if (apiKeyId) {
    parts.push('api_key_id = ?')
    params.push(apiKeyId)
  }
  if (accountId) {
    parts.push('(account_id = ? OR final_account_id = ?)')
    params.push(accountId, accountId)
  }
  return { cond: parts.length ? `WHERE ${parts.join(' AND ')}` : '', params }
}

/** Select a percentile from sorted values by nearest rank. */
export function percentile(sorted, p) {
  if (!sorted.length) return null
  const i = Math.min(sorted.length - 1, Math.max(0, Math.ceil(sorted.length * p) - 1))
  return sorted[i]
}

function summarizeLatency(values) {
  const s = (values || [])
    .map((v) => Number(v))
    .filter((v) => Number.isFinite(v))
    .sort((a, b) => a - b)
  if (!s.length) {
    return { samples: 0, p50_ms: null, p90_ms: null, p95_ms: null, p99_ms: null, avg_ms: null, max_ms: null }
  }
  return {
    samples: s.length,
    p50_ms: percentile(s, 0.5),
    p90_ms: percentile(s, 0.9),
    p95_ms: percentile(s, 0.95),
    p99_ms: percentile(s, 0.99),
    avg_ms: Math.round(s.reduce((a, b) => a + b, 0) / s.length),
    max_ms: s[s.length - 1],
  }
}

export class UsageLogsRepo {
  constructor(db = getDb(), { pgPool = null } = {}) {
    this.db = db
    this._pgPool = pgPool
    // Panel endpoints request the same expensive billing snapshot several times
    // during one refresh. Keep this cache repository-local so it never affects
    // request accounting or persists across processes.
    this._billingStatsCache = new Map()
    this._billingStatsInflight = new Map()
    this._billingBackfillAt = 0
    this._billingBackfillInflight = null
    this._coverageMetaCache = { schemaRow: undefined, originRow: null, prunedRow: null, fetchedAt: 0 }
    this._coverageMetaGen = 0
    this._insert = db.prepare(`
      INSERT INTO usage_logs (${SUMMARY_COLUMNS.join(', ')})
      VALUES (${SUMMARY_COLUMNS.map(() => '?').join(', ')})
    `)
    this._insertIfAbsent = db.prepare(`
      INSERT OR IGNORE INTO usage_logs (${SUMMARY_COLUMNS.join(', ')})
      VALUES (${SUMMARY_COLUMNS.map(() => '?').join(', ')})
    `)
    this._insertDebug = db.prepare(`
      INSERT INTO request_log_debug (request_id, ts, record_json) VALUES (?, ?, ?)
      ON CONFLICT(request_id) DO UPDATE SET ts = excluded.ts, record_json = excluded.record_json
    `)
    this._insertDebugIfAbsent = db.prepare(`
      INSERT OR IGNORE INTO request_log_debug (request_id, ts, record_json) VALUES (?, ?, ?)
    `)
    this._getDebug = db.prepare('SELECT record_json FROM request_log_debug WHERE request_id = ?')
    this._vmOwner = db.prepare('SELECT owner_user_id FROM vms WHERE id = ?')
    this._geminiOwner = null
    try {
      this._geminiOwner = db.prepare('SELECT owner_user_id FROM gemini_environment_owners WHERE env_id = ?')
    } catch {}
    this._listDebug = db.prepare('SELECT record_json FROM request_log_debug ORDER BY ts DESC LIMIT ?')
    this._getByRequestId = db.prepare('SELECT * FROM usage_logs WHERE request_id = ?')
    this._addDurationByRequestId = db.prepare(
      'UPDATE usage_logs SET duration_ms = COALESCE(duration_ms, 0) + ? WHERE request_id = ?',
    )
    // OCTET_LENGTH counts encoded bytes and lets SQLite read TEXT size from metadata without loading each body.
    this._debugBytes = db.prepare('SELECT COALESCE(SUM(OCTET_LENGTH(record_json)), 0) AS n FROM request_log_debug')
    this._debugCount = db.prepare('SELECT COUNT(*) AS n FROM request_log_debug')
    this._deleteOldUsage = db.prepare('DELETE FROM usage_logs WHERE created_at < ?')
    this._deleteOldDebug = db.prepare('DELETE FROM request_log_debug WHERE ts < ?')
    this._selectPruneBatch = db.prepare(
      'SELECT id, created_at FROM usage_logs WHERE created_at < ? ORDER BY created_at ASC, id ASC LIMIT ?',
    )
    this._trimDebugWindow = db.prepare(`
      DELETE FROM request_log_debug
      WHERE request_id IN (
        SELECT request_id FROM (
          SELECT request_id,
                 SUM(OCTET_LENGTH(record_json)) OVER (
                   ORDER BY ts DESC, request_id DESC
                   ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW
                 ) AS cum_bytes
          FROM request_log_debug
        ) t
        WHERE cum_bytes > ?
      )
    `)
  }

  /** Cheap EXISTS: ≥1 2xx row visible to the caller (same ownerPred as request-log stats). */
  hasSuccessfulRequest({ owner_user_id = null } = {}) {
    const own = ownerPred(owner_user_id)
    const where = own.sql ? `AND ${own.sql}` : ''
    const row = this.db
      .prepare(`SELECT 1 AS ok FROM usage_logs WHERE status >= 200 AND status < 300 ${where} LIMIT 1`)
      .get(...own.params)
    return !!row
  }

  _resolvePgPool() {
    return resolveRepoPgPool(this.db, this._pgPool)
  }

  async hasSuccessfulRequestAsync({ owner_user_id = null } = {}) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.hasSuccessfulRequest({ owner_user_id })
    const own = ownerPredPg(owner_user_id, 1)
    const where = own.sql ? `AND ${own.sql}` : ''
    const { rows } = await pgPool.query(
      `SELECT 1 AS ok FROM usage_logs WHERE status >= 200 AND status < 300 ${where} LIMIT 1`,
      own.params,
    )
    return rows.length > 0
  }

  belongsToOwner(requestId, ownerUserId) {
    if (!requestId) return false
    if (!ownerUserId) return true
    const own = ownerPred(ownerUserId)
    const row = this.db
      .prepare(`SELECT 1 AS ok FROM usage_logs WHERE request_id = ? AND ${own.sql} LIMIT 1`)
      .get(requestId, ...own.params)
    if (row) return true
    const evidence = getRefusalEvidenceSummary(this.db, requestId)
    return evidence ? evidenceSummaryBelongsToOwner(this.db, evidence, ownerUserId) : false
  }

  getByRequestId(requestId) {
    if (!requestId) return null
    const row = this._getByRequestId.get(requestId)
    if (row) return enrichLogRow(fromRow(row))
    const evidence = getRefusalEvidenceSummary(this.db, requestId)
    return evidence ? enrichLogRow(fromRow(evidence)) : null
  }

  insertSummary(rec) {
    this._insert.run(...toRow(rec))
    return rec
  }

  vmOwnerOf(vmId) {
    if (!vmId) return null
    const id = String(vmId).trim()
    if (!id) return null
    if (id.startsWith('gemini:') || id.startsWith('gemini-') || id.startsWith('gmock-')) {
      const envId = id.startsWith('gemini:') ? id.slice('gemini:'.length) : id
      if (envId && this._geminiOwner) {
        try {
          const owner = this._geminiOwner.get(envId)?.owner_user_id
          if (owner) return String(owner).trim() || null
        } catch {}
      }
    }
    const vmOwner = this._vmOwner.get(id)?.owner_user_id || null
    if (vmOwner) return vmOwner
    if (this._geminiOwner) {
      try {
        const owner = this._geminiOwner.get(id)?.owner_user_id
        if (owner) return String(owner).trim() || null
      } catch {}
    }
    return null
  }

  /** INSERT OR IGNORE (legacy import path). @returns true when inserted */
  insertSummaryIfAbsent(rec) {
    return this._insertIfAbsent.run(...toRow(rec)).changes > 0
  }

  insertDebug(requestId, ts, record) {
    this._insertDebug.run(requestId, ts || new Date().toISOString(), JSON.stringify(record))
  }

  insertDebugIfAbsent(requestId, ts, record) {
    return this._insertDebugIfAbsent.run(requestId, ts || new Date().toISOString(), JSON.stringify(record)).changes > 0
  }

  /**
   * Fold a zero-token local tool-continuation drain turn into its parent
   * token-bearing request row (adding wall time and appending a compact
   * continuation record onto `hop_meta.tool_continuations` in both normal
   * and debug modes so the UI can surface merged tool calls under the parent).
   */
  mergeToolContinuation(parentRequestId, { durationMs = 0, continuation = null } = {}) {
    if (!parentRequestId) return false
    const deltaMs = Number.isFinite(Number(durationMs)) && Number(durationMs) > 0 ? Math.trunc(Number(durationMs)) : 0
    let updated = false
    if (deltaMs > 0) {
      updated = this._addDurationByRequestId.run(deltaMs, parentRequestId).changes > 0
    }
    if (continuation && typeof continuation === 'object') {
      const dbgRow = this._getDebug.get(parentRequestId)
      if (dbgRow?.record_json) {
        try {
          const rec = JSON.parse(dbgRow.record_json)
          if (rec && typeof rec === 'object') {
            if (deltaMs > 0) rec.duration_ms = (Number(rec.duration_ms) || 0) + deltaMs
            const hopMeta = rec.hop_meta && typeof rec.hop_meta === 'object' ? rec.hop_meta : {}
            const list = Array.isArray(hopMeta.tool_continuations) ? [...hopMeta.tool_continuations] : []
            if (list.length < 64) list.push(continuation)
            rec.hop_meta = { ...hopMeta, tool_continuations: list }
            this._insertDebug.run(parentRequestId, rec.ts || new Date().toISOString(), JSON.stringify(rec))
            updated = true
          }
        } catch {}
      } else {
        const parentRow = this._getByRequestId.get(parentRequestId)
        if (parentRow) {
          const ts = parentRow.created_at || continuation.ts || new Date().toISOString()
          const rec = {
            request_id: parentRequestId,
            ts,
            duration_ms: Number(parentRow.duration_ms) || deltaMs,
            hop_meta: { tool_continuations: [continuation] },
          }
          this._insertDebug.run(parentRequestId, ts, JSON.stringify(rec))
          updated = true
        }
      }
    }
    return updated
  }

  getDebug(requestId) {
    const row = this._getDebug.get(requestId)
    if (row) {
      try {
        return enrichLogRow(JSON.parse(row.record_json))
      } catch {
        return null
      }
    }
    const evidence = getRefusalEvidenceDebug(this.db, requestId)
    return evidence ? enrichLogRow(evidence) : null
  }

  listDebug({ limit = 20, owner_user_id = null } = {}) {
    const n = Math.max(1, Math.min(100, Number(limit) || 20))
    const own = ownerPred(owner_user_id)
    if (!own.sql) {
      return this._listDebug
        .all(n)
        .map((r) => {
          try {
            return enrichLogRow(JSON.parse(r.record_json))
          } catch {
            return null
          }
        })
        .filter(Boolean)
    }
    return this.db
      .prepare(`
      SELECT d.record_json
      FROM request_log_debug d
      JOIN usage_logs u ON u.request_id = d.request_id
      WHERE ${own.sql}
      ORDER BY d.ts DESC
      LIMIT ?
    `)
      .all(...own.params, n)
      .map((r) => {
        try {
          return enrichLogRow(JSON.parse(r.record_json))
        } catch {
          return null
        }
      })
      .filter(Boolean)
  }

  /**
   * Filtered, paginated query over summaries (newest first).
   * @returns {{ items: object[], total: number }}
   */
  query({
    limit = 50,
    offset = 0,
    api_key_id = null,
    vm_id = null,
    account_id = null,
    model = null,
    status = null,
    protocol = null,
    since = null,
    until = null,
    q = null,
    error_class = null,
    exclude_error_class = null,
    maxLimit = 500,
    owner_user_id = null,
  } = {}) {
    const where = []
    const params = []
    const own = ownerPred(owner_user_id)
    if (own.sql) {
      where.push(own.sql)
      params.push(...own.params)
    }
    if (api_key_id) {
      where.push('api_key_id = ?')
      params.push(api_key_id)
    }
    if (vm_id) {
      const m = vmIdMatchCond(vm_id)
      where.push(m.sql)
      params.push(...m.params)
    }
    if (account_id) {
      where.push('account_id = ?')
      params.push(account_id)
    }
    if (model) {
      where.push('model = ?')
      params.push(model)
    }
    if (protocol) {
      where.push('protocol = ?')
      params.push(protocol)
    }
    if (error_class && (status == null || status === '')) status = 'error'
    if (status != null && status !== '') {
      if (String(status) === 'error') where.push(ERROR_PRED)
      else if (String(status) === 'ok') where.push('(status < 400 AND status IS NOT NULL)')
      else {
        where.push('status = ?')
        params.push(Number(status))
      }
    }
    if (!error_class && exclude_error_class) {
      const excludeSql = excludeErrorClassSql(exclude_error_class)
      if (excludeSql) where.push(excludeSql)
    }
    if (since) {
      where.push('created_at >= ?')
      params.push(new Date(since).toISOString())
    }
    if (until) {
      where.push('created_at <= ?')
      params.push(new Date(until).toISOString())
    }
    if (q) {
      where.push(
        '(LOWER(path) LIKE ? OR LOWER(error_code) LIKE ? OR LOWER(error_message) LIKE ? OR LOWER(request_id) LIKE ? OR LOWER(upstream_type) LIKE ?)',
      )
      const like = `%${String(q).slice(0, 100).toLowerCase()}%`
      params.push(like, like, like, like, like)
    }
    const cond = where.length ? `WHERE ${where.join(' AND ')}` : ''
    const cap = Math.max(1, Math.min(5000, Number(maxLimit) || 500))
    const n = Math.max(1, Math.min(cap, Number(limit) || 50))
    const off = Math.max(0, Number(offset) || 0)
    if (error_class) {
      const scan = Math.min(5000, Math.max(n + off, 2000))
      const rows = this.db
        .prepare(`SELECT * FROM usage_logs ${cond} ORDER BY created_at DESC, id DESC LIMIT ?`)
        .all(...params, scan)
        .map(fromRow)
        .map(enrichLogRow)
        .filter((row) => row.error_class === error_class)
      return { items: rows.slice(off, off + n), total: rows.length }
    }
    const total = this.db.prepare(`SELECT COUNT(*) c FROM usage_logs ${cond}`).get(...params).c
    const items = this.db
      .prepare(`SELECT * FROM usage_logs ${cond} ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?`)
      .all(...params, n, off)
      .map(fromRow)
      .map(enrichLogRow)
    return { items, total }
  }

  /**
   * Aggregate stats bucketed by day or hour (dashboard/usage charts).
   * @returns {Array<{bucket, requests, errors, input_tokens, output_tokens, avg_duration_ms}>}
   */
  _aggregateQueryParts({ since = null, until = null, bucket = 'day', owner_user_id = null } = {}) {
    const fmt = bucket === 'hour' ? '%Y-%m-%dT%H:00' : '%Y-%m-%d'
    const { cond, params } = timeCond(since, until)
    const own = ownerPred(owner_user_id)
    let where = cond
    const allParams = [...params]
    if (own.sql) {
      where = where ? `${where} AND ${own.sql}` : `WHERE ${own.sql}`
      allParams.push(...own.params)
    }
    const isPg = this.db?.engine === 'postgres'
    const avgDurationSql = isPg
      ? 'TRUNC(AVG(duration_ms))::bigint AS avg_duration_ms'
      : 'CAST(AVG(duration_ms) AS INTEGER) AS avg_duration_ms'
    const avgFirstTokenSql = isPg
      ? 'TRUNC(AVG(first_token_ms))::bigint AS avg_first_token_ms'
      : 'CAST(AVG(first_token_ms) AS INTEGER) AS avg_first_token_ms'
    const sql = `
      SELECT strftime('${fmt}', created_at) AS bucket,
             COUNT(*) AS requests,
             SUM(CASE WHEN ${ERROR_PRED} THEN 1 ELSE 0 END) AS errors,
             COALESCE(SUM(input_tokens), 0) AS input_tokens,
             COALESCE(SUM(output_tokens), 0) AS output_tokens,
             COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
             COALESCE(SUM(cache_creation_tokens), 0) AS cache_creation_tokens,
             COALESCE(SUM(${PROMPT_TOKENS_SQL}), 0) AS prompt_tokens,
             COALESCE(SUM(total_cost), 0) AS total_cost,
             ${avgDurationSql},
             ${avgFirstTokenSql}
      FROM usage_logs ${where}
      GROUP BY bucket ORDER BY bucket
    `
    return { sql, params: allParams }
  }

  aggregate(opts = {}) {
    const { sql, params } = this._aggregateQueryParts(opts)
    return this.db.prepare(sql).all(...params)
  }

  async aggregateAsync(opts = {}, { pgPool = null } = {}) {
    const { sql, params } = this._aggregateQueryParts(opts)
    let rows
    if (this.db?.engine === 'postgres' && pgPool && typeof pgPool.query === 'function') {
      const translated = translateSqliteToPg(sql)
      const res = await pgPool.query(translated.sql, sanitizePgParams(params))
      rows = res?.rows || []
    } else {
      rows = await this._readRowsAsync(sql, params)
    }
    return (rows || []).map((r) => ({
      bucket: r.bucket,
      requests: Number(r.requests || 0),
      errors: Number(r.errors || 0),
      input_tokens: Number(r.input_tokens || 0),
      output_tokens: Number(r.output_tokens || 0),
      cache_read_tokens: Number(r.cache_read_tokens || 0),
      cache_creation_tokens: Number(r.cache_creation_tokens || 0),
      prompt_tokens: Number(r.prompt_tokens || 0),
      total_cost: Number(r.total_cost || 0),
      avg_duration_ms: r.avg_duration_ms == null ? null : Math.trunc(Number(r.avg_duration_ms)),
      avg_first_token_ms: r.avg_first_token_ms == null ? null : Math.trunc(Number(r.avg_first_token_ms)),
    }))
  }

  /** Grand totals (dashboard db_totals). */
  totals() {
    const row = this.db
      .prepare(`
      SELECT COUNT(*) AS requests,
             SUM(CASE WHEN ${ERROR_PRED} THEN 1 ELSE 0 END) AS errors,
             COALESCE(SUM(input_tokens), 0) AS input_tokens,
             COALESCE(SUM(output_tokens), 0) AS output_tokens,
             COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
             COALESCE(SUM(cache_creation_tokens), 0) AS cache_creation_tokens,
             COALESCE(SUM(${PROMPT_TOKENS_SQL}), 0) AS prompt_tokens,
             COALESCE(SUM(input_cost), 0) AS input_cost,
             COALESCE(SUM(output_cost), 0) AS output_cost,
             COALESCE(SUM(cache_read_cost), 0) AS cache_read_cost,
             COALESCE(SUM(cache_creation_cost), 0) AS cache_creation_cost,
             COALESCE(SUM(total_cost), 0) AS total_cost
      FROM usage_logs
    `)
      .get()
    return { ...row, ...cacheHitStats(row) }
  }

  _usageForPrice(row) {
    let advisor_usage = null
    if (row.advisor_usage) {
      try {
        const parsed = typeof row.advisor_usage === 'string' ? JSON.parse(row.advisor_usage) : row.advisor_usage
        if (Array.isArray(parsed) && parsed.length) advisor_usage = parsed
      } catch {}
    }
    return {
      input_tokens: row.input_tokens,
      output_tokens: row.output_tokens,
      cache_read_tokens: row.cache_read_tokens,
      cache_creation_tokens: row.cache_creation_tokens,
      cache_creation_5m_tokens: row.cache_creation_5m_tokens,
      cache_creation_1h_tokens: row.cache_creation_1h_tokens,
      web_search_requests: row.web_search_requests,
      service_tier: row.service_tier,
      speed: row.speed,
      ...(advisor_usage ? { advisor_usage } : {}),
    }
  }

  /** Stored image generation usage for re-pricing; Images endpoint rows bill it alone. */
  _imageForPrice(row) {
    const only = row.protocol === 'openai.images'
    if (!row.image_usage && !only) return null
    let usage = null
    try {
      usage = row.image_usage ? JSON.parse(row.image_usage) : null
    } catch {}
    return { usage, model: row.image_model, only }
  }

  _computeRepriceBatch(rows, { writeActualCost = false } = {}) {
    let changed = 0
    let still_unpriced = 0
    let delta_usd = 0
    const updates = []
    for (const r of rows) {
      const model = r.upstream_model || r.model || r.requested_model
      const priced = costColumnsFromUsage(
        this._usageForPrice(r),
        model,
        this._imageForPrice(r),
        Date.parse(r.created_at),
        { via: r.via || null },
      )
      const nextPricingModel = priced.pricing_model ?? UNPRICED_MODEL
      const nextLongContext = priced.long_context == null ? null : priced.long_context ? 1 : 0
      const same =
        (r.input_cost ?? null) === (priced.input_cost ?? null) &&
        (r.output_cost ?? null) === (priced.output_cost ?? null) &&
        (r.cache_read_cost ?? null) === (priced.cache_read_cost ?? null) &&
        (r.cache_creation_cost ?? null) === (priced.cache_creation_cost ?? null) &&
        (r.web_search_cost ?? null) === (priced.web_search_cost ?? null) &&
        (r.image_cost ?? null) === (priced.image_cost ?? null) &&
        (r.advisor_cost ?? null) === (priced.advisor_cost ?? null) &&
        (r.total_cost ?? null) === (priced.total_cost ?? null) &&
        (r.pricing_model ?? null) === (priced.pricing_model ?? null) &&
        (r.price_source ?? null) === (priced.price_source ?? null) &&
        (r.price_version ?? null) === (priced.price_version ?? null) &&
        (r.long_context ?? null) === (priced.long_context ?? null)
      if (priced.pricing_model === UNPRICED_MODEL || priced.total_cost == null) still_unpriced += 1
      if (!same) {
        changed += 1
        delta_usd +=
          (Number(priced.total_cost) || 0) - (Number.isFinite(Number(r.total_cost)) ? Number(r.total_cost) : 0)
      }
      const needsWrite = writeActualCost || !same || (r.pricing_model ?? null) !== nextPricingModel
      if (!needsWrite) continue
      const parsedRate = r.rate_multiplier == null ? 1 : Number(r.rate_multiplier)
      const rate = Number.isFinite(parsedRate) ? parsedRate : 1
      const actual = writeActualCost ? (priced.total_cost == null ? null : priced.total_cost * rate) : undefined
      updates.push({
        id: String(r.id),
        input_cost: priced.input_cost ?? null,
        output_cost: priced.output_cost ?? null,
        cache_read_cost: priced.cache_read_cost ?? null,
        cache_creation_cost: priced.cache_creation_cost ?? null,
        web_search_cost: priced.web_search_cost ?? null,
        image_cost: priced.image_cost ?? null,
        advisor_cost: priced.advisor_cost ?? null,
        total_cost: priced.total_cost ?? null,
        actual_cost: actual,
        pricing_model: nextPricingModel,
        price_source: priced.price_source ?? null,
        price_version: priced.price_version ?? null,
        long_context: nextLongContext,
      })
    }
    return { rows: rows.length, changed, still_unpriced, delta_usd, updates }
  }

  _repriceRows(rows, { writeActualCost = false } = {}) {
    if (!rows.length) return { rows: 0, changed: 0, still_unpriced: 0, delta_usd: 0 }
    const batch = this._computeRepriceBatch(rows, { writeActualCost })
    if (!batch.updates.length) {
      return {
        rows: batch.rows,
        changed: batch.changed,
        still_unpriced: batch.still_unpriced,
        delta_usd: batch.delta_usd,
      }
    }
    const upd = writeActualCost
      ? this.db.prepare(`
      UPDATE usage_logs
         SET input_cost = ?, output_cost = ?, cache_read_cost = ?,
             cache_creation_cost = ?, web_search_cost = ?, image_cost = ?, advisor_cost = ?, total_cost = ?,
             actual_cost = ?, pricing_model = ?, price_source = ?, price_version = ?,
             long_context = ?
       WHERE id = ?
    `)
      : this.db.prepare(`
      UPDATE usage_logs
         SET input_cost = ?, output_cost = ?, cache_read_cost = ?,
             cache_creation_cost = ?, web_search_cost = ?, image_cost = ?, advisor_cost = ?, total_cost = ?,
             pricing_model = ?, price_source = ?, price_version = ?, long_context = ?
       WHERE id = ?
    `)
    this.db.exec('BEGIN')
    try {
      for (const u of batch.updates) {
        if (writeActualCost) {
          upd.run(
            u.input_cost,
            u.output_cost,
            u.cache_read_cost,
            u.cache_creation_cost,
            u.web_search_cost,
            u.image_cost,
            u.advisor_cost,
            u.total_cost,
            u.actual_cost,
            u.pricing_model,
            u.price_source,
            u.price_version,
            u.long_context,
            u.id,
          )
        } else {
          upd.run(
            u.input_cost,
            u.output_cost,
            u.cache_read_cost,
            u.cache_creation_cost,
            u.web_search_cost,
            u.image_cost,
            u.advisor_cost,
            u.total_cost,
            u.pricing_model,
            u.price_source,
            u.price_version,
            u.long_context,
            u.id,
          )
        }
      }
      this.db.exec('COMMIT')
    } catch (e) {
      try {
        this.db.exec('ROLLBACK')
      } catch {}
      throw e
    }
    return {
      rows: batch.rows,
      changed: batch.changed,
      still_unpriced: batch.still_unpriced,
      delta_usd: batch.delta_usd,
    }
  }

  async _applyPgRepriceUpdatesAsync(pool, updates, { writeActualCost = false, onlyNullPricing = false } = {}) {
    if (!updates.length) return 0
    // Sort by primary key `id` to keep lock acquisition order deterministic and prevent PG 40P01 deadlocks.
    updates.sort((a, b) => (a.id < b.id ? -1 : a.id > b.id ? 1 : 0))
    const ids = []
    const inputCosts = []
    const outputCosts = []
    const cacheReadCosts = []
    const cacheCreationCosts = []
    const webSearchCosts = []
    const imageCosts = []
    const advisorCosts = []
    const totalCosts = []
    const actualCosts = []
    const pricingModels = []
    const priceSources = []
    const priceVersions = []
    const longContexts = []
    for (const u of updates) {
      ids.push(u.id)
      inputCosts.push(u.input_cost)
      outputCosts.push(u.output_cost)
      cacheReadCosts.push(u.cache_read_cost)
      cacheCreationCosts.push(u.cache_creation_cost)
      webSearchCosts.push(u.web_search_cost)
      imageCosts.push(u.image_cost)
      advisorCosts.push(u.advisor_cost)
      totalCosts.push(u.total_cost)
      if (writeActualCost) actualCosts.push(u.actual_cost ?? null)
      pricingModels.push(u.pricing_model)
      priceSources.push(u.price_source)
      priceVersions.push(u.price_version)
      longContexts.push(u.long_context)
    }
    const whereExtra = onlyNullPricing ? ' AND u.pricing_model IS NULL' : ''
    if (writeActualCost) {
      const res = await pool.query(
        `
          UPDATE usage_logs AS u
             SET input_cost = v.input_cost,
                 output_cost = v.output_cost,
                 cache_read_cost = v.cache_read_cost,
                 cache_creation_cost = v.cache_creation_cost,
                 web_search_cost = v.web_search_cost,
                 image_cost = v.image_cost,
                 advisor_cost = v.advisor_cost,
                 total_cost = v.total_cost,
                 actual_cost = v.actual_cost,
                 pricing_model = v.pricing_model,
                 price_source = v.price_source,
                 price_version = v.price_version,
                 long_context = v.long_context
            FROM UNNEST(
              $1::text[],
              $2::double precision[],
              $3::double precision[],
              $4::double precision[],
              $5::double precision[],
              $6::double precision[],
              $7::double precision[],
              $8::double precision[],
              $9::double precision[],
              $10::double precision[],
              $11::text[],
              $12::text[],
              $13::text[],
              $14::integer[]
            ) AS v(
              id,
              input_cost,
              output_cost,
              cache_read_cost,
              cache_creation_cost,
              web_search_cost,
              image_cost,
              advisor_cost,
              total_cost,
              actual_cost,
              pricing_model,
              price_source,
              price_version,
              long_context
            )
           WHERE u.id = v.id${whereExtra}
        `,
        [
          ids,
          inputCosts,
          outputCosts,
          cacheReadCosts,
          cacheCreationCosts,
          webSearchCosts,
          imageCosts,
          advisorCosts,
          totalCosts,
          actualCosts,
          pricingModels,
          priceSources,
          priceVersions,
          longContexts,
        ],
      )
      return Number(res?.rowCount || 0)
    }
    const res = await pool.query(
      `
          UPDATE usage_logs AS u
             SET input_cost = v.input_cost,
                 output_cost = v.output_cost,
                 cache_read_cost = v.cache_read_cost,
                 cache_creation_cost = v.cache_creation_cost,
                 web_search_cost = v.web_search_cost,
                 image_cost = v.image_cost,
                 advisor_cost = v.advisor_cost,
                 total_cost = v.total_cost,
                 pricing_model = v.pricing_model,
                 price_source = v.price_source,
                 price_version = v.price_version,
                 long_context = v.long_context
            FROM UNNEST(
              $1::text[],
              $2::double precision[],
              $3::double precision[],
              $4::double precision[],
              $5::double precision[],
              $6::double precision[],
              $7::double precision[],
              $8::double precision[],
              $9::double precision[],
              $10::text[],
              $11::text[],
              $12::text[],
              $13::integer[]
            ) AS v(
              id,
              input_cost,
              output_cost,
              cache_read_cost,
              cache_creation_cost,
              web_search_cost,
              image_cost,
              advisor_cost,
              total_cost,
              pricing_model,
              price_source,
              price_version,
              long_context
            )
           WHERE u.id = v.id${whereExtra}
        `,
      [
        ids,
        inputCosts,
        outputCosts,
        cacheReadCosts,
        cacheCreationCosts,
        webSearchCosts,
        imageCosts,
        advisorCosts,
        totalCosts,
        pricingModels,
        priceSources,
        priceVersions,
        longContexts,
      ],
    )
    return Number(res?.rowCount || 0)
  }

  /**
   * Non-blocking singleflight cost backfill for `pricing_model IS NULL` rows on PostgreSQL.
   * Uses native async `pgPool` + id-sorted `UNNEST` batch `UPDATE` (zero `Atomics.wait`),
   * rewinds the dashboard aggregation watermark when rows change, and invalidates billing cache.
   */
  backfillMissingCostsAsync({ limit = 4000, pgPool = null, awaitAggregation = false, invalidateCache = false } = {}) {
    if (this._billingBackfillInflight) return this._billingBackfillInflight
    const promise = (async () => {
      const isPg = this.db?.engine === 'postgres'
      const pool = pgPool || (isPg ? this._resolvePgPool() : null)
      if (!isPg || !pool || typeof pool.query !== 'function') {
        return this.backfillMissingCosts({ limit })
      }
      const cap = Math.max(1, Math.min(20000, Number(limit) || 4000))
      const res = await pool.query(
        `
        SELECT id, created_at, model, upstream_model, requested_model,
               input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
               cache_creation_5m_tokens, cache_creation_1h_tokens, web_search_requests,
               rate_multiplier, service_tier, speed, protocol, via, image_model, image_usage,
               advisor_usage, input_cost, output_cost, cache_read_cost, cache_creation_cost,
               web_search_cost, image_cost, advisor_cost, total_cost, pricing_model,
               price_source, price_version, long_context
        FROM usage_logs
        WHERE pricing_model IS NULL
        LIMIT $1
        `,
        [cap],
      )
      const rows = res?.rows || []
      if (!rows.length) return 0
      const batch = this._computeRepriceBatch(rows, { writeActualCost: true })
      if (batch.updates.length) {
        const updatedIds = new Set(batch.updates.map((u) => u.id))
        let minCreatedMs = Infinity
        let hasInvalidTs = false
        for (const r of rows) {
          if (!updatedIds.has(String(r.id))) continue
          const ms = Date.parse(String(r.created_at || ''))
          if (!Number.isFinite(ms)) {
            hasInvalidTs = true
            break
          }
          if (ms < minCreatedMs) minCreatedMs = ms
        }
        const affected = await this._applyPgRepriceUpdatesAsync(pool, batch.updates, {
          writeActualCost: true,
          onlyNullPricing: true,
        })
        if (affected > 0) {
          const rewindIso = hasInvalidTs || !Number.isFinite(minCreatedMs) ? null : new Date(minCreatedMs).toISOString()
          await resetWatermarkBefore(pool, rewindIso).catch(() => {})
          markDashboardUsageDirty()
          if (invalidateCache) this.invalidateBillingCache()
          if (awaitAggregation) {
            await runDashboardAggregation(pool).catch(() => {})
          }
        }
      }
      return batch.rows
    })().finally(() => {
      if (this._billingBackfillInflight === promise) {
        this._billingBackfillInflight = null
      }
    })
    this._billingBackfillInflight = promise
    return promise
  }

  _scheduleBillingBackfillAsync(cacheNow = Date.now()) {
    if (cacheNow - this._billingBackfillAt < BILLING_BACKFILL_INTERVAL_MS) return null
    if (this._billingBackfillInflight) return this._billingBackfillInflight
    if (this.db?.engine !== 'postgres') return null
    const pool = this._resolvePgPool()
    if (!pool || typeof pool.query !== 'function') return null
    this._billingBackfillAt = cacheNow
    const task = this.backfillMissingCostsAsync({ pgPool: pool }).catch(() => 0)
    return task
  }

  /**
   * Fill official cost on rows that predate the billing columns, re-pricing with the
   * stored service_tier / speed. Rows the pricer cannot price are marked 'unpriced'
   * (cost stays NULL) so they are never guessed at standard rates. Idempotent.
   * Only `pricing_model IS NULL` rows; those set actual_cost = total_cost × rate_multiplier.
   */
  backfillMissingCosts({ limit = 4000 } = {}) {
    const rows = this.db
      .prepare(`
      SELECT id, created_at, model, upstream_model, requested_model,
             input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
             cache_creation_5m_tokens, cache_creation_1h_tokens, web_search_requests,
             rate_multiplier, service_tier, speed, protocol, via, image_model, image_usage,
             advisor_usage, input_cost, output_cost, cache_read_cost, cache_creation_cost,
             web_search_cost, image_cost, advisor_cost, total_cost, pricing_model,
             price_source, price_version, long_context
      FROM usage_logs
      WHERE pricing_model IS NULL
      LIMIT ?
    `)
      .all(Math.max(1, Math.min(20000, Number(limit) || 4000)))
    return this._repriceRows(rows, { writeActualCost: true }).rows
  }

  /** Rewrite cost columns in [since, until]; never actual_cost / rate_multiplier. */
  repriceRange({ since, until } = {}) {
    const { cond, params } = timeCond(since, until)
    const isPg = this.db?.engine === 'postgres'
    if (isPg) {
      const where = cond ? `${cond} AND id > ?` : 'WHERE id > ?'
      const page = this.db.prepare(`
        SELECT id, created_at, model, upstream_model, requested_model,
               input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
               cache_creation_5m_tokens, cache_creation_1h_tokens, web_search_requests,
               rate_multiplier, service_tier, speed, protocol, via, image_model, image_usage,
               advisor_usage, input_cost, output_cost, cache_read_cost, cache_creation_cost,
               web_search_cost, image_cost, advisor_cost, total_cost, pricing_model,
               price_source, price_version, long_context
        FROM usage_logs ${where}
        ORDER BY id
        LIMIT 2000
      `)
      const out = { rows: 0, changed: 0, still_unpriced: 0, delta_usd: 0 }
      let after = ''
      for (;;) {
        const rows = page.all(...params, after)
        if (!rows.length) break
        const part = this._repriceRows(rows, { writeActualCost: false })
        out.rows += part.rows
        out.changed += part.changed
        out.still_unpriced += part.still_unpriced
        out.delta_usd += part.delta_usd
        after = String(rows.at(-1).id)
      }
      out.delta_usd = Math.round(out.delta_usd * 1e8) / 1e8
      if (out.changed > 0 || out.rows > 0) {
        this.invalidateBillingCache()
        const pgPool = getPgPool()
        if (pgPool && isDbOpen() && this.db === getDb()) {
          const sinceIso = since ? new Date(since).toISOString() : null
          void resetWatermarkBefore(pgPool, sinceIso)
            .then(() => runDashboardAggregation(pgPool))
            .catch(() => {})
        }
      }
      return out
    }
    const where = cond ? `${cond} AND rowid > ?` : 'WHERE rowid > ?'
    // Keyset pages keep a month-long range from loading every row at once.
    const page = this.db.prepare(`
      SELECT rowid AS _rowid, id, created_at, model, upstream_model, requested_model,
             input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
             cache_creation_5m_tokens, cache_creation_1h_tokens, web_search_requests,
             rate_multiplier, service_tier, speed, protocol, via, image_model, image_usage,
             advisor_usage, input_cost, output_cost, cache_read_cost, cache_creation_cost,
             web_search_cost, image_cost, advisor_cost, total_cost, pricing_model,
             price_source, price_version, long_context
      FROM usage_logs ${where}
      ORDER BY rowid
      LIMIT 2000
    `)
    const out = { rows: 0, changed: 0, still_unpriced: 0, delta_usd: 0 }
    let after = 0
    for (;;) {
      const rows = page.all(...params, after)
      if (!rows.length) break
      const part = this._repriceRows(rows, { writeActualCost: false })
      out.rows += part.rows
      out.changed += part.changed
      out.still_unpriced += part.still_unpriced
      out.delta_usd += part.delta_usd
      after = rows.at(-1)._rowid
    }
    out.delta_usd = Math.round(out.delta_usd * 1e8) / 1e8
    if (out.changed > 0 || out.rows > 0) this.invalidateBillingCache()
    return out
  }

  /**
   * Async non-blocking range reprice for PG using `(created_at, id)` composite
   * keyset pagination (matching `idx_usage_logs_created_id`) and id-sorted
   * `UNNEST` batch `UPDATE`, then rewinding the dashboard aggregation watermark
   * and triggering background re-aggregation so pre-aggregated stats stay fresh.
   */
  async repriceRangeAsync({ since, until, pgPool = null, awaitAggregation = false } = {}) {
    const isPg = this.db?.engine === 'postgres'
    const pool = pgPool || (isPg && isDbOpen() && this.db === getDb() ? getPgPool() : null)
    if (!isPg || !pool || typeof pool.query !== 'function') {
      return this.repriceRange({ since, until })
    }
    const sinceIso = since ? new Date(since).toISOString() : null
    const untilIso = until ? new Date(until).toISOString() : null
    const PAGE_SIZE = 2000
    const out = { rows: 0, changed: 0, still_unpriced: 0, delta_usd: 0 }
    let cursorCreatedAt = null
    let cursorId = null

    for (;;) {
      const clauses = []
      const params = []
      if (sinceIso) {
        params.push(sinceIso)
        clauses.push(`created_at >= $${params.length}`)
      }
      if (untilIso) {
        params.push(untilIso)
        clauses.push(`created_at <= $${params.length}`)
      }
      if (cursorCreatedAt !== null && cursorId !== null) {
        params.push(cursorCreatedAt, cursorId)
        clauses.push(`(created_at, id) < ($${params.length - 1}, $${params.length})`)
      }
      params.push(PAGE_SIZE)
      const whereSql = clauses.length ? `WHERE ${clauses.join(' AND ')}` : ''
      const res = await pool.query(
        `
        SELECT id, created_at, model, upstream_model, requested_model,
               input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
               cache_creation_5m_tokens, cache_creation_1h_tokens, web_search_requests,
               rate_multiplier, service_tier, speed, protocol, via, image_model, image_usage,
               advisor_usage, input_cost, output_cost, cache_read_cost, cache_creation_cost,
               web_search_cost, image_cost, advisor_cost, total_cost, pricing_model,
               price_source, price_version, long_context
        FROM usage_logs
        ${whereSql}
        ORDER BY created_at DESC, id DESC
        LIMIT $${params.length}
      `,
        params,
      )
      const rows = res.rows || []
      if (!rows.length) break

      const part = this._computeRepriceBatch(rows, { writeActualCost: false })
      if (part.updates.length) {
        await this._applyPgRepriceUpdatesAsync(pool, part.updates, { writeActualCost: false })
      }

      out.rows += part.rows
      out.changed += part.changed
      out.still_unpriced += part.still_unpriced
      out.delta_usd += part.delta_usd

      if (rows.length < PAGE_SIZE) break
      const last = rows.at(-1)
      cursorCreatedAt = String(last.created_at)
      cursorId = String(last.id)
    }

    out.delta_usd = Math.round(out.delta_usd * 1e8) / 1e8
    if (out.changed > 0 || out.rows > 0) {
      await resetWatermarkBefore(pool, sinceIso).catch(() => {})
      this.invalidateBillingCache()
      if (awaitAggregation) {
        await runDashboardAggregation(pool).catch(() => {})
      } else {
        void runDashboardAggregation(pool).catch(() => {})
      }
    }
    return out
  }

  unpricedModels({ since } = {}) {
    const where = [`pricing_model = '${UNPRICED_MODEL}'`]
    const params = []
    if (since) {
      where.push('created_at >= ?')
      params.push(new Date(since).toISOString())
    }
    return this.db
      .prepare(`
      SELECT COALESCE(NULLIF(upstream_model, ''), NULLIF(model, ''), NULLIF(requested_model, ''), '') AS model,
             COUNT(*) AS requests,
             MAX(created_at) AS last_seen
      FROM usage_logs
      WHERE ${where.join(' AND ')}
      GROUP BY 1
      ORDER BY requests DESC, last_seen DESC
    `)
      .all(...params)
      .map((r) => ({
        model: r.model,
        requests: Number(r.requests || 0),
        last_seen: r.last_seen || null,
      }))
  }

  _costSelectSql(cond) {
    return `
      SELECT
        COUNT(*) AS requests,
        COALESCE(SUM(input_tokens), 0) AS input_tokens,
        COALESCE(SUM(output_tokens), 0) AS output_tokens,
        COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
        COALESCE(SUM(cache_creation_tokens), 0) AS cache_creation_tokens,
        COALESCE(SUM(${PROMPT_TOKENS_SQL}), 0) AS prompt_tokens,
        COALESCE(SUM(input_cost), 0) AS input_cost,
        COALESCE(SUM(output_cost), 0) AS output_cost,
        COALESCE(SUM(cache_read_cost), 0) AS cache_read_cost,
        COALESCE(SUM(cache_creation_cost), 0) AS cache_creation_cost,
        COALESCE(SUM(total_cost), 0) AS total_cost,
        COALESCE(SUM(CASE WHEN pricing_model = '${UNPRICED_MODEL}' AND (${TOTAL_TOKENS_SQL}) > 0 THEN 1 ELSE 0 END), 0) AS unpriced
      FROM usage_logs ${cond}
    `
  }

  _formatCostSelectRow(row) {
    const out = {
      requests: Number(row?.requests || 0),
      input_tokens: Number(row?.input_tokens || 0),
      output_tokens: Number(row?.output_tokens || 0),
      cache_read_tokens: Number(row?.cache_read_tokens || 0),
      cache_creation_tokens: Number(row?.cache_creation_tokens || 0),
      prompt_tokens: Number(row?.prompt_tokens || 0),
      input_cost: Number(row?.input_cost || 0),
      output_cost: Number(row?.output_cost || 0),
      cache_read_cost: Number(row?.cache_read_cost || 0),
      cache_creation_cost: Number(row?.cache_creation_cost || 0),
      total_cost: Number(row?.total_cost || 0),
      unpriced: Number(row?.unpriced || 0),
    }
    return { ...out, ...cacheHitStats(out) }
  }

  _costSelect(cond, params) {
    const row = this.db.prepare(this._costSelectSql(cond)).get(...params)
    return this._formatCostSelectRow(row)
  }

  /** Official cost of one slot / credential over a fixed span (a closed quota window). */
  costBetween({ since, until, vmId = null, accountId = null } = {}) {
    const { cond, params } = filterCond({ since, until, vmId, accountId })
    return this._costSelect(cond, params)
  }

  _costByAccountSql({ cond, withLifetime = false }) {
    const vmIdExpr = canonicalUsageVmIdSql('vm_id', 'via')
    return `
      SELECT
        COALESCE(NULLIF(final_account_id, ''), NULLIF(account_id, ''), vm_id, '—') AS account_id,
        ${vmIdExpr} AS vm_id,
        ${withLifetime ? `${LIFETIME_ACCOUNT_SQL} AS lifetime_account_id,` : ''}
        COUNT(*) AS requests,
        SUM(CASE WHEN ${SLA_SUCCESS_PRED} THEN 1 ELSE 0 END) AS success,
        SUM(CASE WHEN ${SLA_ERROR_PRED} THEN 1 ELSE 0 END) AS errors,
        COALESCE(SUM(input_tokens), 0) AS input_tokens,
        COALESCE(SUM(output_tokens), 0) AS output_tokens,
        COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
        COALESCE(SUM(cache_creation_tokens), 0) AS cache_creation_tokens,
        COALESCE(SUM(${PROMPT_TOKENS_SQL}), 0) AS prompt_tokens,
        COALESCE(SUM(input_cost), 0) AS input_cost,
        COALESCE(SUM(output_cost), 0) AS output_cost,
        COALESCE(SUM(cache_read_cost), 0) AS cache_read_cost,
        COALESCE(SUM(cache_creation_cost), 0) AS cache_creation_cost,
        COALESCE(SUM(total_cost), 0) AS total_cost,
        COALESCE(SUM(CASE WHEN pricing_model = '${UNPRICED_MODEL}' AND (${TOTAL_TOKENS_SQL}) > 0 THEN 1 ELSE 0 END), 0) AS unpriced
      FROM usage_logs ${cond}
      GROUP BY 1, 2${withLifetime ? ', 3' : ''}
      ORDER BY total_cost DESC
    `
  }

  _formatCostByAccountRows(rows, { withLifetime = false } = {}) {
    return (rows || []).map((r) => ({
      account_id: r.account_id,
      vm_id: r.vm_id || null,
      ...(withLifetime ? { lifetime_account_id: r.lifetime_account_id } : {}),
      requests: Number(r.requests || 0),
      success: Number(r.success || 0),
      errors: Number(r.errors || 0),
      input_tokens: Number(r.input_tokens || 0),
      output_tokens: Number(r.output_tokens || 0),
      cache_read_tokens: Number(r.cache_read_tokens || 0),
      cache_creation_tokens: Number(r.cache_creation_tokens || 0),
      prompt_tokens: Number(r.prompt_tokens || 0),
      input_cost: Number(r.input_cost || 0),
      output_cost: Number(r.output_cost || 0),
      cache_read_cost: Number(r.cache_read_cost || 0),
      cache_creation_cost: Number(r.cache_creation_cost || 0),
      total_cost: Number(r.total_cost || 0),
      unpriced: Number(r.unpriced || 0),
    }))
  }

  costByAccount({ since = null, until = null, withLifetime = false } = {}) {
    const { cond, params } = timeCond(since, until)
    const rows = this.db.prepare(this._costByAccountSql({ cond, withLifetime })).all(...params)
    return this._formatCostByAccountRows(rows, { withLifetime })
  }

  /**
   * Official cost grouped by upstream model and billing band for one credential / slot.
   * service_tier is folded to fast / flex / other-raw (standard aliases → NULL);
   * speed is 'fast' or NULL. unpriced_requests counts rows left without an estimate.
   */
  costByModel({ vmId = null, accountId = null, since = null, until = null } = {}) {
    const { cond, params } = filterCond({ since, until, vmId, accountId })
    const rows = this.db
      .prepare(`
      SELECT COALESCE(NULLIF(upstream_model, ''), NULLIF(model, ''), NULLIF(requested_model, ''), '—') AS model,
             CASE
               WHEN service_tier IS NULL OR service_tier IN ('', 'default', 'auto', 'standard') THEN NULL
               WHEN service_tier IN ('priority', 'fast') THEN 'fast'
               ELSE service_tier
             END AS service_tier,
             CASE WHEN speed = 'fast' THEN 'fast' ELSE NULL END AS speed,
             COALESCE(long_context, 0) AS long_context,
             COUNT(*) AS requests,
             SUM(CASE WHEN pricing_model = '${UNPRICED_MODEL}' THEN 1 ELSE 0 END) AS unpriced_requests,
             COALESCE(SUM(input_tokens), 0) AS input_tokens,
             COALESCE(SUM(output_tokens), 0) AS output_tokens,
             COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
             COALESCE(SUM(cache_creation_tokens), 0) AS cache_creation_tokens,
             COALESCE(SUM(${PROMPT_TOKENS_SQL}), 0) AS prompt_tokens,
             COALESCE(SUM(input_cost), 0) AS input_cost,
             COALESCE(SUM(output_cost), 0) AS output_cost,
             COALESCE(SUM(cache_read_cost), 0) AS cache_read_cost,
             COALESCE(SUM(cache_creation_cost), 0) AS cache_creation_cost,
             COALESCE(SUM(total_cost), 0) AS total_cost
      FROM usage_logs ${cond}
      GROUP BY 1, 2, 3, 4
      ORDER BY total_cost DESC, requests DESC
      LIMIT 24
    `)
      .all(...params)
    return rows.map((r) => ({
      model: r.model,
      service_tier: r.service_tier || null,
      speed: r.speed || null,
      long_context: Number(r.long_context || 0),
      requests: Number(r.requests || 0),
      unpriced_requests: Number(r.unpriced_requests || 0),
      input_tokens: Number(r.input_tokens || 0),
      output_tokens: Number(r.output_tokens || 0),
      cache_read_tokens: Number(r.cache_read_tokens || 0),
      cache_creation_tokens: Number(r.cache_creation_tokens || 0),
      prompt_tokens: Number(r.prompt_tokens || 0),
      input_cost: Number(r.input_cost || 0),
      output_cost: Number(r.output_cost || 0),
      cache_read_cost: Number(r.cache_read_cost || 0),
      cache_creation_cost: Number(r.cache_creation_cost || 0),
      total_cost: Number(r.total_cost || 0),
    }))
  }

  /**
   * Per-slot usage over the last `days` Shanghai calendar days (stats dialog).
   * Buckets are Shanghai days so the last bucket lines up with billingStats().today.
   * `models` / `endpoints` are ranked by request count and capped; `endpoints`
   * is the inbound request path (usage_logs keeps no separate upstream endpoint).
   */
  vmUsageStats({ vmId, days = 30 } = {}) {
    return this._usageWindow({
      vmId,
      days,
      rankExpr: "COALESCE(NULLIF(path, ''), '—')",
      rankKey: 'endpoints',
      rankLimit: 8,
    })
  }

  /** Same window as vmUsageStats, isolated to one managed key. Third rank is the VM. */
  keyUsageStats({ apiKeyId, days = 30 } = {}) {
    return this._usageWindow({
      apiKeyId,
      days,
      rankExpr: "COALESCE(NULLIF(vm_id, ''), '—')",
      rankKey: 'vms',
      rankLimit: 12,
    })
  }

  /**
   * One managed key's totals for nested periods ending now (GET /v1/me/usage),
   * read in one scan from the earliest `since`. `cost` is actual_cost, the
   * group-rated spend the key quota counts. Only client-facing columns.
   */
  keyUsagePeriods({ apiKeyId, periods = [] } = {}) {
    const list = periods
      .map((p) => ({ name: String(p.name), since: new Date(p.since).toISOString() }))
      .sort((a, b) => b.since.localeCompare(a.since))
    if (!apiKeyId || !list.length) return {}
    const bands = list.map((_, i) => `WHEN created_at >= ? THEN ${i}`).join(' ')
    const rows = this.db
      .prepare(`
      SELECT ${CLIENT_MODEL_SQL} AS model,
             CASE ${bands} END AS band,
             COUNT(*) AS requests,
             COALESCE(SUM(input_tokens), 0) AS input_tokens,
             COALESCE(SUM(output_tokens), 0) AS output_tokens,
             COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
             COALESCE(SUM(cache_creation_tokens), 0) AS cache_creation_tokens,
             COALESCE(SUM(actual_cost), 0) AS cost
      FROM usage_logs
      WHERE api_key_id = ? AND created_at >= ?
      GROUP BY 1, 2
    `)
      .all(...list.map((p) => p.since), apiKeyId, list[list.length - 1].since)
    const out = {}
    list.forEach((period, i) => {
      const total = { since: period.since, ...emptyKeyUsage(), models: [] }
      const byModel = new Map()
      for (const row of rows) {
        if (Number(row.band) > i) continue
        addKeyUsage(total, row)
        const name = row.model ?? null
        if (!byModel.has(name)) byModel.set(name, { model: name, ...emptyKeyUsage() })
        addKeyUsage(byModel.get(name), row)
      }
      total.models = [...byModel.values()]
        .sort((a, b) => b.cost - a.cost || b.requests - a.requests)
        .slice(0, KEY_SELF_MODELS)
      out[period.name] = total
    })
    return out
  }

  /**
   * Newest rows of one managed key, keyset on (created_at, id) like the log
   * view. `before` is { created_at, id? }; without id it is a plain time bound.
   */
  keyRecentRequests({ apiKeyId, limit = 20, before = null } = {}) {
    if (!apiKeyId) return { items: [], has_more: false, next: null }
    const n = Math.max(1, Math.min(KEY_SELF_RECENT_MAX, Math.floor(Number(limit)) || 20))
    const where = ['api_key_id = ?']
    const params = [apiKeyId]
    if (before?.created_at && before.id) {
      // the leading bound lets idx_reqlog_key seek instead of skipping newer rows
      where.push('created_at <= ?', '(created_at < ? OR (created_at = ? AND id < ?))')
      params.push(before.created_at, before.created_at, before.created_at, before.id)
    } else if (before?.created_at) {
      where.push('created_at < ?')
      params.push(before.created_at)
    }
    const rows = this.db
      .prepare(`
      SELECT id, request_id, created_at, ${CLIENT_MODEL_SQL} AS model, status, error_code,
             input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, actual_cost, duration_ms
      FROM usage_logs
      WHERE ${where.join(' AND ')}
      ORDER BY created_at DESC, id DESC
      LIMIT ?
    `)
      .all(...params, n + 1)
    const page = rows.slice(0, n)
    const last = page[page.length - 1]
    const hasMore = rows.length > n
    return { items: page, has_more: hasMore, next: hasMore ? { created_at: last.created_at, id: last.id } : null }
  }

  async keyUsagePeriodsAsync({ apiKeyId, periods = [] } = {}) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.keyUsagePeriods({ apiKeyId, periods })
    const list = periods
      .map((p) => ({ name: String(p.name), since: new Date(p.since).toISOString() }))
      .sort((a, b) => b.since.localeCompare(a.since))
    if (!apiKeyId || !list.length) return {}
    const params = []
    const bands = list
      .map((p, i) => {
        params.push(p.since)
        return `WHEN created_at >= $${params.length} THEN ${i}`
      })
      .join(' ')
    params.push(apiKeyId)
    const keyIdx = params.length
    params.push(list[list.length - 1].since)
    const earliestIdx = params.length
    const { rows } = await pgPool.query(
      `SELECT ${CLIENT_MODEL_SQL} AS model,
              CASE ${bands} END AS band,
              COUNT(*) AS requests,
              COALESCE(SUM(input_tokens), 0) AS input_tokens,
              COALESCE(SUM(output_tokens), 0) AS output_tokens,
              COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
              COALESCE(SUM(cache_creation_tokens), 0) AS cache_creation_tokens,
              COALESCE(SUM(actual_cost), 0) AS cost
       FROM usage_logs
       WHERE api_key_id = $${keyIdx} AND created_at >= $${earliestIdx}
       GROUP BY 1, 2`,
      params,
    )
    const out = {}
    list.forEach((period, i) => {
      const total = { since: period.since, ...emptyKeyUsage(), models: [] }
      const byModel = new Map()
      for (const row of rows) {
        if (Number(row.band) > i) continue
        addKeyUsage(total, row)
        const name = row.model ?? null
        if (!byModel.has(name)) byModel.set(name, { model: name, ...emptyKeyUsage() })
        addKeyUsage(byModel.get(name), row)
      }
      total.models = [...byModel.values()]
        .sort((a, b) => b.cost - a.cost || b.requests - a.requests)
        .slice(0, KEY_SELF_MODELS)
      out[period.name] = total
    })
    return out
  }

  async keyRecentRequestsAsync({ apiKeyId, limit = 20, before = null } = {}) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.keyRecentRequests({ apiKeyId, limit, before })
    if (!apiKeyId) return { items: [], has_more: false, next: null }
    const n = Math.max(1, Math.min(KEY_SELF_RECENT_MAX, Math.floor(Number(limit)) || 20))
    const params = [apiKeyId]
    const where = ['api_key_id = $1']
    if (before?.created_at && before.id) {
      params.push(before.created_at)
      const tsIdx = params.length
      params.push(before.id)
      const idIdx = params.length
      where.push(`created_at <= $${tsIdx}`, `(created_at < $${tsIdx} OR (created_at = $${tsIdx} AND id < $${idIdx}))`)
    } else if (before?.created_at) {
      params.push(before.created_at)
      where.push(`created_at < $${params.length}`)
    }
    params.push(n + 1)
    const { rows } = await pgPool.query(
      `SELECT id, request_id, created_at, ${CLIENT_MODEL_SQL} AS model, status, error_code,
              input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, actual_cost, duration_ms
       FROM usage_logs
       WHERE ${where.join(' AND ')}
       ORDER BY created_at DESC, id DESC
       LIMIT $${params.length}`,
      params,
    )
    const page = rows.slice(0, n)
    const last = page[page.length - 1]
    const hasMore = rows.length > n
    return { items: page, has_more: hasMore, next: hasMore ? { created_at: last.created_at, id: last.id } : null }
  }

  _usageWindow({ vmId = null, apiKeyId = null, days = 30, rankExpr, rankKey, rankLimit = 8 } = {}) {
    const empty = { days: 0, since: null, history: [], models: [], [rankKey]: [] }
    if (!vmId && !apiKeyId) return empty
    const span = Math.max(1, Math.min(90, Math.floor(Number(days)) || 30))
    const since = new Date(Date.parse(shanghaiDayStartIso()) - (span - 1) * 86400_000).toISOString()
    const { cond, params } = filterCond({ since, vmId, apiKeyId })
    const history = this.db
      .prepare(`
      SELECT strftime('%Y-%m-%d', created_at, '+8 hours') AS day,
             COUNT(*) AS requests,
             SUM(CASE WHEN ${SLA_ERROR_PRED} THEN 1 ELSE 0 END) AS errors,
             COALESCE(SUM(input_tokens), 0) AS input_tokens,
             COALESCE(SUM(output_tokens), 0) AS output_tokens,
             COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
             COALESCE(SUM(cache_creation_tokens), 0) AS cache_creation_tokens,
             COALESCE(SUM(${PROMPT_TOKENS_SQL}), 0) AS prompt_tokens,
             COALESCE(SUM(total_cost), 0) AS total_cost,
             COALESCE(SUM(duration_ms), 0) AS duration_ms_sum,
             SUM(CASE WHEN duration_ms IS NOT NULL THEN 1 ELSE 0 END) AS duration_n
      FROM usage_logs ${cond}
      GROUP BY day ORDER BY day
    `)
      .all(...params)
      .map((r) => ({
        day: r.day,
        requests: Number(r.requests || 0),
        errors: Number(r.errors || 0),
        input_tokens: Number(r.input_tokens || 0),
        output_tokens: Number(r.output_tokens || 0),
        cache_read_tokens: Number(r.cache_read_tokens || 0),
        cache_creation_tokens: Number(r.cache_creation_tokens || 0),
        prompt_tokens: Number(r.prompt_tokens || 0),
        total_cost: Number(r.total_cost || 0),
        duration_ms_sum: Number(r.duration_ms_sum || 0),
        duration_n: Number(r.duration_n || 0),
      }))
    const group = (expr, limit) =>
      this.db
        .prepare(`
      SELECT ${expr} AS name,
             COUNT(*) AS requests,
             COALESCE(SUM(${TOTAL_TOKENS_SQL}), 0) AS tokens,
             COALESCE(SUM(total_cost), 0) AS total_cost
      FROM usage_logs ${cond}
      GROUP BY name ORDER BY requests DESC, total_cost DESC LIMIT ${limit}
    `)
        .all(...params)
        .map((r) => ({
          name: r.name,
          requests: Number(r.requests || 0),
          tokens: Number(r.tokens || 0),
          total_cost: Number(r.total_cost || 0),
        }))
    return {
      days: span,
      since,
      history,
      models: group("COALESCE(NULLIF(upstream_model, ''), NULLIF(model, ''), NULLIF(requested_model, ''), '—')", 12),
      [rankKey]: group(rankExpr, rankLimit),
    }
  }

  _protocolEntryStatsSql() {
    // COALESCE: a bare `col = x` on NULL yields NULL, and `NOT NULL` drops the row.
    const block = `(
      COALESCE(error_code, '') = 'policy_blocked'
      OR COALESCE(via, '') IN ('hard-regex', 'jev', 'distill-detect', 'refusal-guard')
      OR COALESCE(final_state, '') IN ('policy_blocked', 'distill_blocked', 'refusal_guard', 'refusal_similar', 'refusal_device', 'refusal_session')
    )`
    const inference = `path IN ('/v1/messages', '/v1/responses', '/v1/chat/completions', '/v1/completions')`
    return `SELECT
       intercept,
       via,
       CASE WHEN ${block} AND COALESCE(intercept, '') = '' THEN error_message ELSE NULL END AS message,
       CASE WHEN ${block} THEN 1 ELSE 0 END AS blocked,
       CASE WHEN COALESCE(attempt_count, 0) > 0 THEN 1 ELSE 0 END AS hopped,
       CASE WHEN ${inference} AND NOT ${block} AND COALESCE(via, '') = 'warmup-intercept' THEN 1 ELSE 0 END AS warmup,
       COUNT(*) AS count,
       SUM(CASE WHEN ${inference}
                 AND NOT ${block}
                 AND COALESCE(attempt_count, 0) > 0
                 AND (
                   COALESCE(error_code, '') IN ('content_filter_refusal', 'refusal_guard')
                   OR COALESCE(stop_reason, '') = 'refusal'
                   OR COALESCE(final_state, '') = 'content_filter'
                 )
            THEN 1 ELSE 0 END) AS upstream_refusals
     FROM usage_logs
     WHERE created_at >= ?
       AND (${inference} OR ${block})
     GROUP BY 1, 2, 3, 4, 5, 6`
  }

  _formatProtocolEntryStats(since, rows) {
    let total = 0
    let blocked = 0
    let passed = 0
    let upstreamRefusals = 0
    const interceptRows = []
    for (const r of rows || []) {
      const count = Number(r?.count || 0)
      if (!count) continue
      const isBlocked = Number(r?.blocked) === 1
      const isWarmup = Number(r?.warmup) === 1
      total += count
      upstreamRefusals += Number(r?.upstream_refusals || 0)
      if (isBlocked) {
        blocked += count
        interceptRows.push(r)
      } else if (!isWarmup) {
        passed += count
        interceptRows.push(r)
      }
    }
    const folded = foldInterceptRows(interceptRows)
    return {
      since,
      total,
      blocked,
      passed,
      upstreamRefusals,
      blocks: folded.blocks,
      passes: folded.passes,
      routes: folded.routes,
    }
  }

  /**
   * Shanghai-day protocol gate: blocks, passes, and the words that blocked.
   * `total` is every inbound inference request (warmup answers included) plus
   * gate blocks on other paths, so each stage's share uses one denominator.
   */
  protocolEntryStats({ since = shanghaiDayStartIso() } = {}) {
    const rows = this.db.prepare(this._protocolEntryStatsSql()).all(since)
    return this._formatProtocolEntryStats(since, rows)
  }

  /**
   * Async variant of `protocolEntryStats`: prefers non-blocking `_readRowsAsync`
   * (`pgPool` on PostgreSQL or worker read pool on SQLite), falling back to the
   * synchronous `protocolEntryStats` when no async backend is active.
   */
  async protocolEntryStatsAsync(opts = {}) {
    const hasAsyncBackend =
      isDbOpen() &&
      this.db === getDb() &&
      ((this.db?.engine === 'postgres' && !!getPgPool()) || (this.db?.engine !== 'postgres' && usagePoolEnabled()))
    if (!hasAsyncBackend && this._readRowsAsync === UsageLogsRepo.prototype._readRowsAsync) {
      return this.protocolEntryStats(opts)
    }
    const { since = shanghaiDayStartIso() } = opts || {}
    const rows = await this._readRowsAsync(this._protocolEntryStatsSql(), [since])
    return this._formatProtocolEntryStats(since, rows)
  }

  /** Clear in-process billing snapshot cache and related DashboardCache namespaces. */
  invalidateBillingCache() {
    this._billingStatsCache.clear()
    this._coverageMetaGen += 1
    this._coverageMetaCache = { schemaRow: undefined, originRow: null, prunedRow: null, fetchedAt: 0 }
    getCacheRuntime()
      .dashboard.invalidateNamespaces(['billing-stats', 'panel', 'stats', 'stats-filtered', 'overview', 'logs-summary'])
      .catch(() => {})
  }

  _cacheScope() {
    if (isDbOpen() && this.db === getDb()) {
      return this.db.engine === 'postgres' ? 'pg' : this.db[DB_INSTANCE_ID] || 'sqlite'
    }
    return this.db?.[DB_INSTANCE_ID] || 'isolated'
  }

  async _readRowsAsync(sql, params = []) {
    if (this.db?.engine === 'postgres') {
      const pgPool = this._resolvePgPool()
      if (pgPool) {
        const translated = translateSqliteToPg(sql)
        if (translated.special?.kind === 'noop') return []
        if (translated.special?.kind === 'static') return translated.special.rows
        const res = await pgPool.query(translated.sql, sanitizePgParams(params))
        return res.rows
      }
    } else if (isDbOpen() && this.db === getDb() && usagePoolEnabled()) {
      try {
        return await readAll(sql, params)
      } catch {}
    }
    return this.db.prepare(sql).all(...params)
  }

  async _readRowAsync(sql, params = []) {
    const rows = await this._readRowsAsync(sql, params)
    return rows?.[0] || null
  }

  /**
   * A billing aggregate read with `jit = off` (Rust `BillingStats::compute`): the aligned rollup's
   * row estimate crosses `jit_*_above_cost`, and PostgreSQL then spends far longer LLVM-compiling
   * the plan than running it. JIT is decided after planning, so rows and sums are unchanged.
   * `SET LOCAL` needs its own client in a read-only transaction; it never leaks into the pool.
   * `sql` is PostgreSQL text with `$n` placeholders (or SQLite text when `translate` is set).
   */
  async _readHeavyRowsAsync(pgPool, sql, params = [], { translate = false } = {}) {
    let text = sql
    if (translate) {
      const translated = translateSqliteToPg(sql)
      if (translated.special?.kind === 'noop') return []
      if (translated.special?.kind === 'static') return translated.special.rows
      text = translated.sql
    }
    const values = translate ? sanitizePgParams(params) : params
    if (typeof pgPool?.connect !== 'function') return (await pgPool.query(text, values)).rows
    const client = await pgPool.connect()
    try {
      await client.query('BEGIN READ ONLY')
      await client.query('SET LOCAL jit = off')
      const res = await client.query(text, values)
      await client.query('COMMIT')
      return res.rows
    } catch (err) {
      try {
        await client.query('ROLLBACK')
      } catch {}
      throw err
    } finally {
      client.release?.()
    }
  }

  /** Official-standard totals: all-time + Shanghai calendar today + per account. */
  billingStats(opts = {}) {
    const { accountWindows = null, now = Date.now() } = opts
    const cacheable = !Object.hasOwn(opts, 'now')
    const cacheNow = Date.now()
    const key = billingStatsCacheKey(accountWindows)
    const cached = cacheable ? this._billingStatsCache.get(key) : null
    if (cached && cached.expires_at > cacheNow) return cached.value

    // Historical cost repair is maintenance, not part of rendering a panel.
    // Limit it independently so several panel endpoints cannot repeat the same
    // synchronous scan in a single refresh.
    if (cacheNow - this._billingBackfillAt >= BILLING_BACKFILL_INTERVAL_MS) {
      this._billingBackfillAt = cacheNow
      try {
        this.backfillMissingCosts()
      } catch {}
    }

    const value = this._computeBillingStats({ accountWindows, now })
    if (this._billingStatsCache.size > 32) {
      for (const [cacheKey, entry] of this._billingStatsCache) {
        if (entry.expires_at <= cacheNow) this._billingStatsCache.delete(cacheKey)
      }
    }
    // Start the TTL after the expensive synchronous aggregation completes. On
    // large databases the computation itself can exceed the TTL; anchoring the
    // expiry at cache lookup time would make a freshly computed entry already
    // stale and every refresh would scan the table again.
    if (cacheable) this._billingStatsCache.set(key, { value, expires_at: Date.now() + BILLING_STATS_CACHE_TTL_MS })
    return value
  }

  /**
   * Non-blocking async billingStats with DashboardCache SWR (15s fresh / 60s hard TTL)
   * in a dedicated `billing-stats` namespace (isolated from routine `panel` metadata
   * invalidations like `accounts`/`settings`/`credential_lifecycles`) plus in-process
   * singleflight coalescing (even under `bypass=true` refresh storms).
   */
  async billingStatsAsync(opts = {}) {
    const { accountWindows = null, now = Date.now(), bypass = false } = opts
    const cacheable = !Object.hasOwn(opts, 'now')
    const key = billingStatsCacheKey(accountWindows)
    const inflightKey = `${this._cacheScope()}:${key}`
    const runSingleflightLoad = () => {
      const existing = cacheable ? this._billingStatsInflight.get(inflightKey) : null
      if (existing) return existing
      const promise = (async () => {
        // Trigger historical NULL-pricing repair off the synchronous GET path via detached
        // singleflight async PG update (zero Atomics.wait / zero added GET latency).
        void this._scheduleBillingBackfillAsync(Date.now())
        const value = await this._computeBillingStatsAsync({
          accountWindows,
          now: cacheable ? Date.now() : now,
          bypass,
        })
        if (cacheable) {
          if (this._billingStatsCache.size > 32) {
            const cleanNow = Date.now()
            for (const [cacheKey, entry] of this._billingStatsCache) {
              if (entry.expires_at <= cleanNow) this._billingStatsCache.delete(cacheKey)
            }
          }
          this._billingStatsCache.set(key, { value, expires_at: Date.now() + BILLING_STATS_CACHE_TTL_MS })
        }
        return value
      })().finally(() => {
        if (cacheable && this._billingStatsInflight.get(inflightKey) === promise) {
          this._billingStatsInflight.delete(inflightKey)
        }
      })
      if (cacheable) this._billingStatsInflight.set(inflightKey, promise)
      return promise
    }
    if (!cacheable) return runSingleflightLoad()
    const dashboard = getCacheRuntime().dashboard
    if (!dashboard?.cache?.enabled) {
      if (!bypass) {
        const cached = this._billingStatsCache.get(key)
        if (cached && cached.expires_at > Date.now()) return cached.value
      }
      return runSingleflightLoad()
    }
    return dashboard.getOrSetSWR(
      'billing-stats',
      { ep: 'billing-stats', scope: this._cacheScope(), winKey: key },
      runSingleflightLoad,
      { freshTtlMs: 15_000, ttlMs: 60_000, bypass },
    )
  }

  _billingRollupQuery({ accountWindows = null, todayStart, fiveHStart, sevenDStart, now }) {
    const aligned = Array.isArray(accountWindows) && accountWindows.length > 0
    const win = aligned
      ? buildAlignedWindowJoins(accountWindows, { fiveHStart, sevenDStart, now })
      : {
          ctes: [],
          joins: [],
          cteParams: [],
          w5Expr: 'CAST(? AS TEXT)',
          w5Params: [fiveHStart],
          w7Expr: 'CAST(? AS TEXT)',
          w7Params: [sevenDStart],
          wfExpr: null,
          wantFable: false,
        }
    const wantFable = aligned && win.wantFable

    const fableCols = wantFable
      ? `,
      COUNT(*) FILTER (WHERE in_wf) AS wf_requests,
      COALESCE(SUM(GREATEST(input_tokens, 0)) FILTER (WHERE in_wf), 0) AS wf_input_tokens,
      COALESCE(SUM(GREATEST(output_tokens, 0)) FILTER (WHERE in_wf), 0) AS wf_output_tokens,
      COALESCE(SUM(GREATEST(cache_read_tokens, 0)) FILTER (WHERE in_wf), 0) AS wf_cache_read_tokens,
      COALESCE(SUM(GREATEST(cache_creation_tokens, 0)) FILTER (WHERE in_wf), 0) AS wf_cache_creation_tokens,
      COALESCE(SUM(GREATEST(total_cost, 0)) FILTER (WHERE in_wf), 0) AS wf_total_cost,
      COALESCE(SUM(is_unpriced) FILTER (WHERE in_wf), 0) AS wf_unpriced`
      : ''

    const winCteSql = win.ctes.length ? `${win.ctes.join(',\n      ')},\n      ` : ''
    const winJoinSql = win.joins.length ? `\n        ${win.joins.join('\n        ')}` : ''

    const sql = `
      WITH ${winCteSql}base AS (
        SELECT
          COALESCE(NULLIF(final_account_id, ''), NULLIF(account_id, ''), vm_id, '—') AS account_id,
          ${canonicalUsageVmIdSql('vm_id', 'via')} AS vm_id,
          ${LIFETIME_ACCOUNT_SQL} AS lifetime_account_id,
          created_at,
          CASE WHEN ${VALID_ISO_TS_SQL} THEN 1 ELSE 0 END AS valid_ts,
          CASE WHEN ${SLA_SUCCESS_PRED} THEN 1 ELSE 0 END AS is_success,
          CASE WHEN ${SLA_ERROR_PRED} THEN 1 ELSE 0 END AS is_error,
          CASE WHEN ${UNPRICED_PRED_SQL} THEN 1 ELSE 0 END AS is_unpriced,
          ${wantFable ? `CASE WHEN ${FABLE_PRED_SQL} THEN 1 ELSE 0 END AS is_fable,` : ''}
          COALESCE(input_tokens, 0) AS input_tokens,
          COALESCE(output_tokens, 0) AS output_tokens,
          COALESCE(cache_read_tokens, 0) AS cache_read_tokens,
          COALESCE(cache_creation_tokens, 0) AS cache_creation_tokens,
          (${PROMPT_TOKENS_SQL}) AS prompt_tokens,
          COALESCE(input_cost, 0) AS input_cost,
          COALESCE(output_cost, 0) AS output_cost,
          COALESCE(cache_read_cost, 0) AS cache_read_cost,
          COALESCE(cache_creation_cost, 0) AS cache_creation_cost,
          COALESCE(total_cost, 0) AS total_cost
        FROM usage_logs
      ),
      scoped AS MATERIALIZED (
        SELECT
          base.account_id,
          base.vm_id,
          base.lifetime_account_id,
          base.is_success,
          base.is_error,
          base.is_unpriced,
          base.input_tokens,
          base.output_tokens,
          base.cache_read_tokens,
          base.cache_creation_tokens,
          base.prompt_tokens,
          base.input_cost,
          base.output_cost,
          base.cache_read_cost,
          base.cache_creation_cost,
          base.total_cost,
          (base.valid_ts = 1 AND base.created_at >= CAST(? AS TEXT)) AS in_today,
          (base.valid_ts = 1 AND base.created_at >= (${win.w5Expr})) AS in_w5,
          (base.valid_ts = 1 AND base.created_at >= (${win.w7Expr})) AS in_w7${
            wantFable
              ? `,\n          (base.valid_ts = 1 AND base.is_fable = 1 AND (${win.wfExpr}) IS NOT NULL AND base.created_at >= (${win.wfExpr})) AS in_wf`
              : ''
          }
        FROM base${winJoinSql}
      )
      SELECT
        account_id,
        vm_id,
        lifetime_account_id,
        COUNT(*) AS all_requests,
        SUM(is_success) AS all_success,
        SUM(is_error) AS all_errors,
        COALESCE(SUM(input_tokens), 0) AS all_input_tokens,
        COALESCE(SUM(output_tokens), 0) AS all_output_tokens,
        COALESCE(SUM(cache_read_tokens), 0) AS all_cache_read_tokens,
        COALESCE(SUM(cache_creation_tokens), 0) AS all_cache_creation_tokens,
        COALESCE(SUM(prompt_tokens), 0) AS all_prompt_tokens,
        COALESCE(SUM(input_cost), 0) AS all_input_cost,
        COALESCE(SUM(output_cost), 0) AS all_output_cost,
        COALESCE(SUM(cache_read_cost), 0) AS all_cache_read_cost,
        COALESCE(SUM(cache_creation_cost), 0) AS all_cache_creation_cost,
        COALESCE(SUM(total_cost), 0) AS all_total_cost,
        COALESCE(SUM(is_unpriced), 0) AS all_unpriced,
        ${rollupBucketColumnsSql('today', 'in_today')},
        ${rollupBucketColumnsSql('w5', 'in_w5', { clampPositive: aligned })},
        ${rollupBucketColumnsSql('w7', 'in_w7', { clampPositive: aligned })}${fableCols}
      FROM scoped
      GROUP BY account_id, vm_id, lifetime_account_id
      ORDER BY all_total_cost DESC
    `
    const params = [...win.cteParams, todayStart, ...win.w5Params, ...win.w7Params]
    return { sql, params, wantFable }
  }

  /**
   * Native PostgreSQL 18 billing rollup backed by `usage_dashboard_hourly_accounts`
   * for ALL sealed whole-hour UTC buckets (including pre-prune archived hours so 7-day
   * `usage_logs` retention never hides historical account spend), plus narrow `usage_logs`
   * range scans ONLY for:
   *   1. Tail slice `[floorHour(watermark), +inf)`.
   *   2. Surviving mid-hour prune head slice `(-inf, min(ceilHour(pruned_through), sealedHour))`
   *      counted ONLY toward `lifetime_accounts` (preventing double-counting with
   *      `account_lifetime_usage_archive` while preserving the full pre-prune sealed bucket in
   *      `accounts[]` / `total`).
   *   3. Partial UTC hours containing non-whole-hour window boundaries (`reset_5h`,
   *      `reset_7d`, `reset_7d_oi`, rolling `5h`/`7d`, or `todayStart`) at or after
   *      `ceilHour(pruned_through)`, plus any unpruned sealed hour with `has_negative = 1`
   *      when `aligned = true` (preserving exact per-row `GREATEST(col, 0)` clamping).
   *
   * Preserves #3285 `VALUES ... AS MATERIALIZED` hash joins and `scoped AS MATERIALIZED`
   * with `FILTER (WHERE ...)` so PG18 LLVM JIT never explodes at 120+ windows.
   */
  _billingRollupFromAccountAggQuery({
    accountWindows = null,
    todayStart,
    fiveHStart,
    sevenDStart,
    now,
    sealedHourMs,
    prunedThroughMs = null,
  }) {
    if (!Number.isFinite(sealedHourMs)) return null
    const unprunedHourMs = prunedThroughMs != null ? Math.ceil(prunedThroughMs / ROLLUP_HOUR_MS) * ROLLUP_HOUR_MS : null

    const aligned = Array.isArray(accountWindows) && accountWindows.length > 0
    const params = []
    const addParam = (val) => {
      params.push(val)
      return `$${params.length}`
    }

    const win = aligned
      ? buildAlignedWindowJoins(accountWindows, { fiveHStart, sevenDStart, now, pgNative: true, params })
      : {
          ctes: [],
          joins: [],
          w5Expr: `CAST(${addParam(fiveHStart)} AS TEXT)`,
          w7Expr: `CAST(${addParam(sevenDStart)} AS TEXT)`,
          wfExpr: null,
          wantFable: false,
          boundaryInstantsMs: [],
        }
    const wantFable = aligned && win.wantFable

    const minRollupMs = unprunedHourMs ?? -Infinity
    const splitSet = new Set()
    const candidateMs = [
      Date.parse(todayStart),
      Date.parse(fiveHStart),
      Date.parse(sevenDStart),
      ...win.boundaryInstantsMs,
    ]
    for (const ms of candidateMs) {
      if (!Number.isFinite(ms)) continue
      if (((ms % ROLLUP_HOUR_MS) + ROLLUP_HOUR_MS) % ROLLUP_HOUR_MS === 0) continue
      const h = Math.floor(ms / ROLLUP_HOUR_MS) * ROLLUP_HOUR_MS
      if (h >= minRollupMs && h < sealedHourMs) splitSet.add(h)
    }
    const splitHourIsos = [...splitSet].sort((a, b) => a - b).map((h) => new Date(h).toISOString())

    const sealedHourIso = new Date(sealedHourMs).toISOString()
    const unprunedHourIso = unprunedHourMs != null ? new Date(unprunedHourMs).toISOString() : null
    const headUpperIso = unprunedHourMs != null ? new Date(Math.min(unprunedHourMs, sealedHourMs)).toISOString() : null
    // Separate text vs timestamptz parameters prevent PG 42P08 parameter type deduction conflicts.
    const sealedTsPh = `${addParam(sealedHourIso)}::timestamptz`
    const sealedTextPh = `${addParam(sealedHourIso)}::text`
    const unprunedTsPh = unprunedHourIso ? `${addParam(unprunedHourIso)}::timestamptz` : null
    const headUpperTextPh = headUpperIso ? `${addParam(headUpperIso)}::text` : null
    const todayTextPh = `CAST(${addParam(todayStart)} AS TEXT)`

    const needSplitCte = aligned || splitHourIsos.length > 0
    const ctes = [...win.ctes]
    const winJoinSql = win.joins.length ? `\n        ${win.joins.join('\n        ')}` : ''
    if (needSplitCte) {
      ctes.push(
        ...buildSplitCtes({
          splitHoursPh: splitHourIsos.length > 0 ? addParam(splitHourIsos) : null,
          negative: aligned,
          sealedTsPh,
          unprunedTsPh,
          winJoinSql,
          bounds: [todayTextPh, win.w5Expr, win.w7Expr, win.wfExpr],
        }),
      )
    }

    const rollupConds = [`r.bucket_start < ${sealedTsPh}`]
    if (needSplitCte) rollupConds.push(SPLIT_KEY_ANTI_JOIN_SQL)

    const rawSelect = (whereSql, { inAll = true, inLifetime = true } = {}) => `
        SELECT
          COALESCE(NULLIF(u.final_account_id, ''), NULLIF(u.account_id, ''), u.vm_id, '—') AS account_id,
          ${canonicalUsageVmIdSql('u.vm_id', 'u.via')} AS vm_id,
          ${LIFETIME_ACCOUNT_SQL} AS lifetime_account_id,
          u.created_at,
          CASE WHEN ${VALID_ISO_TS_SQL} THEN 1 ELSE 0 END AS valid_ts,
          ${inAll ? 'TRUE' : 'FALSE'} AS in_all,
          ${inLifetime ? 'TRUE' : 'FALSE'} AS in_lifetime,
          1::bigint AS req_count,
          CASE WHEN ${SLA_SUCCESS_PRED} THEN 1::bigint ELSE 0::bigint END AS is_success,
          CASE WHEN ${SLA_ERROR_PRED} THEN 1::bigint ELSE 0::bigint END AS is_error,
          CASE WHEN ${UNPRICED_PRED_SQL} THEN 1::bigint ELSE 0::bigint END AS is_unpriced,
          ${wantFable ? `CASE WHEN ${FABLE_PRED_SQL} THEN 1 ELSE 0 END AS is_fable,` : ''}
          COALESCE(u.input_tokens, 0)::bigint AS input_tokens,
          COALESCE(u.output_tokens, 0)::bigint AS output_tokens,
          COALESCE(u.cache_read_tokens, 0)::bigint AS cache_read_tokens,
          COALESCE(u.cache_creation_tokens, 0)::bigint AS cache_creation_tokens,
          (${PROMPT_TOKENS_SQL})::bigint AS prompt_tokens,
          COALESCE(u.input_cost, 0)::double precision AS input_cost,
          COALESCE(u.output_cost, 0)::double precision AS output_cost,
          COALESCE(u.cache_read_cost, 0)::double precision AS cache_read_cost,
          COALESCE(u.cache_creation_cost, 0)::double precision AS cache_creation_cost,
          COALESCE(u.total_cost, 0)::double precision AS total_cost
        FROM usage_logs u
        WHERE ${whereSql}`

    const baseBranches = [
      `
        SELECT
          r.account_id,
          NULLIF(r.vm_id, '') AS vm_id,
          NULLIF(r.lifetime_account_id, '') AS lifetime_account_id,
          to_char(r.bucket_start AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"') AS created_at,
          1 AS valid_ts,
          TRUE AS in_all,
          ${unprunedTsPh ? `(r.bucket_start >= ${unprunedTsPh})` : 'TRUE'} AS in_lifetime,
          r.total_requests::bigint AS req_count,
          r.sla_success::bigint AS is_success,
          r.sla_errors::bigint AS is_error,
          r.unpriced::bigint AS is_unpriced,
          ${wantFable ? 'r.is_fable::int AS is_fable,' : ''}
          r.input_tokens::bigint AS input_tokens,
          r.output_tokens::bigint AS output_tokens,
          r.cache_read_tokens::bigint AS cache_read_tokens,
          r.cache_creation_tokens::bigint AS cache_creation_tokens,
          r.prompt_tokens::bigint AS prompt_tokens,
          r.input_cost::double precision AS input_cost,
          r.output_cost::double precision AS output_cost,
          r.cache_read_cost::double precision AS cache_read_cost,
          r.cache_creation_cost::double precision AS cache_creation_cost,
          r.total_cost::double precision AS total_cost
        FROM usage_dashboard_hourly_accounts r
        WHERE ${rollupConds.join(' AND ')}`,
    ]
    if (needSplitCte) {
      // Only the raw rows of the replaced `(hour, account, vm, lifetime, fable)` tuples, read
      // through `idx_reqlog_vm (vm_id, created_at)` per replaced (hour, slot).
      for (const [from, vmPred] of [
        ['split_hours sh', 'u.vm_id = ANY(sh.vm_ids)'],
        ['split_hours_novm sh', "(u.vm_id IS NULL OR u.vm_id = '')"],
      ]) {
        baseBranches.push(`
        SELECT s.*
        FROM ${from}
        CROSS JOIN LATERAL (${rawSelect(`u.created_at >= sh.lo_iso AND u.created_at < sh.hi_iso AND ${vmPred} AND ${SPLIT_KEY_MATCH_SQL}`)}
        ) s`)
      }
    }
    baseBranches.push(rawSelect(`u.created_at >= ${sealedTextPh}`))
    if (headUpperTextPh) {
      baseBranches.push(rawSelect(`u.created_at < ${headUpperTextPh}`, { inAll: false, inLifetime: true }))
    }

    const fableCols = wantFable
      ? `,
      COALESCE(SUM(req_count) FILTER (WHERE in_wf), 0) AS wf_requests,
      COALESCE(SUM(GREATEST(input_tokens, 0)) FILTER (WHERE in_wf), 0) AS wf_input_tokens,
      COALESCE(SUM(GREATEST(output_tokens, 0)) FILTER (WHERE in_wf), 0) AS wf_output_tokens,
      COALESCE(SUM(GREATEST(cache_read_tokens, 0)) FILTER (WHERE in_wf), 0) AS wf_cache_read_tokens,
      COALESCE(SUM(GREATEST(cache_creation_tokens, 0)) FILTER (WHERE in_wf), 0) AS wf_cache_creation_tokens,
      COALESCE(SUM(GREATEST(total_cost, 0)) FILTER (WHERE in_wf), 0) AS wf_total_cost,
      COALESCE(SUM(is_unpriced) FILTER (WHERE in_wf), 0) AS wf_unpriced`
      : ''

    const ctePrefix = ctes.length ? `${ctes.join(',\n      ')},\n      ` : ''

    const sql = `
      WITH ${ctePrefix}base AS (${baseBranches.join('\n        UNION ALL')}
      ),
      scoped AS MATERIALIZED (
        SELECT
          base.account_id,
          base.vm_id,
          base.lifetime_account_id,
          base.in_all,
          base.in_lifetime,
          base.req_count,
          base.is_success,
          base.is_error,
          base.is_unpriced,
          base.input_tokens,
          base.output_tokens,
          base.cache_read_tokens,
          base.cache_creation_tokens,
          base.prompt_tokens,
          base.input_cost,
          base.output_cost,
          base.cache_read_cost,
          base.cache_creation_cost,
          base.total_cost,
          (base.in_all AND base.valid_ts = 1 AND base.created_at >= ${todayTextPh}) AS in_today,
          (base.in_all AND base.valid_ts = 1 AND base.created_at >= (${win.w5Expr})) AS in_w5,
          (base.in_all AND base.valid_ts = 1 AND base.created_at >= (${win.w7Expr})) AS in_w7${
            wantFable
              ? `,\n          (base.in_all AND base.valid_ts = 1 AND base.is_fable = 1 AND (${win.wfExpr}) IS NOT NULL AND base.created_at >= (${win.wfExpr})) AS in_wf`
              : ''
          }
        FROM base${winJoinSql}
      )
      SELECT
        account_id,
        vm_id,
        lifetime_account_id,
        COALESCE(SUM(req_count) FILTER (WHERE in_all), 0) AS all_requests,
        COALESCE(SUM(is_success) FILTER (WHERE in_all), 0) AS all_success,
        COALESCE(SUM(is_error) FILTER (WHERE in_all), 0) AS all_errors,
        COALESCE(SUM(input_tokens) FILTER (WHERE in_all), 0) AS all_input_tokens,
        COALESCE(SUM(output_tokens) FILTER (WHERE in_all), 0) AS all_output_tokens,
        COALESCE(SUM(cache_read_tokens) FILTER (WHERE in_all), 0) AS all_cache_read_tokens,
        COALESCE(SUM(cache_creation_tokens) FILTER (WHERE in_all), 0) AS all_cache_creation_tokens,
        COALESCE(SUM(prompt_tokens) FILTER (WHERE in_all), 0) AS all_prompt_tokens,
        COALESCE(SUM(input_cost) FILTER (WHERE in_all), 0) AS all_input_cost,
        COALESCE(SUM(output_cost) FILTER (WHERE in_all), 0) AS all_output_cost,
        COALESCE(SUM(cache_read_cost) FILTER (WHERE in_all), 0) AS all_cache_read_cost,
        COALESCE(SUM(cache_creation_cost) FILTER (WHERE in_all), 0) AS all_cache_creation_cost,
        COALESCE(SUM(total_cost) FILTER (WHERE in_all), 0) AS all_total_cost,
        COALESCE(SUM(is_unpriced) FILTER (WHERE in_all), 0) AS all_unpriced,
        COALESCE(SUM(req_count) FILTER (WHERE in_lifetime), 0) AS lifetime_requests,
        COALESCE(SUM(total_cost) FILTER (WHERE in_lifetime), 0) AS lifetime_total_cost,
        COALESCE(SUM(input_tokens + output_tokens + cache_read_tokens + cache_creation_tokens) FILTER (WHERE in_lifetime), 0) AS lifetime_total_tokens,
        ${rollupBucketColumnsSql('today', 'in_today', { sumReqCount: true })},
        ${rollupBucketColumnsSql('w5', 'in_w5', { clampPositive: aligned, sumReqCount: true })},
        ${rollupBucketColumnsSql('w7', 'in_w7', { clampPositive: aligned, sumReqCount: true })}${fableCols}
      FROM scoped
      GROUP BY account_id, vm_id, lifetime_account_id
      ORDER BY all_total_cost DESC
    `
    return { sql, params, wantFable, splitHours: splitHourIsos.length }
  }

  _unpackBillingRollupRows(rows, { aligned = false, wantFable = false } = {}) {
    const keyOf = (a) => a.account_id + '\0' + (a.vm_id || '')
    const allAccountRows = []
    const todayById = new Map()
    const fiveById = new Map()
    const sevenById = new Map()
    const fableById = wantFable ? new Map() : null

    for (const r of rows || []) {
      const baseId = {
        account_id: r.account_id,
        vm_id: r.vm_id || null,
      }
      const key = keyOf(baseId)
      const allBucket = readRollupBucket(r, 'all')
      const hasLifetimeSplit = r.lifetime_requests != null
      allAccountRows.push({
        ...baseId,
        lifetime_account_id: r.lifetime_account_id,
        ...(hasLifetimeSplit
          ? {
              _has_lifetime_split: true,
              _lifetime_requests: Number(r.lifetime_requests || 0),
              _lifetime_cost: Number(r.lifetime_total_cost || 0),
              _lifetime_tokens: Number(r.lifetime_total_tokens || 0),
            }
          : {}),
        ...allBucket,
      })

      const todayBucket = readRollupBucket(r, 'today')
      if (todayBucket.requests > 0) {
        const prevToday = todayById.get(key)
        todayById.set(
          key,
          prevToday ? { ...baseId, ...mergeCostBucketPair(prevToday, todayBucket) } : { ...baseId, ...todayBucket },
        )
      }

      const w5Bucket = readRollupBucket(r, 'w5', { roundCosts: aligned, emptyWithoutPrompt: aligned })
      fiveById.set(
        key,
        mergeCostBucketPair(fiveById.get(key), w5Bucket, { roundCosts: aligned, emptyWithoutPrompt: aligned }),
      )

      const w7Bucket = readRollupBucket(r, 'w7', { roundCosts: aligned, emptyWithoutPrompt: aligned })
      sevenById.set(
        key,
        mergeCostBucketPair(sevenById.get(key), w7Bucket, { roundCosts: aligned, emptyWithoutPrompt: aligned }),
      )

      if (fableById) {
        const prevFable = fableById.get(key) || {
          requests: 0,
          input_tokens: 0,
          output_tokens: 0,
          cache_read_tokens: 0,
          cache_creation_tokens: 0,
          total_cost: 0,
          unpriced: 0,
        }
        prevFable.requests += Number(r.wf_requests || 0)
        prevFable.input_tokens += Number(r.wf_input_tokens || 0)
        prevFable.output_tokens += Number(r.wf_output_tokens || 0)
        prevFable.cache_read_tokens += Number(r.wf_cache_read_tokens || 0)
        prevFable.cache_creation_tokens += Number(r.wf_cache_creation_tokens || 0)
        prevFable.total_cost = round8(prevFable.total_cost + Number(r.wf_total_cost || 0))
        prevFable.unpriced += Number(r.wf_unpriced || 0)
        fableById.set(key, prevFable)
      }
    }

    const accountsToday = [...todayById.values()]
    const w5Sum = sumCostBuckets([...fiveById.values()])
    const w7Sum = sumCostBuckets([...sevenById.values()])
    const window5hFallback = aligned ? null : { ...w5Sum, ...cacheHitStats(w5Sum) }
    const window7dFallback = aligned ? null : { ...w7Sum, ...cacheHitStats(w7Sum) }
    return { allAccountRows, accountsToday, fiveById, sevenById, fableById, window5hFallback, window7dFallback }
  }

  _assembleBillingStats({
    accountWindows,
    now,
    todayStart,
    fiveHStart,
    sevenDStart,
    lifetimeRows,
    allAccountRows,
    accountsToday,
    events,
    fiveById,
    sevenById,
    fableById = null,
    health,
    window5hFallback,
    window7dFallback,
    coverage,
  }) {
    const keyOf = (a) => a.account_id + '\0' + (a.vm_id || '')
    const bySlot = new Map()
    const lifetime = new Map((lifetimeRows || []).map((row) => [row.account_id, { ...row }]))
    for (const {
      lifetime_account_id,
      _has_lifetime_split,
      _lifetime_requests,
      _lifetime_cost,
      _lifetime_tokens,
      ...row
    } of allAccountRows) {
      if (lifetime_account_id && (!_has_lifetime_split || _lifetime_requests > 0)) {
        const previous = lifetime.get(lifetime_account_id)
        lifetime.set(lifetime_account_id, {
          account_id: lifetime_account_id,
          total_cost: (previous?.total_cost || 0) + (_has_lifetime_split ? _lifetime_cost : row.total_cost),
          total_tokens: (previous?.total_tokens || 0) + (_has_lifetime_split ? _lifetime_tokens : totalTokens(row)),
        })
      }
      if (_has_lifetime_split && row.requests <= 0 && row.total_cost === 0) continue
      const key = keyOf(row)
      const previous = bySlot.get(key)
      if (!previous) {
        bySlot.set(key, row)
        continue
      }
      bySlot.set(key, {
        account_id: row.account_id,
        vm_id: row.vm_id,
        ...sumCostBuckets([previous, row]),
        unpriced: previous.unpriced + row.unpriced,
      })
    }
    const accountsTotal = [...bySlot.values()].sort((left, right) => right.total_cost - left.total_cost)
    const totalBucket = sumCostBuckets(accountsTotal)
    const todayBucket = sumCostBuckets(accountsToday)
    const total = { ...totalBucket, ...cacheHitStats(totalBucket) }
    const today = { ...todayBucket, ...cacheHitStats(todayBucket) }
    const todayById = new Map(accountsToday.map((a) => [keyOf(a), a]))
    const aligned = Array.isArray(accountWindows) && accountWindows.length > 0
    const useSqlAligned = aligned && events == null
    const eventsByKey = aligned && !useSqlAligned ? groupCostEvents(events) : null
    const accounts = accountsTotal.map((a) => {
      const k = keyOf(a)
      const t = todayById.get(k) || emptyCostBucket()
      const win = aligned ? resolveAccountWindow(accountWindows, a) : null
      const since5 = aligned ? (extraWindowSince(win?.reset_5h, WINDOW_5H_MS, now) ?? Date.parse(fiveHStart)) : null
      const since7 = aligned ? (extraWindowSince(win?.reset_7d, WINDOW_7D_MS, now) ?? Date.parse(sevenDStart)) : null
      const w = useSqlAligned
        ? fiveById?.get(k) || { ...emptyCostBucket(), unpriced: 0 }
        : aligned
          ? bucketEventsSince(eventsByKey.get(k) || [], since5)
          : fiveById.get(k) || emptyCostBucket()
      const w7 = useSqlAligned
        ? sevenById?.get(k) || { ...emptyCostBucket(), unpriced: 0 }
        : aligned
          ? bucketEventsSince(eventsByKey.get(k) || [], since7)
          : sevenById.get(k) || emptyCostBucket()
      let window_fable = null
      if (aligned && win?.reset_7d_oi) {
        const sinceFable = extraWindowSince(win.reset_7d_oi, WINDOW_7D_MS, now) ?? Date.parse(sevenDStart)
        const fable = useSqlAligned
          ? fableById?.get(k) || { ...emptyCostBucket(), unpriced: 0 }
          : bucketEventsSince(eventsByKey.get(k) || [], sinceFable, isFableRow)
        window_fable = {
          cost: Number(fable.total_cost || 0),
          tokens: totalTokens(fable),
          requests: Number(fable.requests || 0),
          unpriced: Number(fable.unpriced || 0),
          start: new Date(sinceFable).toISOString(),
        }
      }
      return {
        ...a,
        today: { ...t },
        window_5h: { ...w },
        window_7d: { ...w7 },
        today_cost: Number(t.total_cost || 0),
        today_requests: Number(t.requests || 0),
        today_input_tokens: Number(t.input_tokens || 0),
        today_output_tokens: Number(t.output_tokens || 0),
        today_cache_read_tokens: Number(t.cache_read_tokens || 0),
        today_cache_creation_tokens: Number(t.cache_creation_tokens || 0),
        today_input_cost: Number(t.input_cost || 0),
        today_output_cost: Number(t.output_cost || 0),
        today_cache_cost: Number(t.cache_read_cost || 0) + Number(t.cache_creation_cost || 0),
        window_5h_cost: Number(w.total_cost || 0),
        window_5h_requests: Number(w.requests || 0),
        window_5h_tokens: totalTokens(w),
        window_5h_unpriced: Number(w.unpriced || 0),
        window_5h_input_tokens: Number(w.input_tokens || 0),
        window_5h_output_tokens: Number(w.output_tokens || 0),
        window_5h_cache_read_tokens: Number(w.cache_read_tokens || 0),
        window_5h_cache_creation_tokens: Number(w.cache_creation_tokens || 0),
        window_5h_input_cost: Number(w.input_cost || 0),
        window_5h_output_cost: Number(w.output_cost || 0),
        window_5h_cache_cost: Number(w.cache_read_cost || 0) + Number(w.cache_creation_cost || 0),
        window_5h_start: aligned ? new Date(since5).toISOString() : fiveHStart,
        window_7d_cost: Number(w7.total_cost || 0),
        window_7d_requests: Number(w7.requests || 0),
        window_7d_success: Number(w7.success || 0),
        window_7d_errors: Number(w7.errors || 0),
        window_7d_tokens: totalTokens(w7),
        window_7d_unpriced: Number(w7.unpriced || 0),
        window_7d_start: aligned ? new Date(since7).toISOString() : sevenDStart,
        window_fable,
        health_24h: health.get(k) || null,
      }
    })
    const window5h = aligned
      ? {
          ...sumCostBuckets(accounts.map((a) => a.window_5h)),
          ...cacheHitStats(sumCostBuckets(accounts.map((a) => a.window_5h))),
        }
      : window5hFallback
    const window7d = aligned
      ? {
          ...sumCostBuckets(accounts.map((a) => a.window_7d)),
          ...cacheHitStats(sumCostBuckets(accounts.map((a) => a.window_7d))),
        }
      : window7dFallback
    return {
      source: 'anthropic-official',
      currency: 'USD',
      today_start: todayStart,
      log_coverage_start: coverage,
      window_5h_start: aligned
        ? accounts.reduce((min, a) => (!min || a.window_5h_start < min ? a.window_5h_start : min), fiveHStart)
        : fiveHStart,
      window_7d_start: aligned
        ? accounts.reduce((min, a) => (!min || a.window_7d_start < min ? a.window_7d_start : min), sevenDStart)
        : sevenDStart,
      today,
      window_5h: window5h,
      window_7d: window7d,
      total,
      accounts,
      lifetime_accounts: [...lifetime.values()],
    }
  }

  _eventsSinceForWindows(accountWindows, sevenDStart, now) {
    let earliest = Date.parse(sevenDStart)
    for (const win of accountWindows || []) {
      for (const [reset, dur] of [
        [win.reset_5h, WINDOW_5H_MS],
        [win.reset_7d, WINDOW_7D_MS],
        [win.reset_7d_oi, WINDOW_7D_MS],
      ]) {
        const start = extraWindowSince(reset, dur, now)
        if (start != null && start < earliest) earliest = start
      }
    }
    return new Date(earliest).toISOString()
  }

  _computeBillingStats({ accountWindows = null, now = Date.now() } = {}) {
    const todayStart = shanghaiDayStartIso()
    const fiveHStart = new Date(now - WINDOW_5H_MS).toISOString()
    const sevenDStart = new Date(now - WINDOW_7D_MS).toISOString()
    const aligned = Array.isArray(accountWindows) && accountWindows.length > 0
    const useSqlRollup = !aligned || accountWindows.length <= MAX_INLINE_ALIGNED_WINDOWS
    const lifetimeRows = this.db
      .prepare('SELECT account_id, total_cost, total_tokens FROM account_lifetime_usage_archive')
      .all()

    let allAccountRows
    let accountsToday
    let events = null
    let fiveById = null
    let sevenById = null
    let fableById = null
    let window5hFallback = null
    let window7dFallback = null

    if (useSqlRollup) {
      const rollup = this._billingRollupQuery({ accountWindows, todayStart, fiveHStart, sevenDStart, now })
      const rawRollupRows = this.db.prepare(rollup.sql).all(...rollup.params)
      const unpacked = this._unpackBillingRollupRows(rawRollupRows, { aligned, wantFable: rollup.wantFable })
      allAccountRows = unpacked.allAccountRows
      accountsToday = unpacked.accountsToday
      fiveById = unpacked.fiveById
      sevenById = unpacked.sevenById
      fableById = unpacked.fableById
      window5hFallback = unpacked.window5hFallback
      window7dFallback = unpacked.window7dFallback
    } else {
      const keyOf = (a) => a.account_id + '\0' + (a.vm_id || '')
      allAccountRows = this.costByAccount({ withLifetime: true })
      accountsToday = this.costByAccount({ since: todayStart })
      const eventsSince = this._eventsSinceForWindows(accountWindows, sevenDStart, now)
      events = this._costEventsSince(eventsSince)
      fiveById = aligned ? null : new Map(this.costByAccount({ since: fiveHStart }).map((a) => [keyOf(a), a]))
      sevenById = aligned ? null : new Map(this.costByAccount({ since: sevenDStart }).map((a) => [keyOf(a), a]))
    }

    const health = this.healthBuckets({ now })
    const coverage = this.logCoverageStart()
    return this._assembleBillingStats({
      accountWindows,
      now,
      todayStart,
      fiveHStart,
      sevenDStart,
      lifetimeRows,
      allAccountRows,
      accountsToday,
      events,
      fiveById,
      sevenById,
      fableById,
      health,
      window5hFallback,
      window7dFallback,
      coverage,
    })
  }

  async _computeBillingStatsAsync({ accountWindows = null, now = Date.now(), bypass = false } = {}) {
    const todayStart = shanghaiDayStartIso()
    const fiveHStart = new Date(now - WINDOW_5H_MS).toISOString()
    const sevenDStart = new Date(now - WINDOW_7D_MS).toISOString()
    const aligned = Array.isArray(accountWindows) && accountWindows.length > 0
    const useSqlRollup = !aligned || accountWindows.length <= MAX_INLINE_ALIGNED_WINDOWS
    const slots = 48
    const slotMin = 30
    const slotMs = slotMin * 60_000
    const healthStart = now - slots * slotMs
    const healthQuery = this._healthBucketsGroupedQuery({ now, slots, slotMin, vmId: null })
    const metaNow = Date.now()
    const metaGen = this._coverageMetaGen
    const metaFresh =
      !bypass && this._coverageMetaCache.fetchedAt > 0 && metaNow - this._coverageMetaCache.fetchedAt < 60_000
    const needSchema =
      bypass || this._coverageMetaCache.schemaRow === undefined || !this._coverageMetaCache.schemaRow?.t
    const readOriginRow = () =>
      metaFresh
        ? Promise.resolve(this._coverageMetaCache.originRow)
        : this._readRowAsync('SELECT value FROM settings WHERE key = ?', [DB_CREATED_AT_KEY])
    const readSchemaRow = () =>
      !needSchema
        ? Promise.resolve(this._coverageMetaCache.schemaRow)
        : this._readRowAsync("SELECT MIN(applied_at) AS t FROM schema_migrations WHERE version = '001'")
    const readPrunedRow = () =>
      metaFresh
        ? Promise.resolve(this._coverageMetaCache.prunedRow)
        : this._readRowAsync('SELECT value FROM settings WHERE key = ?', [PRUNED_THROUGH_KEY])

    let lifetimeRows
    let allAccountRows
    let accountsToday
    let events = null
    let fiveById = null
    let sevenById = null
    let fableById = null
    let window5hFallback = null
    let window7dFallback = null
    let healthRows
    let originRow
    let schemaRow
    let prunedRow

    if (useSqlRollup) {
      const pgPool = this.db?.engine === 'postgres' ? this._resolvePgPool() : null
      const rollupState = pgPool ? await readDashboardRollupStateAsync(pgPool) : null
      const aggRollup =
        pgPool && rollupState?.ready
          ? this._billingRollupFromAccountAggQuery({
              accountWindows,
              todayStart,
              fiveHStart,
              sevenDStart,
              now,
              sealedHourMs: rollupState.sealedHourMs,
              prunedThroughMs: rollupState.prunedThroughMs,
            })
          : null
      const rollup = aggRollup || this._billingRollupQuery({ accountWindows, todayStart, fiveHStart, sevenDStart, now })
      let rawRollupRows
      // The two heavy statements run with `jit = off`, each on its own client, still in parallel.
      const heavy = (sql, params, opts) =>
        pgPool ? this._readHeavyRowsAsync(pgPool, sql, params, opts) : this._readRowsAsync(sql, params)
      ;[lifetimeRows, rawRollupRows, healthRows, originRow, schemaRow, prunedRow] = await Promise.all([
        this._readRowsAsync('SELECT account_id, total_cost, total_tokens FROM account_lifetime_usage_archive'),
        aggRollup
          ? heavy(aggRollup.sql, aggRollup.params)
          : heavy(rollup.sql, rollup.params, { translate: true }),
        heavy(healthQuery.sql, healthQuery.params, { translate: true }),
        readOriginRow(),
        readSchemaRow(),
        readPrunedRow(),
      ])
      const unpacked = this._unpackBillingRollupRows(rawRollupRows, { aligned, wantFable: rollup.wantFable })
      allAccountRows = unpacked.allAccountRows
      accountsToday = unpacked.accountsToday
      fiveById = unpacked.fiveById
      sevenById = unpacked.sevenById
      fableById = unpacked.fableById
      window5hFallback = unpacked.window5hFallback
      window7dFallback = unpacked.window7dFallback
    } else {
      const eventsSince = this._eventsSinceForWindows(accountWindows, sevenDStart, now)
      const todayCond = timeCond(todayStart, null)
      let allRawRows
      let todayRawRows
      ;[lifetimeRows, allRawRows, todayRawRows, events, healthRows, originRow, schemaRow, prunedRow] =
        await Promise.all([
          this._readRowsAsync('SELECT account_id, total_cost, total_tokens FROM account_lifetime_usage_archive'),
          this._readRowsAsync(this._costByAccountSql({ cond: '', withLifetime: true })),
          this._readRowsAsync(this._costByAccountSql({ cond: todayCond.cond, withLifetime: false }), todayCond.params),
          this._readRowsAsync(this._costEventsSinceSql(), [eventsSince]),
          this._readRowsAsync(healthQuery.sql, healthQuery.params),
          readOriginRow(),
          readSchemaRow(),
          readPrunedRow(),
        ])
      allAccountRows = this._formatCostByAccountRows(allRawRows, { withLifetime: true })
      accountsToday = this._formatCostByAccountRows(todayRawRows, { withLifetime: false })
    }
    if ((!metaFresh || needSchema) && metaGen === this._coverageMetaGen) {
      this._coverageMetaCache = {
        schemaRow: schemaRow?.t
          ? schemaRow
          : this._coverageMetaCache.schemaRow?.t
            ? this._coverageMetaCache.schemaRow
            : schemaRow,
        originRow,
        prunedRow,
        fetchedAt: metaFresh ? this._coverageMetaCache.fetchedAt : metaNow,
      }
    }

    const health = this._formatHealthBuckets(healthRows, { now, slots, slotMs, start: healthStart, vmId: null })
    const parseSetting = (row) => {
      try {
        return row ? JSON.parse(row.value) : null
      } catch {
        return null
      }
    }
    const origin = Date.parse(parseSetting(originRow) || '')
    const schema = Date.parse(schemaRow?.t || '')
    let created = -Infinity
    if (Number.isFinite(origin) && Number.isFinite(schema)) created = Math.min(origin, schema)
    else if (Number.isFinite(origin)) created = origin
    else if (Number.isFinite(schema)) created = schema
    const pruned = Date.parse(parseSetting(prunedRow) || '')
    const covStart = Math.max(created, Number.isFinite(pruned) ? pruned : -Infinity)
    const coverage = Number.isFinite(covStart) ? new Date(covStart).toISOString() : null

    return this._assembleBillingStats({
      accountWindows,
      now,
      todayStart,
      fiveHStart,
      sevenDStart,
      lifetimeRows,
      allAccountRows,
      accountsToday,
      events,
      fiveById,
      sevenById,
      fableById,
      health,
      window5hFallback,
      window7dFallback,
      coverage,
    })
  }

  /**
   * Earliest instant whose traffic is still fully in usage_logs: the later of the DB's
   * creation (first migration, or preserved SQLite origin across PG migration) and the
   * recorded prune boundary. Neither the oldest surviving row (a quiet hour looks like
   * a gap) nor the current retain_days (raising it does not bring deleted rows back)
   * can stand in for that boundary.
   */
  logCoverageStart() {
    const origin = Date.parse(this._settingJson(DB_CREATED_AT_KEY) || '')
    const schema = Date.parse(
      this.db.prepare("SELECT MIN(applied_at) AS t FROM schema_migrations WHERE version = '001'").get()?.t || '',
    )
    let created = -Infinity
    if (Number.isFinite(origin) && Number.isFinite(schema)) created = Math.min(origin, schema)
    else if (Number.isFinite(origin)) created = origin
    else if (Number.isFinite(schema)) created = schema
    const pruned = Date.parse(this._prunedThrough() || '')
    const start = Math.max(created, Number.isFinite(pruned) ? pruned : -Infinity)
    return Number.isFinite(start) ? new Date(start).toISOString() : null
  }

  _settingJson(key) {
    const row = this.db.prepare('SELECT value FROM settings WHERE key = ?').get(key)
    try {
      return row ? JSON.parse(row.value) : null
    } catch {
      return null
    }
  }

  _prunedThrough() {
    return this._settingJson(PRUNED_THROUGH_KEY)
  }

  /**
   * Request health per slot: `[[success, errors] x slots]`, oldest first, last
   * slot ends at `now`. Success / error use the SLA predicates so the counts
   * agree with window_7d_success / window_7d_errors. Rows with neither are
   * skipped. Keyed like billingStats accounts (`account_id\0vm_id`), or by
   * vm_id when `vmId` is given.
   */
  _healthBucketsGroupedQuery({ now = Date.now(), slots = 48, slotMin = 30, vmId = null } = {}) {
    const slotMs = slotMin * 60_000
    const start = now - slots * slotMs
    const sinceIso = new Date(start).toISOString()
    const nowIso = new Date(now).toISOString()
    const vmCond = vmId ? vmIdMatchCond(vmId) : null
    if (this.db?.engine === 'postgres') {
      // Two stages (Rust `health_query`): collapse the 24h of rows to (minute, ids) first, then
      // place each minute in its slot, so the timestamp parse runs once per minute bucket
      // instead of once per row. A row lands in the slot of its minute's start (UTC).
      const sql = `
      WITH minute_buckets AS (
        SELECT
          SUBSTR(created_at, 1, 16) AS bucket,
          final_account_id,
          account_id,
          vm_id,
          via,
          SUM(CASE WHEN ${SLA_SUCCESS_PRED} THEN 1 ELSE 0 END) AS success,
          SUM(CASE WHEN ${SLA_ERROR_PRED} THEN 1 ELSE 0 END) AS errors
        FROM usage_logs
        WHERE created_at >= ? AND created_at <= ?
          AND ((${SLA_SUCCESS_PRED}) OR (${SLA_ERROR_PRED}))${vmCond ? ` AND ${vmCond.sql}` : ''}
        GROUP BY 1, 2, 3, 4, 5
      )
      SELECT
        COALESCE(NULLIF(final_account_id, ''), NULLIF(account_id, ''), vm_id, '—') AS account_id,
        ${canonicalUsageVmIdSql('vm_id', 'via')} AS vm_id,
        LEAST(CAST(? AS INTEGER) - 1, GREATEST(0, FLOOR(((EXTRACT(EPOCH FROM (bucket || ':00Z')::timestamptz) * 1000.0) - CAST(? AS DOUBLE PRECISION)) / CAST(? AS DOUBLE PRECISION))::int)) AS slot_idx,
        SUM(success) AS success,
        SUM(errors) AS errors
      FROM minute_buckets
      WHERE ${VALID_ISO_TS_BUCKET_SQL}
      GROUP BY 1, 2, 3
    `
      const params = [sinceIso, nowIso, ...(vmCond ? vmCond.params : []), slots, start, slotMs]
      return { sql, params, slotMs, start }
    }
    const sql = `
      SELECT
        COALESCE(NULLIF(final_account_id, ''), NULLIF(account_id, ''), vm_id, '—') AS account_id,
        ${canonicalUsageVmIdSql('vm_id', 'via')} AS vm_id,
        MIN(? - 1, MAX(0, CAST((ROUND((julianday(created_at) - 2440587.5) * 86400000.0) - ?) / ? AS INTEGER))) AS slot_idx,
        SUM(CASE WHEN ${SLA_SUCCESS_PRED} THEN 1 ELSE 0 END) AS success,
        SUM(CASE WHEN ${SLA_ERROR_PRED} THEN 1 ELSE 0 END) AS errors
      FROM usage_logs
      WHERE created_at >= ? AND created_at <= ? AND ${VALID_ISO_TS_SQL}
        AND ((${SLA_SUCCESS_PRED}) OR (${SLA_ERROR_PRED}))${vmCond ? ` AND ${vmCond.sql}` : ''}
      GROUP BY 1, 2, 3
    `
    const params = [slots, start, slotMs, sinceIso, nowIso, ...(vmCond ? vmCond.params : [])]
    return { sql, params, slotMs, start }
  }

  _healthBucketsSql(hasVmId = false) {
    return `
      SELECT
        COALESCE(NULLIF(final_account_id, ''), NULLIF(account_id, ''), vm_id, '—') AS account_id,
        ${canonicalUsageVmIdSql('vm_id', 'via')} AS vm_id,
        created_at,
        CASE WHEN ${SLA_SUCCESS_PRED} THEN 1 ELSE 0 END AS success,
        CASE WHEN ${SLA_ERROR_PRED} THEN 1 ELSE 0 END AS errors
      FROM usage_logs
      WHERE created_at >= ?${hasVmId ? ' AND vm_id = ?' : ''}
    `
  }

  _formatHealthBuckets(rows, { now, slots, slotMs, start, vmId = null }) {
    const out = new Map()
    for (const row of rows || []) {
      const ok = Number(row.success || 0)
      const err = Number(row.errors || 0)
      if (!ok && !err) continue
      let i
      if (row.slot_idx != null && row.slot_idx !== '') {
        i = Number(row.slot_idx)
        if (!Number.isInteger(i) || i < 0 || i >= slots) continue
      } else {
        const at = Date.parse(row.created_at)
        if (!Number.isFinite(at) || at < start || at > now) continue
        i = Math.min(slots - 1, Math.floor((at - start) / slotMs))
      }
      const key = vmId ? String(vmId) : row.account_id + '\0' + (row.vm_id || '')
      let buckets = out.get(key)
      if (!buckets) {
        buckets = Array.from({ length: slots }, () => [0, 0])
        out.set(key, buckets)
      }
      buckets[i][0] += ok
      buckets[i][1] += err
    }
    return out
  }

  healthBuckets({ now = Date.now(), slots = 48, slotMin = 30, vmId = null } = {}) {
    const { sql, params, slotMs, start } = this._healthBucketsGroupedQuery({ now, slots, slotMin, vmId })
    const rows = this.db.prepare(sql).all(...params)
    return this._formatHealthBuckets(rows, { now, slots, slotMs, start, vmId })
  }

  /** Failed requests for one slot since `since`, grouped by error code, most frequent first. */
  topErrors({ vmId, since, limit = 5 }) {
    const vmCond = vmIdMatchCond(vmId)
    return this.db
      .prepare(
        `
      SELECT COALESCE(NULLIF(error_code, ''), CAST(status AS TEXT), 'error') AS code,
        MAX(status) AS status, COUNT(*) AS count, MAX(created_at) AS last_at
      FROM usage_logs
      WHERE ${vmCond.sql} AND created_at >= ? AND ${SLA_ERROR_PRED}
      GROUP BY 1 ORDER BY count DESC, last_at DESC LIMIT ?
    `,
      )
      .all(...vmCond.params, since, Math.max(1, Math.min(20, Number(limit) || 5)))
      .map((r) => ({
        code: r.code,
        status: r.status == null ? null : Number(r.status),
        count: Number(r.count),
        last_at: r.last_at,
      }))
  }

  _costEventsSinceSql() {
    return `
      SELECT
        COALESCE(NULLIF(final_account_id, ''), NULLIF(account_id, ''), vm_id, '—') AS account_id,
        ${canonicalUsageVmIdSql('vm_id', 'via')} AS vm_id,
        created_at,
        CASE
          WHEN LOWER(COALESCE(NULLIF(TRIM(upstream_model), ''), TRIM(model), '')) LIKE '%fable%' THEN 1
          ELSE 0
        END AS fable,
        CASE WHEN pricing_model = '${UNPRICED_MODEL}' AND (${TOTAL_TOKENS_SQL}) > 0 THEN 1 ELSE 0 END AS unpriced,
        CASE WHEN ${SLA_SUCCESS_PRED} THEN 1 ELSE 0 END AS success,
        CASE WHEN ${SLA_ERROR_PRED} THEN 1 ELSE 0 END AS errors,
        COALESCE(input_tokens, 0) AS input_tokens,
        COALESCE(output_tokens, 0) AS output_tokens,
        COALESCE(cache_read_tokens, 0) AS cache_read_tokens,
        COALESCE(cache_creation_tokens, 0) AS cache_creation_tokens,
        (${PROMPT_TOKENS_SQL}) AS prompt_tokens,
        COALESCE(input_cost, 0) AS input_cost,
        COALESCE(output_cost, 0) AS output_cost,
        COALESCE(cache_read_cost, 0) AS cache_read_cost,
        COALESCE(cache_creation_cost, 0) AS cache_creation_cost,
        COALESCE(total_cost, 0) AS total_cost
      FROM usage_logs
      WHERE created_at >= ?
    `
  }

  /**
   * Cost events for the aligned per-account windows. `fable` and `unpriced` are
   * the two row tests the JS buckets used to run themselves; deciding them here
   * keeps three model/pricing strings per row out of the heap, which matters at
   * ~7 days of detail rows (#1497). `unpriced` is the same expression
   * costByAccount already uses.
   */
  _costEventsSince(since) {
    return this.db.prepare(this._costEventsSinceSql()).all(since)
  }

  _ownerBillingQueryParts({ ownerUserId = null, since = null, until = null, groupBy = 'vm' } = {}) {
    const where = []
    const params = []
    const own = ownerPred(ownerUserId)
    if (own.sql) {
      where.push(own.sql)
      params.push(...own.params)
    }
    const sinceIso = since ? new Date(since).toISOString() : null
    const untilIso = until ? new Date(until).toISOString() : null
    if (sinceIso) {
      where.push('created_at >= ?')
      params.push(sinceIso)
    }
    if (untilIso) {
      where.push('created_at <= ?')
      params.push(untilIso)
    }
    const cond = where.length ? `WHERE ${where.join(' AND ')}` : ''
    const grouped = groupBy === 'key' ? 'key' : 'vm'
    const groupExpr = grouped === 'key' ? 'api_key_id' : canonicalUsageVmIdSql('vm_id', 'via')
    const itemsSql = `
      SELECT ${groupExpr} AS id,
             COUNT(*) AS requests,
             SUM(CASE WHEN ${SUCCESS_PRED} THEN 1 ELSE 0 END) AS ok,
             SUM(CASE WHEN ${ERROR_PRED} THEN 1 ELSE 0 END) AS fail,
             COALESCE(SUM(${PROMPT_TOKENS_SQL}), 0) AS tokens_in,
             COALESCE(SUM(output_tokens), 0) AS tokens_out,
             COALESCE(SUM(COALESCE(actual_cost, total_cost, 0)), 0) AS cost_usd,
             COALESCE(SUM(COALESCE(total_cost, 0)), 0) AS official_cost_usd
      FROM usage_logs ${cond}
      GROUP BY 1
      ORDER BY cost_usd DESC
    `
    return { grouped, sinceIso, untilIso, params, itemsSql }
  }

  _formatOwnerBilling({ items, grouped, sinceIso, untilIso }) {
    const num = (row, key) => Number(row?.[key] || 0)
    const formattedItems = (items || []).map((row) => ({
      vm_id: grouped === 'vm' ? row.id || null : undefined,
      api_key_id: grouped === 'key' ? row.id || null : undefined,
      requests: num(row, 'requests'),
      ok: num(row, 'ok'),
      fail: num(row, 'fail'),
      tokens_in: num(row, 'tokens_in'),
      tokens_out: num(row, 'tokens_out'),
      cost_usd: num(row, 'cost_usd'),
      official_cost_usd: num(row, 'official_cost_usd'),
    }))
    const totals = formattedItems.reduce(
      (acc, item) => {
        acc.requests += item.requests
        acc.ok += item.ok
        acc.fail += item.fail
        acc.tokens_in += item.tokens_in
        acc.tokens_out += item.tokens_out
        acc.cost_usd += item.cost_usd
        acc.official_cost_usd += item.official_cost_usd
        return acc
      },
      {
        requests: 0,
        ok: 0,
        fail: 0,
        tokens_in: 0,
        tokens_out: 0,
        cost_usd: 0,
        official_cost_usd: 0,
      },
    )
    return {
      group_by: grouped,
      since: sinceIso,
      until: untilIso,
      totals,
      items: formattedItems,
    }
  }

  ownerBilling({ ownerUserId = null, since = null, until = null, groupBy = 'vm' } = {}) {
    const { grouped, sinceIso, untilIso, params, itemsSql } = this._ownerBillingQueryParts({
      ownerUserId,
      since,
      until,
      groupBy,
    })
    const items = this.db.prepare(itemsSql).all(...params)
    return this._formatOwnerBilling({ items, grouped, sinceIso, untilIso })
  }

  async ownerBillingAsync({
    ownerUserId = null,
    since = null,
    until = null,
    groupBy = 'vm',
    bypass = false,
    withMeta = false,
  } = {}) {
    const { grouped, sinceIso, untilIso, params, itemsSql } = this._ownerBillingQueryParts({
      ownerUserId,
      since,
      until,
      groupBy,
    })
    const load = async () => {
      const items = await this._readRowsAsync(itemsSql, params)
      return this._formatOwnerBilling({ items, grouped, sinceIso, untilIso })
    }
    return getCacheRuntime().dashboard.getOrSetSWR(
      'stats',
      {
        ep: 'owner-billing',
        scope: this._cacheScope(),
        ownerUserId: ownerUserId == null ? null : String(ownerUserId),
        since: sinceIso,
        until: untilIso,
        groupBy: grouped,
      },
      load,
      { freshTtlMs: 15_000, ttlMs: 60_000, bypass, withMeta },
    )
  }

  /**
   * Windowed operational metrics:
   * SLA / error / 429 / 503, QPS·TPS, duration + first_token percentiles, per-model.
   */
  windowStats({ since = null, until = null, owner_user_id = null } = {}) {
    const { cond, params } = timeCond(since, until)
    const own = ownerPred(owner_user_id)
    let where = cond
    const allParams = [...params]
    if (own.sql) {
      where = where ? `${where} AND ${own.sql}` : `WHERE ${own.sql}`
      allParams.push(...own.params)
    }
    const counts = this.db
      .prepare(`
      SELECT
        COUNT(*) AS requests,
        SUM(CASE WHEN ${SLA_SUCCESS_PRED} THEN 1 ELSE 0 END) AS success,
        SUM(CASE WHEN ${SLA_ERROR_PRED} THEN 1 ELSE 0 END) AS errors,
        SUM(CASE WHEN status = 429 THEN 1 ELSE 0 END) AS status_429,
        SUM(CASE WHEN status = 529 THEN 1 ELSE 0 END) AS status_529,
        SUM(CASE WHEN status = 503 THEN 1 ELSE 0 END) AS status_503,
        SUM(CASE WHEN stream = 1 THEN 1 ELSE 0 END) AS stream_requests,
        SUM(CASE WHEN first_token_ms IS NOT NULL THEN 1 ELSE 0 END) AS ttft_samples,
        COALESCE(SUM(input_tokens), 0) AS input_tokens,
        COALESCE(SUM(output_tokens), 0) AS output_tokens,
        COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
        COALESCE(SUM(cache_creation_tokens), 0) AS cache_creation_tokens,
        COALESCE(SUM(${PROMPT_TOKENS_SQL}), 0) AS prompt_tokens,
        COALESCE(SUM(total_cost), 0) AS total_cost
      FROM usage_logs ${where}
    `)
      .get(...allParams)
    const requests = Number(counts?.requests || 0)
    const success = Number(counts?.success || 0)
    const errors = Number(counts?.errors || 0)
    const inputTokens = Number(counts?.input_tokens || 0)
    const outputTokens = Number(counts?.output_tokens || 0)
    const cacheRead = Number(counts?.cache_read_tokens || 0)
    const cacheWrite = Number(counts?.cache_creation_tokens || 0)
    const cache = cacheHitStats({
      input_tokens: inputTokens,
      cache_read_tokens: cacheRead,
      cache_creation_tokens: cacheWrite,
      prompt_tokens: Number(counts?.prompt_tokens || 0),
    })
    const tokens = inputTokens + outputTokens + cacheRead + cacheWrite

    const startMs = since ? Date.parse(since) : null
    const endMs = until ? Date.parse(until) : Date.now()
    const windowSeconds =
      Number.isFinite(startMs) && Number.isFinite(endMs) ? Math.max(1, (endMs - startMs) / 1000) : Math.max(1, requests)

    const minuteRows = this.db
      .prepare(`
      SELECT strftime('%Y-%m-%dT%H:%M', created_at) AS minute,
             COUNT(*) AS requests,
             COALESCE(SUM(${TOTAL_TOKENS_SQL}), 0) AS tokens
      FROM usage_logs ${where}
      GROUP BY minute
      ORDER BY minute ASC
    `)
      .all(...allParams)
    const peakReq = minuteRows.reduce((m, r) => Math.max(m, Number(r.requests || 0)), 0)
    const peakTok = minuteRows.reduce((m, r) => Math.max(m, Number(r.tokens || 0)), 0)
    const lastMinute = minuteRows.length ? minuteRows[minuteRows.length - 1] : null

    const ttftWhere = where ? `${where} AND first_token_ms IS NOT NULL` : 'WHERE first_token_ms IS NOT NULL'
    const durWhere = where ? `${where} AND duration_ms IS NOT NULL` : 'WHERE duration_ms IS NOT NULL'
    const ttfts = this.db
      .prepare(`SELECT first_token_ms AS v FROM usage_logs ${ttftWhere}`)
      .all(...allParams)
      .map((r) => r.v)
    const durs = this.db
      .prepare(`SELECT duration_ms AS v FROM usage_logs ${durWhere}`)
      .all(...allParams)
      .map((r) => r.v)

    const byModel = this.db
      .prepare(`
      SELECT COALESCE(NULLIF(upstream_model, ''), NULLIF(model, ''), '—') AS model,
             COUNT(*) AS requests,
             SUM(CASE WHEN ${SLA_ERROR_PRED} THEN 1 ELSE 0 END) AS errors,
             SUM(CASE WHEN first_token_ms IS NOT NULL THEN 1 ELSE 0 END) AS ttft_samples,
             CAST(AVG(first_token_ms) AS INTEGER) AS avg_first_token_ms,
             CAST(AVG(duration_ms) AS INTEGER) AS avg_duration_ms
      FROM usage_logs ${where}
      GROUP BY 1
      ORDER BY requests DESC
      LIMIT 12
    `)
      .all(...allParams)

    return {
      since: since ? new Date(since).toISOString() : null,
      until: until ? new Date(until).toISOString() : new Date().toISOString(),
      window_seconds: Math.round(windowSeconds),
      requests,
      success,
      errors,
      sla: requests ? success / requests : 1,
      error_rate: requests ? errors / requests : 0,
      status_429: Number(counts?.status_429 || 0),
      status_529: Number(counts?.status_529 || 0),
      status_503: Number(counts?.status_503 || 0),
      stream_requests: Number(counts?.stream_requests || 0),
      input_tokens: inputTokens,
      output_tokens: outputTokens,
      cache_read_tokens: cacheRead,
      cache_creation_tokens: cacheWrite,
      prompt_tokens: cache.prompt_tokens,
      cache_hit_rate: cache.cache_hit_rate,
      sticky: this._stickyWindow({ since, until, owner_user_id }),
      total_cost: Number(counts?.total_cost || 0),
      qps: {
        current: lastMinute ? Number(lastMinute.requests || 0) / 60 : 0,
        peak: peakReq / 60,
        avg: requests / windowSeconds,
      },
      tps: {
        current: lastMinute ? Number(lastMinute.tokens || 0) / 60 : 0,
        peak: peakTok / 60,
        avg: tokens / windowSeconds,
      },
      duration: summarizeLatency(durs),
      ttft: summarizeLatency(ttfts),
      by_model: byModel.map((r) => ({
        model: r.model,
        requests: Number(r.requests || 0),
        errors: Number(r.errors || 0),
        ttft_samples: Number(r.ttft_samples || 0),
        avg_first_token_ms: r.avg_first_token_ms ?? null,
        avg_duration_ms: r.avg_duration_ms ?? null,
      })),
      error_collection: this.errorCollection({ since, until, owner_user_id }),
    }
  }

  _stickyWindow({ since = null, until = null, owner_user_id = null } = {}) {
    const empty = { selections: 0, hits: 0, rate: null }
    try {
      const parts = []
      const params = []
      if (since) {
        parts.push('started_at >= ?')
        params.push(since)
      }
      if (until) {
        parts.push('started_at <= ?')
        params.push(until)
      }
      const own = ownerPred(owner_user_id)
      if (own.sql) {
        parts.push(`request_id IN (SELECT request_id FROM usage_logs WHERE ${own.sql})`)
        params.push(...own.params)
      }
      const where = parts.length ? `WHERE ${parts.join(' AND ')}` : ''
      const rows = this.db
        .prepare(`
        SELECT selection_reason, COUNT(*) AS n
        FROM request_attempts ${where}
        GROUP BY 1
      `)
        .all(...params)
      let selections = 0
      let hits = 0
      for (const row of rows) {
        const n = Number(row.n || 0)
        selections += n
        if (isStickySelectionReason(row.selection_reason)) hits += n
      }
      return {
        selections,
        hits,
        rate: selections > 0 ? hits / selections : null,
      }
    } catch {
      return empty
    }
  }

  errorCollection({ since = null, until = null, owner_user_id = null } = {}) {
    const { cond, params } = timeCond(since, until)
    const own = ownerPred(owner_user_id)
    const errCond = `${cond ? `${cond} AND ` : 'WHERE '}${ERROR_PRED}${own.sql ? ` AND ${own.sql}` : ''}`
    const rows = this.db
      .prepare(`
      SELECT created_at AS ts, request_id, status, error_code, error_message, model, upstream_model, vm_id, ip_address AS ip, api_key_presented
      FROM usage_logs ${errCond}
      ORDER BY created_at DESC, id DESC
      LIMIT 2000
    `)
      .all(...params, ...own.params)
    return {
      ...collectErrors(rows, { db: this.db }),
      ingress_hits: this.ingressHits({ since, until, owner_user_id }),
    }
  }

  /** Invalid-key 401s grouped by presented token + IP (still counted when muted). */
  ingressHits({ since = null, until = null, owner_user_id = null } = {}) {
    const { cond, params } = timeCond(since, until)
    const own = ownerPred(owner_user_id)
    const authPred = own.sql ? `${ingressAuthSql()} AND ${own.sql}` : ingressAuthSql()
    const where = cond ? `${cond} AND ${authPred}` : `WHERE ${authPred}`
    try {
      return this.db
        .prepare(`
        SELECT
          COALESCE(api_key_presented, '') AS api_key_presented,
          COALESCE(ip_address, '') AS ip,
          COUNT(*) AS count,
          MAX(created_at) AS last_ts,
          MAX(error_code) AS error_code
        FROM usage_logs
        ${where}
        GROUP BY 1, 2
        ORDER BY count DESC
        LIMIT 40
      `)
        .all(...params, ...own.params)
        .map((row) => ({
          api_key_presented: row.api_key_presented || '',
          ip: row.ip || '',
          count: Number(row.count || 0),
          last_ts: row.last_ts || null,
          error_code: row.error_code || null,
        }))
    } catch {
      return []
    }
  }

  /**
   * Age out summaries/debug independently, then trim debug blobs to maxBytes.
   * Number form `cleanup(7)` keeps the old retainDays-only call.
   */
  cleanup(opts = {}) {
    const cfg = this._cleanupOpts(opts)
    const refusal_evidence_archived = archiveReferencedRefusalEvidence(this.db)
    const usage_logs = this._pruneUsage(cfg.usageCutoff)
    if (usage_logs > 0) this.invalidateBillingCache()
    const debug_by_age = this._deleteOldDebug.run(cfg.debugCutoff).changes
    const debug_by_size = this.trimDebugToMaxBytes(cfg.maxBytes)
    const refusal_evidence_pruned = pruneOrphanedRefusalEvidence(this.db)
    if (this.db?.engine !== 'postgres') {
      if (usage_logs + debug_by_age + debug_by_size + refusal_evidence_pruned > 0) {
        try {
          // PASSIVE checkpoints without blocking concurrent main-thread writers on HDD fsyncs.
          this.db.exec('PRAGMA wal_checkpoint(PASSIVE)')
        } catch {}
      }
      try {
        this.db.exec('PRAGMA optimize')
      } catch {}
    }
    return {
      usage_logs,
      request_log_debug: debug_by_age + debug_by_size,
      debug_by_age,
      debug_by_size,
      refusal_evidence_archived,
      refusal_evidence_pruned,
    }
  }

  /** Delete summaries before `cutoff` in bounded transactional batches and advance the prune boundary. */
  _pruneUsage(cutoff, { batchSize = 500 } = {}) {
    this._coverageMetaGen += 1
    this._coverageMetaCache.fetchedAt = 0
    const size = Math.max(1, Math.min(2000, Number(batchSize) || 500))
    const upsertPruned = this.db.prepare(`
      INSERT INTO settings (key, value, updated_at) VALUES ('${PRUNED_THROUGH_KEY}', ?, ?)
      ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at
    `)
    let totalDeleted = 0
    for (;;) {
      const batch = this._selectPruneBatch.all(cutoff, size)
      if (!batch.length) break
      const ids = batch.map((r) => r.id)
      const ph = ids.map(() => '?').join(', ')
      const isFinalBatch = batch.length < size
      const boundary = isFinalBatch ? cutoff : String(batch[batch.length - 1].created_at || cutoff)
      this.db.exec('BEGIN')
      try {
        this.db
          .prepare(`
          INSERT INTO account_lifetime_usage_archive (account_id, total_cost, total_tokens)
          SELECT ${LIFETIME_ACCOUNT_SQL}, COALESCE(SUM(total_cost), 0), COALESCE(SUM(${TOTAL_TOKENS_SQL}), 0)
          FROM usage_logs
          WHERE id IN (${ph}) AND (${LIFETIME_ACCOUNT_SQL}) IS NOT NULL
          GROUP BY 1
          ON CONFLICT(account_id) DO UPDATE SET
            total_cost = account_lifetime_usage_archive.total_cost + excluded.total_cost,
            total_tokens = account_lifetime_usage_archive.total_tokens + excluded.total_tokens
        `)
          .run(...ids)
        const deleted = this.db.prepare(`DELETE FROM usage_logs WHERE id IN (${ph})`).run(...ids).changes
        if (deleted > 0) {
          totalDeleted += deleted
          const prev = this._prunedThrough()
          if (!prev || prev < boundary) {
            upsertPruned.run(JSON.stringify(boundary), new Date().toISOString())
          }
        }
        this.db.exec('COMMIT')
        if (deleted === 0 || isFinalBatch) break
      } catch (e) {
        try {
          this.db.exec('ROLLBACK')
        } catch {}
        throw e
      }
    }
    if (totalDeleted > 0) {
      const prev = this._prunedThrough()
      if (!prev || prev < cutoff) {
        upsertPruned.run(JSON.stringify(cutoff), new Date().toISOString())
      }
    }
    return totalDeleted
  }

  _cleanupOpts(opts) {
    const raw = typeof opts === 'number' ? { retainDays: opts } : opts || {}
    const retainDays = Math.max(1, Number(raw.retainDays) || 7)
    let debugDays = Math.max(1, Number(raw.debugRetainDays) || 3)
    if (debugDays > retainDays) debugDays = retainDays
    return {
      usageCutoff: new Date(Date.now() - retainDays * 86400_000).toISOString(),
      debugCutoff: new Date(Date.now() - debugDays * 86400_000).toISOString(),
      maxBytes: Math.max(0, Number(raw.maxBytes) || 0),
    }
  }

  debugBytes() {
    return Number(this._debugBytes.get().n || 0)
  }

  countDebug() {
    return Number(this._debugCount.get().n || 0)
  }

  /** Delete oldest debug rows until the stored JSON bytes fit maxBytes in a single window scan. */
  trimDebugToMaxBytes(maxBytes) {
    const cap = Math.max(0, Number(maxBytes) || 0)
    if (cap <= 0) return 0
    return this._trimDebugWindow.run(cap).changes
  }

  count() {
    return this.db.prepare('SELECT COUNT(*) c FROM usage_logs').get().c
  }
}
