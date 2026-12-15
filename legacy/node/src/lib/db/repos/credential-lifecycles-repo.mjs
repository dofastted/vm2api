/**
 * Dual-DB repository for credential full-lifecycle statistics (`credential_lifecycles`)
 * and append-only lifecycle audit events (`credential_lifecycle_events`).
 *
 * Each row in `credential_lifecycles` tracks one credential's full lifecycle
 * starting from normal loading (`loaded_at`) until swap, revocation, ban,
 * unload, disable, migration, or deletion.
 *
 * Concurrency & PG18 design:
 * - Structural upserts (`upsertStructural` / `upsertCredentialLifecyclesBatchPgAsync`)
 *   insert all 44 columns on first write and update ONLY structural/lifecycle-state
 *   columns on conflict so concurrent counter increments are never overwritten.
 * - Counter updates (`applyDeltas` / `applyCredentialLifecycleDeltasPgAsync`) use
 *   pure additive SQL increments (`col = col + delta`) and fixed-parameter `UNNEST`
 *   batches on PostgreSQL 18 (`0 Atomics.wait` on the main thread).
 * - Event writes (`insertEventsBatch` / `insertCredentialLifecycleEventsBatchPgAsync`)
 *   use standard `ON CONFLICT DO NOTHING` so `idempotency_key` deduplication is
 *   guaranteed identically across SQLite and PostgreSQL 18.
 */
import crypto from 'node:crypto'
import { getDb, withTransaction } from '../database.mjs'

export const LIFECYCLE_STATUSES = Object.freeze([
  'active',
  'swapped',
  'unloaded',
  'revoked',
  'banned',
  'disabled',
  'deleted',
  'migrated',
])

export const LIFECYCLE_PROVIDERS = Object.freeze(['anthropic', 'openai', 'gemini'])

const SELECT_COLS = `lifecycle_id, credential_key, provider, auth_method, slot_id, slot_code,
  external_account_id, email, status, loaded_at, first_used_at, last_used_at, ended_at,
  end_reason, active_since, active_ms, last_state, refresh_count, refresh_fail_count,
  last_refreshed_at, requests, success_requests, error_requests, status_429_count,
  status_401_count, status_403_count, status_5xx_count, status_529_count, attempt_errors,
  input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, total_cost,
  actual_cost, duration_ms_sum, ttft_ms_sum, ttft_count, created_at, updated_at,
  owner_user_id, load_source, end_detail, actor, last_reason, last_detail`

const EVENT_SELECT_COLS = `event_id, idempotency_key, lifecycle_id, credential_key, provider,
  slot_id, slot_code, email, owner_user_id, event_type, reason, detail, actor, meta_json, created_at`

const SQLITE_UPSERT_STRUCTURAL_SQL = `INSERT INTO credential_lifecycles (
  lifecycle_id, credential_key, provider, auth_method, slot_id, slot_code,
  external_account_id, email, status, loaded_at, first_used_at, last_used_at, ended_at,
  end_reason, active_since, active_ms, last_state, refresh_count, refresh_fail_count,
  last_refreshed_at, requests, success_requests, error_requests, status_429_count,
  status_401_count, status_403_count, status_5xx_count, status_529_count, attempt_errors,
  input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, total_cost,
  actual_cost, duration_ms_sum, ttft_ms_sum, ttft_count, created_at, updated_at,
  owner_user_id, load_source, end_detail, actor, last_reason, last_detail
) VALUES (${Array(46).fill('?').join(', ')})
ON CONFLICT (lifecycle_id) DO UPDATE SET
  slot_id = excluded.slot_id,
  slot_code = COALESCE(excluded.slot_code, credential_lifecycles.slot_code),
  external_account_id = COALESCE(excluded.external_account_id, credential_lifecycles.external_account_id),
  email = COALESCE(excluded.email, credential_lifecycles.email),
  auth_method = COALESCE(excluded.auth_method, credential_lifecycles.auth_method),
  status = excluded.status,
  ended_at = COALESCE(excluded.ended_at, credential_lifecycles.ended_at),
  end_reason = COALESCE(excluded.end_reason, credential_lifecycles.end_reason),
  active_since = excluded.active_since,
  last_state = COALESCE(excluded.last_state, credential_lifecycles.last_state),
  owner_user_id = COALESCE(excluded.owner_user_id, credential_lifecycles.owner_user_id),
  load_source = COALESCE(excluded.load_source, credential_lifecycles.load_source),
  end_detail = COALESCE(excluded.end_detail, credential_lifecycles.end_detail),
  actor = COALESCE(excluded.actor, credential_lifecycles.actor),
  last_reason = excluded.last_reason,
  last_detail = excluded.last_detail,
  updated_at = excluded.updated_at`

const SQLITE_APPLY_DELTA_SQL = `UPDATE credential_lifecycles SET
  active_ms = active_ms + ?,
  refresh_count = refresh_count + ?,
  refresh_fail_count = refresh_fail_count + ?,
  last_refreshed_at = CASE
    WHEN NULLIF(?, '') IS NULL THEN last_refreshed_at
    WHEN last_refreshed_at IS NULL OR ? > last_refreshed_at THEN ?
    ELSE last_refreshed_at
  END,
  first_used_at = CASE
    WHEN NULLIF(?, '') IS NULL THEN first_used_at
    WHEN first_used_at IS NULL OR ? < first_used_at THEN ?
    ELSE first_used_at
  END,
  last_used_at = CASE
    WHEN NULLIF(?, '') IS NULL THEN last_used_at
    WHEN last_used_at IS NULL OR ? > last_used_at THEN ?
    ELSE last_used_at
  END,
  requests = requests + ?,
  success_requests = success_requests + ?,
  error_requests = error_requests + ?,
  status_429_count = status_429_count + ?,
  status_401_count = status_401_count + ?,
  status_403_count = status_403_count + ?,
  status_5xx_count = status_5xx_count + ?,
  status_529_count = status_529_count + ?,
  attempt_errors = attempt_errors + ?,
  input_tokens = input_tokens + ?,
  output_tokens = output_tokens + ?,
  cache_read_tokens = cache_read_tokens + ?,
  cache_creation_tokens = cache_creation_tokens + ?,
  total_cost = total_cost + ?,
  actual_cost = actual_cost + ?,
  duration_ms_sum = duration_ms_sum + ?,
  ttft_ms_sum = ttft_ms_sum + ?,
  ttft_count = ttft_count + ?,
  updated_at = ?
WHERE lifecycle_id = ?`

const SQLITE_INSERT_EVENT_SQL = `INSERT INTO credential_lifecycle_events (
  event_id, idempotency_key, lifecycle_id, credential_key, provider,
  slot_id, slot_code, email, owner_user_id, event_type, reason, detail, actor, meta_json, created_at
) VALUES (${Array(15).fill('?').join(', ')})
ON CONFLICT DO NOTHING`

const PG_UNNEST_UPSERT_STRUCTURAL_SQL = `INSERT INTO credential_lifecycles (
  lifecycle_id, credential_key, provider, auth_method, slot_id, slot_code,
  external_account_id, email, status, loaded_at, first_used_at, last_used_at, ended_at,
  end_reason, active_since, active_ms, last_state, refresh_count, refresh_fail_count,
  last_refreshed_at, requests, success_requests, error_requests, status_429_count,
  status_401_count, status_403_count, status_5xx_count, status_529_count, attempt_errors,
  input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, total_cost,
  actual_cost, duration_ms_sum, ttft_ms_sum, ttft_count, created_at, updated_at,
  owner_user_id, load_source, end_detail, actor, last_reason, last_detail
)
SELECT * FROM UNNEST(
  $1::text[],
  $2::text[],
  $3::text[],
  $4::text[],
  $5::text[],
  $6::text[],
  $7::text[],
  $8::text[],
  $9::text[],
  $10::text[],
  $11::text[],
  $12::text[],
  $13::text[],
  $14::text[],
  $15::text[],
  $16::bigint[],
  $17::text[],
  $18::bigint[],
  $19::bigint[],
  $20::text[],
  $21::bigint[],
  $22::bigint[],
  $23::bigint[],
  $24::bigint[],
  $25::bigint[],
  $26::bigint[],
  $27::bigint[],
  $28::bigint[],
  $29::bigint[],
  $30::bigint[],
  $31::bigint[],
  $32::bigint[],
  $33::bigint[],
  $34::double precision[],
  $35::double precision[],
  $36::bigint[],
  $37::bigint[],
  $38::bigint[],
  $39::text[],
  $40::text[],
  $41::text[],
  $42::text[],
  $43::text[],
  $44::text[],
  $45::text[],
  $46::text[]
)
ON CONFLICT (lifecycle_id) DO UPDATE SET
  slot_id = EXCLUDED.slot_id,
  slot_code = COALESCE(EXCLUDED.slot_code, credential_lifecycles.slot_code),
  external_account_id = COALESCE(EXCLUDED.external_account_id, credential_lifecycles.external_account_id),
  email = COALESCE(EXCLUDED.email, credential_lifecycles.email),
  auth_method = COALESCE(EXCLUDED.auth_method, credential_lifecycles.auth_method),
  status = EXCLUDED.status,
  ended_at = COALESCE(EXCLUDED.ended_at, credential_lifecycles.ended_at),
  end_reason = COALESCE(EXCLUDED.end_reason, credential_lifecycles.end_reason),
  active_since = EXCLUDED.active_since,
  last_state = COALESCE(EXCLUDED.last_state, credential_lifecycles.last_state),
  owner_user_id = COALESCE(EXCLUDED.owner_user_id, credential_lifecycles.owner_user_id),
  load_source = COALESCE(EXCLUDED.load_source, credential_lifecycles.load_source),
  end_detail = COALESCE(EXCLUDED.end_detail, credential_lifecycles.end_detail),
  actor = COALESCE(EXCLUDED.actor, credential_lifecycles.actor),
  last_reason = EXCLUDED.last_reason,
  last_detail = EXCLUDED.last_detail,
  updated_at = EXCLUDED.updated_at`

const PG_UNNEST_APPLY_DELTAS_SQL = `UPDATE credential_lifecycles AS t SET
  active_ms = t.active_ms + d.active_ms_delta,
  refresh_count = t.refresh_count + d.refresh_count,
  refresh_fail_count = t.refresh_fail_count + d.refresh_fail_count,
  last_refreshed_at = CASE
    WHEN d.last_refreshed_at IS NULL THEN t.last_refreshed_at
    WHEN t.last_refreshed_at IS NULL OR d.last_refreshed_at > t.last_refreshed_at THEN d.last_refreshed_at
    ELSE t.last_refreshed_at
  END,
  first_used_at = CASE
    WHEN d.first_used_at IS NULL THEN t.first_used_at
    WHEN t.first_used_at IS NULL OR d.first_used_at < t.first_used_at THEN d.first_used_at
    ELSE t.first_used_at
  END,
  last_used_at = CASE
    WHEN d.last_used_at IS NULL THEN t.last_used_at
    WHEN t.last_used_at IS NULL OR d.last_used_at > t.last_used_at THEN d.last_used_at
    ELSE t.last_used_at
  END,
  requests = t.requests + d.requests,
  success_requests = t.success_requests + d.success_requests,
  error_requests = t.error_requests + d.error_requests,
  status_429_count = t.status_429_count + d.status_429_count,
  status_401_count = t.status_401_count + d.status_401_count,
  status_403_count = t.status_403_count + d.status_403_count,
  status_5xx_count = t.status_5xx_count + d.status_5xx_count,
  status_529_count = t.status_529_count + d.status_529_count,
  attempt_errors = t.attempt_errors + d.attempt_errors,
  input_tokens = t.input_tokens + d.input_tokens,
  output_tokens = t.output_tokens + d.output_tokens,
  cache_read_tokens = t.cache_read_tokens + d.cache_read_tokens,
  cache_creation_tokens = t.cache_creation_tokens + d.cache_creation_tokens,
  total_cost = t.total_cost + d.total_cost,
  actual_cost = t.actual_cost + d.actual_cost,
  duration_ms_sum = t.duration_ms_sum + d.duration_ms_sum,
  ttft_ms_sum = t.ttft_ms_sum + d.ttft_ms_sum,
  ttft_count = t.ttft_count + d.ttft_count,
  updated_at = d.updated_at
FROM UNNEST(
  $1::text[],
  $2::bigint[],
  $3::bigint[],
  $4::bigint[],
  $5::text[],
  $6::text[],
  $7::text[],
  $8::bigint[],
  $9::bigint[],
  $10::bigint[],
  $11::bigint[],
  $12::bigint[],
  $13::bigint[],
  $14::bigint[],
  $15::bigint[],
  $16::bigint[],
  $17::bigint[],
  $18::bigint[],
  $19::bigint[],
  $20::bigint[],
  $21::double precision[],
  $22::double precision[],
  $23::bigint[],
  $24::bigint[],
  $25::bigint[],
  $26::text[]
) AS d(
  lifecycle_id,
  active_ms_delta,
  refresh_count,
  refresh_fail_count,
  last_refreshed_at,
  first_used_at,
  last_used_at,
  requests,
  success_requests,
  error_requests,
  status_429_count,
  status_401_count,
  status_403_count,
  status_5xx_count,
  status_529_count,
  attempt_errors,
  input_tokens,
  output_tokens,
  cache_read_tokens,
  cache_creation_tokens,
  total_cost,
  actual_cost,
  duration_ms_sum,
  ttft_ms_sum,
  ttft_count,
  updated_at
)
WHERE t.lifecycle_id = d.lifecycle_id`

const PG_UNNEST_INSERT_EVENTS_SQL = `INSERT INTO credential_lifecycle_events (
  event_id, idempotency_key, lifecycle_id, credential_key, provider,
  slot_id, slot_code, email, owner_user_id, event_type, reason, detail, actor, meta_json, created_at
)
SELECT * FROM UNNEST(
  $1::text[],
  $2::text[],
  $3::text[],
  $4::text[],
  $5::text[],
  $6::text[],
  $7::text[],
  $8::text[],
  $9::text[],
  $10::text[],
  $11::text[],
  $12::text[],
  $13::text[],
  $14::text[],
  $15::text[]
)
ON CONFLICT DO NOTHING`

const AGGREGATE_BY_KEY_COLS = `
  COUNT(*) AS lifecycles_count,
  MIN(loaded_at) AS first_loaded_at,
  MAX(loaded_at) AS last_loaded_at,
  MIN(first_used_at) AS first_used_at,
  MAX(last_used_at) AS last_used_at,
  COALESCE(SUM(active_ms), 0) AS active_ms,
  COALESCE(SUM(refresh_count), 0) AS refresh_count,
  COALESCE(SUM(refresh_fail_count), 0) AS refresh_fail_count,
  COALESCE(SUM(requests), 0) AS requests,
  COALESCE(SUM(success_requests), 0) AS success_requests,
  COALESCE(SUM(error_requests), 0) AS error_requests,
  COALESCE(SUM(status_429_count), 0) AS status_429_count,
  COALESCE(SUM(status_401_count), 0) AS status_401_count,
  COALESCE(SUM(status_403_count), 0) AS status_403_count,
  COALESCE(SUM(status_5xx_count), 0) AS status_5xx_count,
  COALESCE(SUM(status_529_count), 0) AS status_529_count,
  COALESCE(SUM(attempt_errors), 0) AS attempt_errors,
  COALESCE(SUM(input_tokens), 0) AS input_tokens,
  COALESCE(SUM(output_tokens), 0) AS output_tokens,
  COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
  COALESCE(SUM(cache_creation_tokens), 0) AS cache_creation_tokens,
  COALESCE(SUM(total_cost), 0) AS total_cost,
  COALESCE(SUM(actual_cost), 0) AS actual_cost,
  COALESCE(SUM(duration_ms_sum), 0) AS duration_ms_sum,
  COALESCE(SUM(ttft_ms_sum), 0) AS ttft_ms_sum,
  COALESCE(SUM(ttft_count), 0) AS ttft_count`

const SUMMARY_GROUP_COLS = `
  provider,
  status,
  COUNT(*) AS cnt,
  COALESCE(SUM(requests), 0) AS requests,
  COALESCE(SUM(success_requests), 0) AS success_requests,
  COALESCE(SUM(error_requests), 0) AS error_requests,
  COALESCE(SUM(input_tokens), 0) AS input_tokens,
  COALESCE(SUM(output_tokens), 0) AS output_tokens,
  COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
  COALESCE(SUM(cache_creation_tokens), 0) AS cache_creation_tokens,
  COALESCE(SUM(total_cost), 0) AS total_cost,
  COALESCE(SUM(actual_cost), 0) AS actual_cost,
  COALESCE(SUM(active_ms), 0) AS active_ms`

const SECRET_TOKEN_PATTERNS = [
  [/\bsk-ant-[A-Za-z0-9_-]{8,}\b/g, '[redacted]'],
  [/\bsk-[A-Za-z0-9_-]{12,}\b/g, '[redacted]'],
  [/\bBearer\s+[A-Za-z0-9._~+/=-]{8,}/gi, 'Bearer [redacted]'],
  [/\beyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}(?:\.[A-Za-z0-9_-]+)?/g, '[redacted_jwt]'],
  [
    /((?:refresh_token|access_token|id_token|api_key|session_key|sessionKey|authorization)\s*[:=]\s*["']?)([^\s"',;}&]+)/gi,
    '$1[redacted]',
  ],
]

function cleanStr(val) {
  if (val == null) return null
  const s = String(val).trim()
  return s || null
}

/**
 * Redact raw credential secrets and clamp detail strings to <= 300 chars.
 * @param {unknown} val
 * @param {number} [maxLen]
 * @returns {string|null}
 */
export function sanitizeLifecycleDetail(val, maxLen = 300) {
  const raw = cleanStr(val)
  if (!raw) return null
  let sanitized = raw
  for (const [re, replacement] of SECRET_TOKEN_PATTERNS) {
    sanitized = sanitized.replace(re, replacement)
  }
  sanitized = sanitized.replace(/\s+/g, ' ').trim()
  if (!sanitized) return null
  return sanitized.length > maxLen ? sanitized.slice(0, maxLen) : sanitized
}

export function normalizeProviderFilter(provider) {
  const s = cleanStr(provider)?.toLowerCase()
  if (!s) return null
  if (s === 'anthropic' || s === 'claude') return 'anthropic'
  if (s === 'openai' || s === 'codex' || s === 'chatgpt' || s === 'gpt') return 'openai'
  if (s === 'gemini' || s === 'google' || s === 'antigravity') return 'gemini'
  return s
}

/**
 * Parse a status filter (single string, comma-separated, array, or alias `'dead'`).
 * @param {string|string[]|null|undefined} status
 * @returns {string[]}
 */
export function normalizeStatusFilter(status) {
  const rawList = Array.isArray(status) ? status : status != null ? String(status).split(',') : []
  const out = []
  const seen = new Set()
  for (const item of rawList) {
    const s = cleanStr(item)?.toLowerCase()
    if (!s) continue
    if (s === 'dead') {
      for (const expanded of ['revoked', 'banned']) {
        if (!seen.has(expanded)) {
          seen.add(expanded)
          out.push(expanded)
        }
      }
      continue
    }
    if (!seen.has(s)) {
      seen.add(s)
      out.push(s)
    }
  }
  return out
}

export function normalizeEventTypeFilter(eventType) {
  const rawList = Array.isArray(eventType) ? eventType : eventType != null ? String(eventType).split(',') : []
  const out = []
  const seen = new Set()
  for (const item of rawList) {
    const s = cleanStr(item)?.toLowerCase()
    if (s && !seen.has(s)) {
      seen.add(s)
      out.push(s)
    }
  }
  return out
}

function escapeLikePattern(q) {
  return String(q).replace(/\\/g, '\\\\').replace(/%/g, '\\%').replace(/_/g, '\\_')
}

function cleanNonNegInt(val) {
  const n = Number(val)
  if (!Number.isFinite(n) || n <= 0) return 0
  return Math.floor(n)
}

function cleanNonNegNum(val) {
  const n = Number(val)
  if (!Number.isFinite(n) || n <= 0) return 0
  return n
}

function clampLimit(val, fallback = 50, max = 500) {
  const n = Number(val)
  if (!Number.isFinite(n) || n < 1) return fallback
  return Math.min(max, Math.floor(n))
}

function clampOffset(val) {
  const n = Number(val)
  if (!Number.isFinite(n) || n < 0) return 0
  return Math.floor(n)
}

function serializeMetaJson(meta, metaJson) {
  if (typeof metaJson === 'string' && metaJson.trim()) {
    return metaJson.trim()
  }
  if (meta && typeof meta === 'object') {
    try {
      return JSON.stringify(meta)
    } catch {
      return null
    }
  }
  return null
}

function parseMetaJson(metaJson) {
  const s = cleanStr(metaJson)
  if (!s) return null
  try {
    const parsed = JSON.parse(s)
    return parsed && typeof parsed === 'object' ? parsed : null
  } catch {
    return null
  }
}

export function createEmptyLifecycleSummary() {
  const emptyProviderBucket = () => ({
    total: 0,
    active: 0,
    dead: 0,
    unloaded: 0,
    swapped: 0,
    disabled: 0,
    deleted: 0,
    migrated: 0,
  })
  return {
    total_imported: 0,
    distinct_accounts: 0,
    by_status: {
      active: 0,
      swapped: 0,
      unloaded: 0,
      revoked: 0,
      banned: 0,
      disabled: 0,
      deleted: 0,
      migrated: 0,
    },
    dead_total: 0,
    by_provider: {
      anthropic: emptyProviderBucket(),
      openai: emptyProviderBucket(),
      gemini: emptyProviderBucket(),
    },
    totals: {
      requests: 0,
      success_requests: 0,
      error_requests: 0,
      input_tokens: 0,
      output_tokens: 0,
      cache_read_tokens: 0,
      cache_creation_tokens: 0,
      total_tokens: 0,
      total_cost: 0,
      actual_cost: 0,
      active_ms: 0,
    },
  }
}

function reduceSummaryRows(groupRows = [], distinctAccounts = 0) {
  const summary = createEmptyLifecycleSummary()
  summary.distinct_accounts = cleanNonNegInt(distinctAccounts)
  for (const row of groupRows || []) {
    const cnt = cleanNonNegInt(row.cnt)
    const st = cleanStr(row.status)?.toLowerCase() || 'active'
    const prov = normalizeProviderFilter(row.provider) || 'anthropic'

    summary.total_imported += cnt
    summary.by_status[st] = (summary.by_status[st] || 0) + cnt
    if (st === 'revoked' || st === 'banned') {
      summary.dead_total += cnt
    }

    if (!summary.by_provider[prov]) {
      summary.by_provider[prov] = {
        total: 0,
        active: 0,
        dead: 0,
        unloaded: 0,
        swapped: 0,
        disabled: 0,
        deleted: 0,
        migrated: 0,
      }
    }
    const pb = summary.by_provider[prov]
    pb.total += cnt
    if (st === 'revoked' || st === 'banned') {
      pb.dead += cnt
    } else if (Object.hasOwn(pb, st)) {
      pb[st] += cnt
    }

    const inTok = cleanNonNegInt(row.input_tokens)
    const outTok = cleanNonNegInt(row.output_tokens)
    const crTok = cleanNonNegInt(row.cache_read_tokens)
    const ccTok = cleanNonNegInt(row.cache_creation_tokens)
    summary.totals.requests += cleanNonNegInt(row.requests)
    summary.totals.success_requests += cleanNonNegInt(row.success_requests)
    summary.totals.error_requests += cleanNonNegInt(row.error_requests)
    summary.totals.input_tokens += inTok
    summary.totals.output_tokens += outTok
    summary.totals.cache_read_tokens += crTok
    summary.totals.cache_creation_tokens += ccTok
    summary.totals.total_tokens += inTok + outTok + crTok + ccTok
    summary.totals.total_cost += cleanNonNegNum(row.total_cost)
    summary.totals.actual_cost += cleanNonNegNum(row.actual_cost)
    summary.totals.active_ms += cleanNonNegInt(row.active_ms)
  }
  return summary
}

function resolveLifecycleOrderBy(sort) {
  switch (
    String(sort || '')
      .trim()
      .toLowerCase()
  ) {
    case 'ended_at_desc':
      return 'ORDER BY CASE WHEN ended_at IS NULL THEN 1 ELSE 0 END ASC, ended_at DESC, loaded_at DESC, created_at DESC'
    case 'total_cost_desc':
      return 'ORDER BY total_cost DESC, loaded_at DESC, created_at DESC'
    case 'requests_desc':
      return 'ORDER BY requests DESC, loaded_at DESC, created_at DESC'
    case 'loaded_at_desc':
    default:
      return 'ORDER BY loaded_at DESC, created_at DESC'
  }
}

function buildLifecycleWhere(filters = {}, { dialect = 'sqlite', ignoreStatus = false } = {}) {
  const isPg = dialect === 'postgres'
  const where = []
  const params = []
  const ph = (val) => {
    params.push(val)
    return isPg ? `$${params.length}` : '?'
  }

  // Keep provider -> slot_id -> credential_key -> status order first for query-param parity.
  const p = normalizeProviderFilter(filters.provider)
  if (p) {
    where.push(`provider = ${ph(p)}`)
  }
  const sId = cleanStr(filters.slotId ?? filters.slot_id)
  if (sId) {
    where.push(`slot_id = ${ph(sId)}`)
  }
  const cKey = cleanStr(filters.credentialKey ?? filters.credential_key)
  if (cKey) {
    where.push(`credential_key = ${ph(cKey)}`)
  }
  if (!ignoreStatus) {
    const statuses = normalizeStatusFilter(filters.status)
    if (statuses.length === 1) {
      where.push(`status = ${ph(statuses[0])}`)
    } else if (statuses.length > 1) {
      if (isPg) {
        where.push(`status = ANY(${ph(statuses)}::text[])`)
      } else {
        const placeholders = statuses.map((st) => ph(st)).join(', ')
        where.push(`status IN (${placeholders})`)
      }
    }
  }
  const ownerId = cleanStr(filters.ownerUserId ?? filters.owner_user_id)
  if (ownerId) {
    where.push(`owner_user_id = ${ph(ownerId)}`)
  }
  const endReason = cleanStr(filters.endReason ?? filters.end_reason)
  if (endReason) {
    where.push(`LOWER(COALESCE(end_reason, '')) = ${ph(endReason.toLowerCase())}`)
  }
  const q = cleanStr(filters.q)
  if (q) {
    if (isPg) {
      const pattern = `%${escapeLikePattern(q)}%`
      const ref = ph(pattern)
      where.push(
        `(COALESCE(email, '') ILIKE ${ref} ESCAPE '\\' OR COALESCE(slot_code, '') ILIKE ${ref} ESCAPE '\\' OR COALESCE(slot_id, '') ILIKE ${ref} ESCAPE '\\' OR COALESCE(credential_key, '') ILIKE ${ref} ESCAPE '\\' OR COALESCE(end_reason, '') ILIKE ${ref} ESCAPE '\\')`,
      )
    } else {
      const pattern = `%${escapeLikePattern(q.toLowerCase())}%`
      const p1 = ph(pattern)
      const p2 = ph(pattern)
      const p3 = ph(pattern)
      const p4 = ph(pattern)
      const p5 = ph(pattern)
      where.push(
        `(LOWER(COALESCE(email, '')) LIKE ${p1} ESCAPE '\\' OR LOWER(COALESCE(slot_code, '')) LIKE ${p2} ESCAPE '\\' OR LOWER(COALESCE(slot_id, '')) LIKE ${p3} ESCAPE '\\' OR LOWER(COALESCE(credential_key, '')) LIKE ${p4} ESCAPE '\\' OR LOWER(COALESCE(end_reason, '')) LIKE ${p5} ESCAPE '\\')`,
      )
    }
  }
  const rawTimeField = cleanStr(filters.timeField ?? filters.time_field)?.toLowerCase()
  const since = cleanStr(filters.since)
  const until = cleanStr(filters.until)
  if (rawTimeField === 'active') {
    if (since) {
      where.push(`(ended_at IS NULL OR ended_at >= ${ph(since)})`)
    }
    if (until) {
      where.push(`loaded_at <= ${ph(until)}`)
    }
  } else {
    const timeCol = rawTimeField === 'ended_at' ? 'ended_at' : 'loaded_at'
    if (since) {
      where.push(`${timeCol} >= ${ph(since)}`)
    }
    if (until) {
      where.push(`${timeCol} <= ${ph(until)}`)
    }
  }

  return {
    whereSql: where.length ? ` WHERE ${where.join(' AND ')}` : '',
    params,
  }
}

function buildEventsWhere(filters = {}, { dialect = 'sqlite', ignoreEventType = false } = {}) {
  const isPg = dialect === 'postgres'
  const where = []
  const params = []
  const ph = (val) => {
    params.push(val)
    return isPg ? `$${params.length}` : '?'
  }

  const p = normalizeProviderFilter(filters.provider)
  if (p) {
    where.push(`provider = ${ph(p)}`)
  }
  const sId = cleanStr(filters.slotId ?? filters.slot_id)
  if (sId) {
    where.push(`slot_id = ${ph(sId)}`)
  }
  const lcId = cleanStr(filters.lifecycleId ?? filters.lifecycle_id)
  if (lcId) {
    where.push(`lifecycle_id = ${ph(lcId)}`)
  }
  const cKey = cleanStr(filters.credentialKey ?? filters.credential_key)
  if (cKey) {
    where.push(`credential_key = ${ph(cKey)}`)
  }
  const ownerId = cleanStr(filters.ownerUserId ?? filters.owner_user_id)
  if (ownerId) {
    where.push(`owner_user_id = ${ph(ownerId)}`)
  }
  if (!ignoreEventType) {
    const types = normalizeEventTypeFilter(filters.eventType ?? filters.event_type)
    if (types.length === 1) {
      where.push(`event_type = ${ph(types[0])}`)
    } else if (types.length > 1) {
      if (isPg) {
        where.push(`event_type = ANY(${ph(types)}::text[])`)
      } else {
        const placeholders = types.map((t) => ph(t)).join(', ')
        where.push(`event_type IN (${placeholders})`)
      }
    }
  }
  const q = cleanStr(filters.q)
  if (q) {
    if (isPg) {
      const pattern = `%${escapeLikePattern(q)}%`
      const ref = ph(pattern)
      where.push(
        `(COALESCE(email, '') ILIKE ${ref} ESCAPE '\\' OR COALESCE(slot_code, '') ILIKE ${ref} ESCAPE '\\' OR COALESCE(slot_id, '') ILIKE ${ref} ESCAPE '\\' OR COALESCE(credential_key, '') ILIKE ${ref} ESCAPE '\\' OR COALESCE(reason, '') ILIKE ${ref} ESCAPE '\\' OR COALESCE(detail, '') ILIKE ${ref} ESCAPE '\\' OR COALESCE(actor, '') ILIKE ${ref} ESCAPE '\\')`,
      )
    } else {
      const pattern = `%${escapeLikePattern(q.toLowerCase())}%`
      const p1 = ph(pattern)
      const p2 = ph(pattern)
      const p3 = ph(pattern)
      const p4 = ph(pattern)
      const p5 = ph(pattern)
      const p6 = ph(pattern)
      const p7 = ph(pattern)
      where.push(
        `(LOWER(COALESCE(email, '')) LIKE ${p1} ESCAPE '\\' OR LOWER(COALESCE(slot_code, '')) LIKE ${p2} ESCAPE '\\' OR LOWER(COALESCE(slot_id, '')) LIKE ${p3} ESCAPE '\\' OR LOWER(COALESCE(credential_key, '')) LIKE ${p4} ESCAPE '\\' OR LOWER(COALESCE(reason, '')) LIKE ${p5} ESCAPE '\\' OR LOWER(COALESCE(detail, '')) LIKE ${p6} ESCAPE '\\' OR LOWER(COALESCE(actor, '')) LIKE ${p7} ESCAPE '\\')`,
      )
    }
  }
  const since = cleanStr(filters.since)
  if (since) {
    where.push(`created_at >= ${ph(since)}`)
  }
  const until = cleanStr(filters.until)
  if (until) {
    where.push(`created_at <= ${ph(until)}`)
  }

  return {
    whereSql: where.length ? ` WHERE ${where.join(' AND ')}` : '',
    params,
  }
}

export function decodeCredentialLifecycleRow(row) {
  if (!row || !row.lifecycle_id) return null
  return {
    lifecycle_id: String(row.lifecycle_id),
    credential_key: String(row.credential_key || ''),
    provider: String(row.provider || ''),
    auth_method: cleanStr(row.auth_method) || 'oauth',
    slot_id: String(row.slot_id || ''),
    slot_code: cleanStr(row.slot_code),
    external_account_id: cleanStr(row.external_account_id),
    email: cleanStr(row.email),
    status: cleanStr(row.status) || 'active',
    loaded_at: String(row.loaded_at || ''),
    first_used_at: cleanStr(row.first_used_at),
    last_used_at: cleanStr(row.last_used_at),
    ended_at: cleanStr(row.ended_at),
    end_reason: cleanStr(row.end_reason),
    active_since: cleanStr(row.active_since),
    active_ms: cleanNonNegInt(row.active_ms),
    last_state: cleanStr(row.last_state),
    refresh_count: cleanNonNegInt(row.refresh_count),
    refresh_fail_count: cleanNonNegInt(row.refresh_fail_count),
    last_refreshed_at: cleanStr(row.last_refreshed_at),
    requests: cleanNonNegInt(row.requests),
    success_requests: cleanNonNegInt(row.success_requests),
    error_requests: cleanNonNegInt(row.error_requests),
    status_429_count: cleanNonNegInt(row.status_429_count),
    status_401_count: cleanNonNegInt(row.status_401_count),
    status_403_count: cleanNonNegInt(row.status_403_count),
    status_5xx_count: cleanNonNegInt(row.status_5xx_count),
    status_529_count: cleanNonNegInt(row.status_529_count),
    attempt_errors: cleanNonNegInt(row.attempt_errors),
    input_tokens: cleanNonNegInt(row.input_tokens),
    output_tokens: cleanNonNegInt(row.output_tokens),
    cache_read_tokens: cleanNonNegInt(row.cache_read_tokens),
    cache_creation_tokens: cleanNonNegInt(row.cache_creation_tokens),
    total_cost: cleanNonNegNum(row.total_cost),
    actual_cost: cleanNonNegNum(row.actual_cost),
    duration_ms_sum: cleanNonNegInt(row.duration_ms_sum),
    ttft_ms_sum: cleanNonNegInt(row.ttft_ms_sum),
    ttft_count: cleanNonNegInt(row.ttft_count),
    created_at: cleanStr(row.created_at) || String(row.loaded_at || ''),
    updated_at: cleanStr(row.updated_at) || String(row.loaded_at || ''),
    owner_user_id: cleanStr(row.owner_user_id),
    load_source: cleanStr(row.load_source),
    end_detail: cleanStr(row.end_detail),
    actor: cleanStr(row.actor),
    last_reason: cleanStr(row.last_reason),
    last_detail: cleanStr(row.last_detail),
  }
}

export function normalizeCredentialLifecycleRecord(record, nowIso = new Date().toISOString()) {
  if (!record || typeof record !== 'object') return null
  const lifecycleId = cleanStr(record.lifecycle_id ?? record.lifecycleId)
  const credentialKey = cleanStr(record.credential_key ?? record.credentialKey)
  const provider = normalizeProviderFilter(record.provider)
  const slotId = cleanStr(record.slot_id ?? record.slotId)
  const loadedAt = cleanStr(record.loaded_at ?? record.loadedAt) || nowIso
  if (!lifecycleId || !credentialKey || !provider || !slotId) return null
  return {
    lifecycle_id: lifecycleId,
    credential_key: credentialKey,
    provider,
    auth_method: cleanStr(record.auth_method ?? record.authMethod) || 'oauth',
    slot_id: slotId,
    slot_code: cleanStr(record.slot_code ?? record.slotCode),
    external_account_id: cleanStr(record.external_account_id ?? record.externalAccountId),
    email: cleanStr(record.email),
    status: cleanStr(record.status)?.toLowerCase() || 'active',
    loaded_at: loadedAt,
    first_used_at: cleanStr(record.first_used_at ?? record.firstUsedAt),
    last_used_at: cleanStr(record.last_used_at ?? record.lastUsedAt),
    ended_at: cleanStr(record.ended_at ?? record.endedAt),
    end_reason: cleanStr(record.end_reason ?? record.endReason),
    active_since: cleanStr(record.active_since ?? record.activeSince),
    active_ms: cleanNonNegInt(record.active_ms ?? record.activeMs),
    last_state: cleanStr(record.last_state ?? record.lastState),
    last_reason: cleanStr(record.last_reason ?? record.lastReason),
    last_detail: sanitizeLifecycleDetail(record.last_detail ?? record.lastDetail),
    refresh_count: cleanNonNegInt(record.refresh_count ?? record.refreshCount),
    refresh_fail_count: cleanNonNegInt(record.refresh_fail_count ?? record.refreshFailCount),
    last_refreshed_at: cleanStr(record.last_refreshed_at ?? record.lastRefreshedAt),
    requests: cleanNonNegInt(record.requests),
    success_requests: cleanNonNegInt(record.success_requests ?? record.successRequests),
    error_requests: cleanNonNegInt(record.error_requests ?? record.errorRequests),
    status_429_count: cleanNonNegInt(record.status_429_count ?? record.status429Count),
    status_401_count: cleanNonNegInt(record.status_401_count ?? record.status401Count),
    status_403_count: cleanNonNegInt(record.status_403_count ?? record.status403Count),
    status_5xx_count: cleanNonNegInt(record.status_5xx_count ?? record.status5xxCount),
    status_529_count: cleanNonNegInt(record.status_529_count ?? record.status529Count),
    attempt_errors: cleanNonNegInt(record.attempt_errors ?? record.attemptErrors),
    input_tokens: cleanNonNegInt(record.input_tokens ?? record.inputTokens),
    output_tokens: cleanNonNegInt(record.output_tokens ?? record.outputTokens),
    cache_read_tokens: cleanNonNegInt(record.cache_read_tokens ?? record.cacheReadTokens),
    cache_creation_tokens: cleanNonNegInt(record.cache_creation_tokens ?? record.cacheCreationTokens),
    total_cost: cleanNonNegNum(record.total_cost ?? record.totalCost),
    actual_cost: cleanNonNegNum(record.actual_cost ?? record.actualCost),
    duration_ms_sum: cleanNonNegInt(record.duration_ms_sum ?? record.durationMsSum),
    ttft_ms_sum: cleanNonNegInt(record.ttft_ms_sum ?? record.ttftMsSum),
    ttft_count: cleanNonNegInt(record.ttft_count ?? record.ttftCount),
    created_at: cleanStr(record.created_at ?? record.createdAt) || loadedAt,
    updated_at: cleanStr(record.updated_at ?? record.updatedAt) || nowIso,
    owner_user_id: cleanStr(record.owner_user_id ?? record.ownerUserId),
    load_source: cleanStr(record.load_source ?? record.loadSource),
    end_detail: sanitizeLifecycleDetail(record.end_detail ?? record.endDetail),
    actor: cleanStr(record.actor),
  }
}

export function decodeCredentialLifecycleEventRow(row) {
  if (!row || !row.event_id) return null
  const metaJson = cleanStr(row.meta_json)
  return {
    event_id: String(row.event_id),
    idempotency_key: cleanStr(row.idempotency_key),
    lifecycle_id: cleanStr(row.lifecycle_id),
    credential_key: cleanStr(row.credential_key),
    provider: String(row.provider || ''),
    slot_id: String(row.slot_id || ''),
    slot_code: cleanStr(row.slot_code),
    email: cleanStr(row.email),
    owner_user_id: cleanStr(row.owner_user_id),
    event_type: String(row.event_type || ''),
    reason: cleanStr(row.reason),
    detail: cleanStr(row.detail),
    actor: cleanStr(row.actor) || 'system',
    meta: parseMetaJson(metaJson),
    meta_json: metaJson,
    created_at: String(row.created_at || ''),
  }
}

export function normalizeCredentialLifecycleEvent(event, nowIso = new Date().toISOString()) {
  if (!event || typeof event !== 'object') return null
  const provider = normalizeProviderFilter(event.provider)
  const slotId = cleanStr(event.slot_id ?? event.slotId)
  const eventType = cleanStr(event.event_type ?? event.eventType)?.toLowerCase()
  if (!provider || !slotId || !eventType) return null
  const createdAt = cleanStr(event.created_at ?? event.createdAt ?? event.at) || nowIso
  const metaJson = serializeMetaJson(event.meta, event.meta_json ?? event.metaJson)
  return {
    event_id: cleanStr(event.event_id ?? event.eventId) || crypto.randomUUID(),
    idempotency_key: cleanStr(event.idempotency_key ?? event.idempotencyKey),
    lifecycle_id: cleanStr(event.lifecycle_id ?? event.lifecycleId),
    credential_key: cleanStr(event.credential_key ?? event.credentialKey),
    provider,
    slot_id: slotId,
    slot_code: cleanStr(event.slot_code ?? event.slotCode),
    email: cleanStr(event.email),
    owner_user_id: cleanStr(event.owner_user_id ?? event.ownerUserId),
    event_type: eventType,
    reason: cleanStr(event.reason),
    detail: sanitizeLifecycleDetail(event.detail),
    actor: cleanStr(event.actor) || 'system',
    meta_json: metaJson,
    meta: parseMetaJson(metaJson),
    created_at: createdAt,
  }
}

export function normalizeCredentialLifecycleDelta(delta, nowIso = new Date().toISOString()) {
  if (!delta || typeof delta !== 'object') return null
  const lifecycleId = cleanStr(delta.lifecycle_id ?? delta.lifecycleId)
  if (!lifecycleId) return null
  return {
    lifecycle_id: lifecycleId,
    active_ms_delta: cleanNonNegInt(delta.active_ms_delta ?? delta.activeMsDelta),
    refresh_count: cleanNonNegInt(delta.refresh_count ?? delta.refreshCount),
    refresh_fail_count: cleanNonNegInt(delta.refresh_fail_count ?? delta.refreshFailCount),
    last_refreshed_at: cleanStr(delta.last_refreshed_at ?? delta.lastRefreshedAt),
    first_used_at: cleanStr(delta.first_used_at ?? delta.firstUsedAt),
    last_used_at: cleanStr(delta.last_used_at ?? delta.lastUsedAt),
    requests: cleanNonNegInt(delta.requests),
    success_requests: cleanNonNegInt(delta.success_requests ?? delta.successRequests),
    error_requests: cleanNonNegInt(delta.error_requests ?? delta.errorRequests),
    status_429_count: cleanNonNegInt(delta.status_429_count ?? delta.status429Count),
    status_401_count: cleanNonNegInt(delta.status_401_count ?? delta.status401Count),
    status_403_count: cleanNonNegInt(delta.status_403_count ?? delta.status403Count),
    status_5xx_count: cleanNonNegInt(delta.status_5xx_count ?? delta.status5xxCount),
    status_529_count: cleanNonNegInt(delta.status_529_count ?? delta.status529Count),
    attempt_errors: cleanNonNegInt(delta.attempt_errors ?? delta.attemptErrors),
    input_tokens: cleanNonNegInt(delta.input_tokens ?? delta.inputTokens),
    output_tokens: cleanNonNegInt(delta.output_tokens ?? delta.outputTokens),
    cache_read_tokens: cleanNonNegInt(delta.cache_read_tokens ?? delta.cacheReadTokens),
    cache_creation_tokens: cleanNonNegInt(delta.cache_creation_tokens ?? delta.cacheCreationTokens),
    total_cost: cleanNonNegNum(delta.total_cost ?? delta.totalCost),
    actual_cost: cleanNonNegNum(delta.actual_cost ?? delta.actualCost),
    duration_ms_sum: cleanNonNegInt(delta.duration_ms_sum ?? delta.durationMsSum),
    ttft_ms_sum: cleanNonNegInt(delta.ttft_ms_sum ?? delta.ttftMsSum),
    ttft_count: cleanNonNegInt(delta.ttft_count ?? delta.ttftCount),
    updated_at: cleanStr(delta.updated_at ?? delta.updatedAt) || nowIso,
  }
}

function mergeDeltas(deltas, nowIso = new Date().toISOString()) {
  const byId = new Map()
  for (const raw of deltas || []) {
    const d = normalizeCredentialLifecycleDelta(raw, nowIso)
    if (!d) continue
    const prev = byId.get(d.lifecycle_id)
    if (!prev) {
      byId.set(d.lifecycle_id, d)
      continue
    }
    prev.active_ms_delta += d.active_ms_delta
    prev.refresh_count += d.refresh_count
    prev.refresh_fail_count += d.refresh_fail_count
    if (d.last_refreshed_at && (!prev.last_refreshed_at || d.last_refreshed_at > prev.last_refreshed_at)) {
      prev.last_refreshed_at = d.last_refreshed_at
    }
    if (d.first_used_at && (!prev.first_used_at || d.first_used_at < prev.first_used_at)) {
      prev.first_used_at = d.first_used_at
    }
    if (d.last_used_at && (!prev.last_used_at || d.last_used_at > prev.last_used_at)) {
      prev.last_used_at = d.last_used_at
    }
    prev.requests += d.requests
    prev.success_requests += d.success_requests
    prev.error_requests += d.error_requests
    prev.status_429_count += d.status_429_count
    prev.status_401_count += d.status_401_count
    prev.status_403_count += d.status_403_count
    prev.status_5xx_count += d.status_5xx_count
    prev.status_529_count += d.status_529_count
    prev.attempt_errors += d.attempt_errors
    prev.input_tokens += d.input_tokens
    prev.output_tokens += d.output_tokens
    prev.cache_read_tokens += d.cache_read_tokens
    prev.cache_creation_tokens += d.cache_creation_tokens
    prev.total_cost += d.total_cost
    prev.actual_cost += d.actual_cost
    prev.duration_ms_sum += d.duration_ms_sum
    prev.ttft_ms_sum += d.ttft_ms_sum
    prev.ttft_count += d.ttft_count
    if (d.updated_at > prev.updated_at) prev.updated_at = d.updated_at
  }
  return [...byId.values()]
}

function dedupeNormalizedEvents(events = [], nowIso = new Date().toISOString()) {
  const out = []
  const seenEventIds = new Set()
  const seenIdempotencyKeys = new Set()
  for (const raw of events || []) {
    const norm = normalizeCredentialLifecycleEvent(raw, nowIso)
    if (!norm) continue
    if (seenEventIds.has(norm.event_id)) continue
    if (norm.idempotency_key && seenIdempotencyKeys.has(norm.idempotency_key)) continue
    seenEventIds.add(norm.event_id)
    if (norm.idempotency_key) seenIdempotencyKeys.add(norm.idempotency_key)
    out.push(norm)
  }
  return out
}

function recordToOrderedParams(norm) {
  return [
    norm.lifecycle_id,
    norm.credential_key,
    norm.provider,
    norm.auth_method,
    norm.slot_id,
    norm.slot_code,
    norm.external_account_id,
    norm.email,
    norm.status,
    norm.loaded_at,
    norm.first_used_at,
    norm.last_used_at,
    norm.ended_at,
    norm.end_reason,
    norm.active_since,
    norm.active_ms,
    norm.last_state,
    norm.refresh_count,
    norm.refresh_fail_count,
    norm.last_refreshed_at,
    norm.requests,
    norm.success_requests,
    norm.error_requests,
    norm.status_429_count,
    norm.status_401_count,
    norm.status_403_count,
    norm.status_5xx_count,
    norm.status_529_count,
    norm.attempt_errors,
    norm.input_tokens,
    norm.output_tokens,
    norm.cache_read_tokens,
    norm.cache_creation_tokens,
    norm.total_cost,
    norm.actual_cost,
    norm.duration_ms_sum,
    norm.ttft_ms_sum,
    norm.ttft_count,
    norm.created_at,
    norm.updated_at,
    norm.owner_user_id,
    norm.load_source,
    norm.end_detail,
    norm.actor,
    norm.last_reason,
    norm.last_detail,
  ]
}

function eventToOrderedParams(norm) {
  return [
    norm.event_id,
    norm.idempotency_key,
    norm.lifecycle_id,
    norm.credential_key,
    norm.provider,
    norm.slot_id,
    norm.slot_code,
    norm.email,
    norm.owner_user_id,
    norm.event_type,
    norm.reason,
    norm.detail,
    norm.actor,
    norm.meta_json,
    norm.created_at,
  ]
}

function deltaToSqliteParams(d) {
  const lr = d.last_refreshed_at || ''
  const fu = d.first_used_at || ''
  const lu = d.last_used_at || ''
  return [
    d.active_ms_delta,
    d.refresh_count,
    d.refresh_fail_count,
    lr,
    lr,
    lr,
    fu,
    fu,
    fu,
    lu,
    lu,
    lu,
    d.requests,
    d.success_requests,
    d.error_requests,
    d.status_429_count,
    d.status_401_count,
    d.status_403_count,
    d.status_5xx_count,
    d.status_529_count,
    d.attempt_errors,
    d.input_tokens,
    d.output_tokens,
    d.cache_read_tokens,
    d.cache_creation_tokens,
    d.total_cost,
    d.actual_cost,
    d.duration_ms_sum,
    d.ttft_ms_sum,
    d.ttft_count,
    d.updated_at,
    d.lifecycle_id,
  ]
}

function decodeAggregateRow(credentialKey, row) {
  if (!row || !Number(row.lifecycles_count)) return null
  const inputTokens = cleanNonNegInt(row.input_tokens)
  const outputTokens = cleanNonNegInt(row.output_tokens)
  const cacheReadTokens = cleanNonNegInt(row.cache_read_tokens)
  const cacheCreationTokens = cleanNonNegInt(row.cache_creation_tokens)
  const requests = cleanNonNegInt(row.requests)
  const durationMsSum = cleanNonNegInt(row.duration_ms_sum)
  const ttftMsSum = cleanNonNegInt(row.ttft_ms_sum)
  const ttftCount = cleanNonNegInt(row.ttft_count)
  return {
    credential_key: credentialKey,
    lifecycles_count: cleanNonNegInt(row.lifecycles_count),
    first_loaded_at: cleanStr(row.first_loaded_at),
    last_loaded_at: cleanStr(row.last_loaded_at),
    first_used_at: cleanStr(row.first_used_at),
    last_used_at: cleanStr(row.last_used_at),
    active_ms: cleanNonNegInt(row.active_ms),
    refresh_count: cleanNonNegInt(row.refresh_count),
    refresh_fail_count: cleanNonNegInt(row.refresh_fail_count),
    requests,
    success_requests: cleanNonNegInt(row.success_requests),
    error_requests: cleanNonNegInt(row.error_requests),
    status_429_count: cleanNonNegInt(row.status_429_count),
    status_401_count: cleanNonNegInt(row.status_401_count),
    status_403_count: cleanNonNegInt(row.status_403_count),
    status_5xx_count: cleanNonNegInt(row.status_5xx_count),
    status_529_count: cleanNonNegInt(row.status_529_count),
    attempt_errors: cleanNonNegInt(row.attempt_errors),
    input_tokens: inputTokens,
    output_tokens: outputTokens,
    cache_read_tokens: cacheReadTokens,
    cache_creation_tokens: cacheCreationTokens,
    total_tokens: inputTokens + outputTokens + cacheReadTokens + cacheCreationTokens,
    total_cost: cleanNonNegNum(row.total_cost),
    actual_cost: cleanNonNegNum(row.actual_cost),
    duration_ms_sum: durationMsSum,
    ttft_ms_sum: ttftMsSum,
    ttft_count: ttftCount,
    avg_duration_ms: requests > 0 ? Math.round(durationMsSum / requests) : 0,
    avg_ttft_ms: ttftCount > 0 ? Math.round(ttftMsSum / ttftCount) : 0,
  }
}

/**
 * Fixed-parameter PostgreSQL `UNNEST` batch structural upsert (`0 Atomics.wait`).
 * Inserts new lifecycles and updates structural metadata/state on existing ones
 * without touching accumulated counters.
 * @param {import('pg').Pool|null} pgPool
 * @param {object[]} records
 * @returns {Promise<number>}
 */
export async function upsertCredentialLifecyclesBatchPgAsync(pgPool, records = []) {
  if (!pgPool || typeof pgPool.query !== 'function') return 0
  const byId = new Map()
  const nowIso = new Date().toISOString()
  for (const rec of records || []) {
    const norm = normalizeCredentialLifecycleRecord(rec, nowIso)
    if (norm) byId.set(norm.lifecycle_id, norm)
  }
  if (!byId.size) return 0
  const cols = Array.from({ length: 46 }, () => [])
  for (const norm of byId.values()) {
    const ordered = recordToOrderedParams(norm)
    for (let i = 0; i < 46; i += 1) cols[i].push(ordered[i])
  }
  await pgPool.query(PG_UNNEST_UPSERT_STRUCTURAL_SQL, cols)
  return byId.size
}

/**
 * Fixed-parameter PostgreSQL `UNNEST` batch additive delta flush (`0 Atomics.wait`).
 * Merges duplicate `lifecycle_id` entries before issuing a single batched UPDATE.
 * @param {import('pg').Pool|null} pgPool
 * @param {object[]} deltas
 * @returns {Promise<number>}
 */
export async function applyCredentialLifecycleDeltasPgAsync(pgPool, deltas = []) {
  if (!pgPool || typeof pgPool.query !== 'function') return 0
  const merged = mergeDeltas(deltas)
  if (!merged.length) return 0
  const cols = Array.from({ length: 26 }, () => [])
  for (const d of merged) {
    cols[0].push(d.lifecycle_id)
    cols[1].push(d.active_ms_delta)
    cols[2].push(d.refresh_count)
    cols[3].push(d.refresh_fail_count)
    cols[4].push(d.last_refreshed_at)
    cols[5].push(d.first_used_at)
    cols[6].push(d.last_used_at)
    cols[7].push(d.requests)
    cols[8].push(d.success_requests)
    cols[9].push(d.error_requests)
    cols[10].push(d.status_429_count)
    cols[11].push(d.status_401_count)
    cols[12].push(d.status_403_count)
    cols[13].push(d.status_5xx_count)
    cols[14].push(d.status_529_count)
    cols[15].push(d.attempt_errors)
    cols[16].push(d.input_tokens)
    cols[17].push(d.output_tokens)
    cols[18].push(d.cache_read_tokens)
    cols[19].push(d.cache_creation_tokens)
    cols[20].push(d.total_cost)
    cols[21].push(d.actual_cost)
    cols[22].push(d.duration_ms_sum)
    cols[23].push(d.ttft_ms_sum)
    cols[24].push(d.ttft_count)
    cols[25].push(d.updated_at)
  }
  await pgPool.query(PG_UNNEST_APPLY_DELTAS_SQL, cols)
  return merged.length
}

/**
 * Fixed-parameter PostgreSQL `UNNEST` batch insert for `credential_lifecycle_events`
 * with `ON CONFLICT DO NOTHING` deduplication on `event_id` and `idempotency_key`.
 * @param {import('pg').Pool|null} pgPool
 * @param {object[]} events
 * @returns {Promise<number>}
 */
export async function insertCredentialLifecycleEventsBatchPgAsync(pgPool, events = []) {
  if (!pgPool || typeof pgPool.query !== 'function') return 0
  const list = dedupeNormalizedEvents(events)
  if (!list.length) return 0
  const cols = Array.from({ length: 15 }, () => [])
  for (const norm of list) {
    const ordered = eventToOrderedParams(norm)
    for (let i = 0; i < 15; i += 1) cols[i].push(ordered[i])
  }
  const res = await pgPool.query(PG_UNNEST_INSERT_EVENTS_SQL, cols)
  return Number.isFinite(Number(res?.rowCount)) ? Number(res.rowCount) : list.length
}

/**
 * Async PostgreSQL loader for all active credential lifecycles (`0 Atomics.wait`).
 */
export async function listActiveCredentialLifecyclesPgAsync(pgPool, { provider = null } = {}) {
  if (!pgPool || typeof pgPool.query !== 'function') return []
  const params = []
  let where = "status = 'active'"
  const p = normalizeProviderFilter(provider)
  if (p) {
    params.push(p)
    where += ` AND provider = $${params.length}`
  }
  const res = await pgPool.query(
    `SELECT ${SELECT_COLS} FROM credential_lifecycles WHERE ${where} ORDER BY loaded_at DESC, created_at DESC`,
    params,
  )
  return (res?.rows || []).map(decodeCredentialLifecycleRow).filter(Boolean)
}

/**
 * Async PostgreSQL batch lookup of the latest active lifecycle per `slot_id`
 * (`0 Atomics.wait`). Uses `DISTINCT ON (slot_id)` matching `getActiveBySlot()`
 * ordering (`loaded_at DESC, created_at DESC`).
 * @param {import('pg').Pool|null} pgPool
 * @param {string[]} slotIds
 * @returns {Promise<Map<string, object>>}
 */
export async function listActiveCredentialLifecyclesBySlotsPgAsync(pgPool, slotIds = []) {
  const map = new Map()
  if (!pgPool || typeof pgPool.query !== 'function') return map
  const cleaned = [...new Set((slotIds || []).map((v) => cleanStr(v)).filter(Boolean))]
  if (!cleaned.length) return map
  const res = await pgPool.query(
    `SELECT DISTINCT ON (slot_id) ${SELECT_COLS}
     FROM credential_lifecycles
     WHERE slot_id = ANY($1::text[]) AND status = 'active'
     ORDER BY slot_id ASC, loaded_at DESC, created_at DESC`,
    [cleaned],
  )
  for (const row of res?.rows || []) {
    const decoded = decodeCredentialLifecycleRow(row)
    if (decoded && !map.has(decoded.slot_id)) {
      map.set(decoded.slot_id, decoded)
    }
  }
  return map
}

export async function listSlotCredentialLifecyclesPgAsync(
  pgPool,
  slotId,
  { includeActive = true, limit = 50, offset = 0 } = {},
) {
  if (!pgPool || typeof pgPool.query !== 'function' || !slotId) return []
  const lim = clampLimit(limit)
  const off = clampOffset(offset)
  const sql = includeActive
    ? `SELECT ${SELECT_COLS} FROM credential_lifecycles WHERE slot_id = $1 ORDER BY loaded_at DESC, created_at DESC LIMIT $2 OFFSET $3`
    : `SELECT ${SELECT_COLS} FROM credential_lifecycles WHERE slot_id = $1 AND status <> 'active' ORDER BY loaded_at DESC, created_at DESC LIMIT $2 OFFSET $3`
  const res = await pgPool.query(sql, [String(slotId), lim, off])
  return (res?.rows || []).map(decodeCredentialLifecycleRow).filter(Boolean)
}

export async function aggregateCredentialKeyPgAsync(pgPool, credentialKey) {
  if (!pgPool || typeof pgPool.query !== 'function' || !credentialKey) return null
  const res = await pgPool.query(
    `SELECT ${AGGREGATE_BY_KEY_COLS} FROM credential_lifecycles WHERE credential_key = $1`,
    [String(credentialKey)],
  )
  return decodeAggregateRow(String(credentialKey), res?.rows?.[0] || null)
}

export async function listCredentialLifecyclesPgAsync(pgPool, filters = {}) {
  if (!pgPool || typeof pgPool.query !== 'function') return { items: [], total: 0 }
  const { whereSql, params } = buildLifecycleWhere(filters, { dialect: 'postgres', ignoreStatus: false })
  const countRes = await pgPool.query(`SELECT COUNT(*) AS c FROM credential_lifecycles${whereSql}`, params)
  const total = Number(countRes?.rows?.[0]?.c) || 0
  const lim = clampLimit(filters.limit, 100, 500)
  const off = clampOffset(filters.offset)
  const orderBy = resolveLifecycleOrderBy(filters.sort)
  const listRes = await pgPool.query(
    `SELECT ${SELECT_COLS} FROM credential_lifecycles${whereSql} ${orderBy} LIMIT $${params.length + 1} OFFSET $${params.length + 2}`,
    [...params, lim, off],
  )
  return {
    items: (listRes?.rows || []).map(decodeCredentialLifecycleRow).filter(Boolean),
    total,
  }
}

export const queryCredentialLifecyclesPgAsync = listCredentialLifecyclesPgAsync

export async function summarizeCredentialLifecyclesPgAsync(pgPool, filters = {}) {
  if (!pgPool || typeof pgPool.query !== 'function') return createEmptyLifecycleSummary()
  const { whereSql, params } = buildLifecycleWhere(filters, { dialect: 'postgres', ignoreStatus: true })
  const [groupRes, distinctRes] = await Promise.all([
    pgPool.query(
      `SELECT ${SUMMARY_GROUP_COLS} FROM credential_lifecycles${whereSql} GROUP BY provider, status`,
      params,
    ),
    pgPool.query(
      `SELECT COUNT(DISTINCT credential_key) AS distinct_accounts FROM credential_lifecycles${whereSql}`,
      params,
    ),
  ])
  const distinctAccounts = Number(distinctRes?.rows?.[0]?.distinct_accounts) || 0
  return reduceSummaryRows(groupRes?.rows || [], distinctAccounts)
}

export async function queryCredentialLifecycleEventsPgAsync(pgPool, filters = {}) {
  if (!pgPool || typeof pgPool.query !== 'function') return { items: [], total: 0, by_event_type: {} }
  const { whereSql, params } = buildEventsWhere(filters, { dialect: 'postgres', ignoreEventType: false })
  const { whereSql: typeWhereSql, params: typeParams } = buildEventsWhere(filters, {
    dialect: 'postgres',
    ignoreEventType: true,
  })
  const lim = clampLimit(filters.limit, 50, 500)
  const off = clampOffset(filters.offset)
  const [countRes, listRes, typeRes] = await Promise.all([
    pgPool.query(`SELECT COUNT(*) AS c FROM credential_lifecycle_events${whereSql}`, params),
    pgPool.query(
      `SELECT ${EVENT_SELECT_COLS} FROM credential_lifecycle_events${whereSql} ORDER BY created_at DESC, event_id DESC LIMIT $${params.length + 1} OFFSET $${params.length + 2}`,
      [...params, lim, off],
    ),
    pgPool.query(
      `SELECT event_type, COUNT(*) AS cnt FROM credential_lifecycle_events${typeWhereSql} GROUP BY event_type`,
      typeParams,
    ),
  ])
  const byEventType = {}
  for (const row of typeRes?.rows || []) {
    const t = cleanStr(row.event_type)?.toLowerCase()
    if (t) byEventType[t] = cleanNonNegInt(row.cnt)
  }
  return {
    items: (listRes?.rows || []).map(decodeCredentialLifecycleEventRow).filter(Boolean),
    total: Number(countRes?.rows?.[0]?.c) || 0,
    by_event_type: byEventType,
  }
}

/**
 * Best-effort idempotent backfill of `owner_user_id` on historical PostgreSQL
 * `credential_lifecycles` rows from live `vms` and `gemini_environment_owners`.
 * Safe on empty or partial test schemas.
 */
export async function backfillMissingOwnerUserIdsPgAsync(pgPool) {
  if (!pgPool || typeof pgPool.query !== 'function') return { vmsUpdated: 0, geminiUpdated: 0, totalUpdated: 0 }
  let vmsUpdated = 0
  let geminiUpdated = 0
  try {
    const res = await pgPool.query(
      `UPDATE credential_lifecycles AS c
       SET owner_user_id = v.owner_user_id
       FROM vms AS v
       WHERE (c.owner_user_id IS NULL OR c.owner_user_id = '')
         AND v.id = c.slot_id
         AND v.owner_user_id IS NOT NULL
         AND v.owner_user_id <> ''`,
    )
    vmsUpdated = cleanNonNegInt(res?.rowCount)
  } catch {}
  try {
    const res = await pgPool.query(
      `UPDATE credential_lifecycles AS c
       SET owner_user_id = g.owner_user_id
       FROM gemini_environment_owners AS g
       WHERE (c.owner_user_id IS NULL OR c.owner_user_id = '')
         AND c.provider = 'gemini'
         AND ('gemini:' || g.env_id = c.slot_id OR g.env_id = c.slot_id)
         AND g.owner_user_id IS NOT NULL
         AND g.owner_user_id <> ''`,
    )
    geminiUpdated = cleanNonNegInt(res?.rowCount)
  } catch {}
  return { vmsUpdated, geminiUpdated, totalUpdated: vmsUpdated + geminiUpdated }
}

export class CredentialLifecyclesRepo {
  constructor(db = getDb()) {
    this.db = db
    this._get = db.prepare(`SELECT ${SELECT_COLS} FROM credential_lifecycles WHERE lifecycle_id = ?`)
    this._activeBySlot = db.prepare(
      `SELECT ${SELECT_COLS} FROM credential_lifecycles WHERE slot_id = ? AND status = 'active' ORDER BY loaded_at DESC, created_at DESC LIMIT 1`,
    )
    this._listActiveAll = db.prepare(
      `SELECT ${SELECT_COLS} FROM credential_lifecycles WHERE status = 'active' ORDER BY loaded_at DESC, created_at DESC`,
    )
    this._listActiveProvider = db.prepare(
      `SELECT ${SELECT_COLS} FROM credential_lifecycles WHERE status = 'active' AND provider = ? ORDER BY loaded_at DESC, created_at DESC`,
    )
    this._listBySlotAll = db.prepare(
      `SELECT ${SELECT_COLS} FROM credential_lifecycles WHERE slot_id = ? ORDER BY loaded_at DESC, created_at DESC LIMIT ? OFFSET ?`,
    )
    this._listBySlotHistory = db.prepare(
      `SELECT ${SELECT_COLS} FROM credential_lifecycles WHERE slot_id = ? AND status <> 'active' ORDER BY loaded_at DESC, created_at DESC LIMIT ? OFFSET ?`,
    )
    this._listByKey = db.prepare(
      `SELECT ${SELECT_COLS} FROM credential_lifecycles WHERE credential_key = ? ORDER BY loaded_at DESC, created_at DESC LIMIT ? OFFSET ?`,
    )
    this._aggByKey = db.prepare(`SELECT ${AGGREGATE_BY_KEY_COLS} FROM credential_lifecycles WHERE credential_key = ?`)
    this._upsertStructural = db.prepare(SQLITE_UPSERT_STRUCTURAL_SQL)
    this._applyDelta = db.prepare(SQLITE_APPLY_DELTA_SQL)
    try {
      this._insertEvent = db.prepare(SQLITE_INSERT_EVENT_SQL)
    } catch {
      this._insertEvent = null
    }
  }

  get(lifecycleId) {
    if (!lifecycleId) return null
    return decodeCredentialLifecycleRow(this._get.get(String(lifecycleId)))
  }

  getActiveBySlot(slotId) {
    if (!slotId) return null
    return decodeCredentialLifecycleRow(this._activeBySlot.get(String(slotId)))
  }

  listActive({ provider = null } = {}) {
    const p = normalizeProviderFilter(provider)
    const rows = p ? this._listActiveProvider.all(p) : this._listActiveAll.all()
    return rows.map(decodeCredentialLifecycleRow).filter(Boolean)
  }

  listBySlot(slotId, { includeActive = true, limit = 50, offset = 0 } = {}) {
    if (!slotId) return []
    const stmt = includeActive ? this._listBySlotAll : this._listBySlotHistory
    return stmt
      .all(String(slotId), clampLimit(limit), clampOffset(offset))
      .map(decodeCredentialLifecycleRow)
      .filter(Boolean)
  }

  listByCredentialKey(credentialKey, { limit = 50, offset = 0 } = {}) {
    if (!credentialKey) return []
    return this._listByKey
      .all(String(credentialKey), clampLimit(limit), clampOffset(offset))
      .map(decodeCredentialLifecycleRow)
      .filter(Boolean)
  }

  aggregateByCredentialKey(credentialKey) {
    if (!credentialKey) return null
    return decodeAggregateRow(String(credentialKey), this._aggByKey.get(String(credentialKey)))
  }

  queryLifecycles(filters = {}) {
    const dialect = this.db?.engine === 'postgres' ? 'postgres' : 'sqlite'
    // Note: PgSyncDb translates `?` placeholders automatically, so use sqlite `?` syntax on sync db.
    const { whereSql, params } = buildLifecycleWhere(filters, { dialect: 'sqlite', ignoreStatus: false })
    const total =
      Number(this.db.prepare(`SELECT COUNT(*) AS c FROM credential_lifecycles${whereSql}`).get(...params)?.c) || 0
    const lim = clampLimit(filters.limit, 100, 500)
    const off = clampOffset(filters.offset)
    const orderBy = resolveLifecycleOrderBy(filters.sort)
    const items = this.db
      .prepare(`SELECT ${SELECT_COLS} FROM credential_lifecycles${whereSql} ${orderBy} LIMIT ? OFFSET ?`)
      .all(...params, lim, off)
      .map(decodeCredentialLifecycleRow)
      .filter(Boolean)
    void dialect
    return { items, total }
  }

  list(filters = {}) {
    return this.queryLifecycles(filters)
  }

  summarizeLifecycles(filters = {}) {
    const { whereSql, params } = buildLifecycleWhere(filters, { dialect: 'sqlite', ignoreStatus: true })
    const groupRows = this.db
      .prepare(`SELECT ${SUMMARY_GROUP_COLS} FROM credential_lifecycles${whereSql} GROUP BY provider, status`)
      .all(...params)
    const distinctRow = this.db
      .prepare(`SELECT COUNT(DISTINCT credential_key) AS distinct_accounts FROM credential_lifecycles${whereSql}`)
      .get(...params)
    return reduceSummaryRows(groupRows, distinctRow?.distinct_accounts)
  }

  insertEvent(event) {
    if (!this._insertEvent) return false
    const norm = normalizeCredentialLifecycleEvent(event)
    if (!norm) return false
    const res = this._insertEvent.run(...eventToOrderedParams(norm))
    return Number(res?.changes || 0) > 0
  }

  insertEventsBatch(events = []) {
    if (!this._insertEvent) return 0
    const list = dedupeNormalizedEvents(events)
    if (!list.length) return 0
    let inserted = 0
    withTransaction(this.db, () => {
      for (const norm of list) {
        const res = this._insertEvent.run(...eventToOrderedParams(norm))
        if (Number(res?.changes || 0) > 0) inserted += 1
      }
    })
    return inserted
  }

  queryEvents(filters = {}) {
    const { whereSql, params } = buildEventsWhere(filters, { dialect: 'sqlite', ignoreEventType: false })
    const { whereSql: typeWhereSql, params: typeParams } = buildEventsWhere(filters, {
      dialect: 'sqlite',
      ignoreEventType: true,
    })
    const total =
      Number(this.db.prepare(`SELECT COUNT(*) AS c FROM credential_lifecycle_events${whereSql}`).get(...params)?.c) || 0
    const lim = clampLimit(filters.limit, 50, 500)
    const off = clampOffset(filters.offset)
    const items = this.db
      .prepare(
        `SELECT ${EVENT_SELECT_COLS} FROM credential_lifecycle_events${whereSql} ORDER BY created_at DESC, event_id DESC LIMIT ? OFFSET ?`,
      )
      .all(...params, lim, off)
      .map(decodeCredentialLifecycleEventRow)
      .filter(Boolean)
    const typeRows = this.db
      .prepare(`SELECT event_type, COUNT(*) AS cnt FROM credential_lifecycle_events${typeWhereSql} GROUP BY event_type`)
      .all(...typeParams)
    const byEventType = {}
    for (const row of typeRows) {
      const t = cleanStr(row.event_type)?.toLowerCase()
      if (t) byEventType[t] = cleanNonNegInt(row.cnt)
    }
    return { items, total, by_event_type: byEventType }
  }

  /**
   * Best-effort idempotent backfill of `owner_user_id` on historical SQLite
   * `credential_lifecycles` rows from live `vms` and `gemini_environment_owners`.
   * Safe on empty or partial test schemas.
   */
  backfillMissingOwnerUserIds() {
    let vmsUpdated = 0
    let geminiUpdated = 0
    try {
      const res = this.db
        .prepare(
          `UPDATE credential_lifecycles
           SET owner_user_id = (
             SELECT v.owner_user_id FROM vms v
             WHERE v.id = credential_lifecycles.slot_id
             LIMIT 1
           )
           WHERE (owner_user_id IS NULL OR owner_user_id = '')
             AND EXISTS (
               SELECT 1 FROM vms v
               WHERE v.id = credential_lifecycles.slot_id
                 AND v.owner_user_id IS NOT NULL
                 AND v.owner_user_id <> ''
             )`,
        )
        .run()
      vmsUpdated = cleanNonNegInt(res?.changes)
    } catch {}
    try {
      const res = this.db
        .prepare(
          `UPDATE credential_lifecycles
           SET owner_user_id = (
             SELECT g.owner_user_id FROM gemini_environment_owners g
             WHERE ('gemini:' || g.env_id = credential_lifecycles.slot_id OR g.env_id = credential_lifecycles.slot_id)
             LIMIT 1
           )
           WHERE (owner_user_id IS NULL OR owner_user_id = '')
             AND provider = 'gemini'
             AND EXISTS (
               SELECT 1 FROM gemini_environment_owners g
               WHERE ('gemini:' || g.env_id = credential_lifecycles.slot_id OR g.env_id = credential_lifecycles.slot_id)
                 AND g.owner_user_id IS NOT NULL
                 AND g.owner_user_id <> ''
             )`,
        )
        .run()
      geminiUpdated = cleanNonNegInt(res?.changes)
    } catch {}
    return { vmsUpdated, geminiUpdated, totalUpdated: vmsUpdated + geminiUpdated }
  }

  upsertStructural(record) {
    const norm = normalizeCredentialLifecycleRecord(record)
    if (!norm) return null
    this._upsertStructural.run(...recordToOrderedParams(norm))
    return this.get(norm.lifecycle_id)
  }

  upsertStructuralBatch(records = []) {
    const nowIso = new Date().toISOString()
    const list = []
    for (const rec of records || []) {
      const norm = normalizeCredentialLifecycleRecord(rec, nowIso)
      if (norm) list.push(norm)
    }
    if (!list.length) return 0
    withTransaction(this.db, () => {
      for (const norm of list) {
        this._upsertStructural.run(...recordToOrderedParams(norm))
      }
    })
    return list.length
  }

  applyDelta(delta) {
    const d = normalizeCredentialLifecycleDelta(delta)
    if (!d) return false
    const res = this._applyDelta.run(...deltaToSqliteParams(d))
    return Number(res?.changes || 0) > 0
  }

  applyDeltas(deltas = []) {
    const merged = mergeDeltas(deltas)
    if (!merged.length) return 0
    let applied = 0
    withTransaction(this.db, () => {
      for (const d of merged) {
        const res = this._applyDelta.run(...deltaToSqliteParams(d))
        if (Number(res?.changes || 0) > 0) applied += 1
      }
    })
    return applied
  }

  retargetSlotId(fromSlotId, toSlotId, { slotCode = null, nowIso = new Date().toISOString() } = {}) {
    if (!fromSlotId || !toSlotId || fromSlotId === toSlotId) return 0
    if (slotCode) {
      const res = this.db
        .prepare('UPDATE credential_lifecycles SET slot_id = ?, slot_code = ?, updated_at = ? WHERE slot_id = ?')
        .run(String(toSlotId), cleanStr(slotCode), nowIso, String(fromSlotId))
      return Number(res?.changes || 0)
    }
    const res = this.db
      .prepare('UPDATE credential_lifecycles SET slot_id = ?, updated_at = ? WHERE slot_id = ?')
      .run(String(toSlotId), nowIso, String(fromSlotId))
    return Number(res?.changes || 0)
  }
}
