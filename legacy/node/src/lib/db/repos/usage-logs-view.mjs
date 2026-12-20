/**
 * Keyset-paginated camelCase view over `usage_logs` for the scrolling log page
 * and its side panels (`GET /api/panel/usage-logs*`).
 *
 * Kept apart from `usage-logs-repo.mjs`: that module serves the offset +
 * snake_case `/request-logs` surface (error collection, export). Nothing here
 * runs COUNT(*) or an unbounded scan — the table grows without bound.
 *
 * Shape: `web/src/types/panel-usage-logs.ts`.
 */

import { createHash } from 'node:crypto'
import { BoundedLruCache } from '../../cache/cache-client.mjs'
import { getDb, isDbOpen } from '../database.mjs'
import { resolveRepoPgPool } from '../pg/repo-helper.mjs'
import { getCacheRuntime } from '../../cache/index.mjs'
import {
  DEFAULT_MUTED_ERROR_CLASSES,
  enrichLogRow,
  excludeErrorClassSql,
  isErrorRow,
} from '../../admin/error-class.mjs'
import { reportTimezone, zonedDayStartMs } from '../../core/timezone.mjs'
import { THIRD_PARTY_CLIENT_SESSION_ID, clientSessionIdOf, modelMismatch } from '../../protocol/log-fields.mjs'
import { BATCH_MEMBER_MARK } from '../../pool/batch-group.mjs'
import { evidenceSummaryBelongsToOwner, getRefusalEvidence } from './refusal-evidence-logs-repo.mjs'
import {
  ERROR_PRED,
  PROMPT_TOKENS_SQL,
  SUCCESS_PRED,
  ownerPred,
  ownerPredPg,
  totalTokens as rowTotalTokens,
} from './usage-log-preds.mjs'
import { decodeSlotIdentityRow, listSlotIdentitiesByIdsPgAsync } from './slot-identities-repo.mjs'
import { rawIdFromSlotId } from '../../vm/slot-code.mjs'
import { normalizeUsage } from '../../admin/pricing.mjs'
import { disjointOpenaiUsage } from '../../protocol/openai-usage.mjs'

const LIST_LIMIT_DEFAULT = 50
const LIST_LIMIT_MAX = 100
// A live cursor precedes every persisted row with the same timestamp.
const INFLIGHT_CURSOR = '~inflight:'
const PAGE_TTL_MS = 900_000
const localPages = new BoundedLruCache(128)

function cursorExpired() {
  return Object.assign(new Error('日志游标已过期，请刷新列表'), { code: 'cursor_expired' })
}

/** Rows read per round trip when classes must be filtered in JS. */
const SCAN_CHUNK = 500
/** Rows one list call may read before handing the cursor back to the client. */
const SCAN_CAP = 2000
/** Most recent rows a JS-classified summary aggregates. */
const SUMMARY_SCAN_CAP = 5000
/** Recent rows mined for distinct filter values / empty-prefix session suggestions. */
const RECENT_SCAN = 5000
const CLIENT_SESSION_SQL = `NULLIF(NULLIF(session_id, ''), '${THIRD_PARTY_CLIENT_SESSION_ID}')`
/**
 * One conversation = the caller's session id, else the scheduler's, else the outbound id (column
 * meanings: log-fields.mjs). A batch member's scheduler key is shared by unrelated conversations.
 */
const CONVERSATION_KEY_SQL = `COALESCE(${CLIENT_SESSION_SQL}, CASE WHEN scheduler_session_id NOT LIKE '%${BATCH_MEMBER_MARK}%' THEN scheduler_session_id END, outbound_session_id)`
const OPTION_LIMIT = 200
const EXPORT_LIMIT_DEFAULT = 2000
const EXPORT_LIMIT_MAX = 5000
/** Newest rows an export reads when classes must be filtered in JS. */
const EXPORT_SCAN_CAP = 10000
const DEFAULT_VIA = 'go-worker-pool'
const FAILED_ONLY_PRED = `((status IS NULL OR status < 200 OR status >= 300) OR (final_state IS NOT NULL AND final_state != '' AND final_state != 'verified') OR ${ERROR_PRED})`
const ENTITY_NAMES_TTL_MS = 60_000
const OWNER_KEYS_TTL_MS = 30_000
const OWNER_KEYS_L1_TTL_MS = 15_000
// Kept <= 3 colons (MAX_AUTO_PREFIX_DEPTH); mirrors `OWNER_KEYS_PREFIX` in `entity-cache.mjs`.
const OWNER_KEYS_KEY_PREFIX = 'entity:ownerkeys:'
const OWNER_KEYS_INVALIDATION_PREFIXES = ['entity:', 'entity:ownerkeys:']
const ACTIVE_SESSIONS_FRESH_TTL_MS = 5_000
const ACTIVE_SESSIONS_HARD_TTL_MS = 15_000
const OVERVIEW_FRESH_TTL_MS = 5_000
const OVERVIEW_HARD_TTL_MS = 15_000
const FILTER_OPTIONS_FRESH_TTL_MS = 60_000
const FILTER_OPTIONS_HARD_TTL_MS = 180_000
const UPSTREAM_RISK_STATUSES = new Set([400, 401, 403, 422])
const GENERIC_LIVE_PROVIDERS = new Set(['claude', 'anthropic', 'openai', 'codex', 'gemini'])

const BLOCKED_STATES = {
  distill_blocked: 'distill',
  refusal_guard: 'refusal_guard',
  refusal_similar: 'refusal_guard',
  refusal_device: 'refusal_guard',
  refusal_session: 'refusal_guard',
  policy_blocked: 'policy',
}

function num(v) {
  const n = Number(v)
  return Number.isFinite(n) ? n : 0
}

function nullableNum(v) {
  if (v == null) return null
  const n = Number(v)
  return Number.isFinite(n) ? n : null
}

function clampInt(v, min, max, fallback) {
  const n = Math.trunc(Number(v))
  if (v == null || v === '' || !Number.isFinite(n)) return fallback
  return Math.min(max, Math.max(min, n))
}

function isoOrNull(v) {
  if (v == null || v === '') return null
  const ms = Date.parse(String(v))
  return Number.isFinite(ms) ? new Date(ms).toISOString() : null
}

function uniq(values) {
  return [...new Set(values.filter((v) => v != null && v !== ''))]
}

function placeholders(list) {
  return list.map(() => '?').join(', ')
}

const NAME_TABLE_QUERIES = {
  users: {
    sql: 'SELECT id, username, email FROM users WHERE id IN ($IN)',
    pgSql: 'SELECT id, username, email FROM users WHERE id = ANY($1::text[])',
    nameOf: (r) => r.username || r.email || r.id,
  },
  api_keys: {
    sql: 'SELECT id, name FROM api_keys WHERE id IN ($IN)',
    pgSql: 'SELECT id, name FROM api_keys WHERE id = ANY($1::text[])',
    nameOf: (r) => r.name || r.id,
  },
  vms: {
    sql: 'SELECT id, name FROM vms WHERE id IN ($IN)',
    pgSql: 'SELECT id, name FROM vms WHERE id = ANY($1::text[])',
    nameOf: (r) => r.name || r.id,
  },
  accounts: {
    sql: 'SELECT id, email, name FROM accounts WHERE id IN ($IN)',
    pgSql: 'SELECT id, email, name FROM accounts WHERE id = ANY($1::text[])',
    nameOf: (r) => r.email || r.name || r.id,
  },
}

function resolveCacheRuntime(explicitCache = null) {
  if (explicitCache) return explicitCache
  try {
    return getCacheRuntime()
  } catch {
    return null
  }
}

/**
 * Only share the process-global L1/L2 cache for the live singleton DB (or PG)
 * or an explicitly injected cache runtime — prevents isolated unit-test DBs
 * with identical fixture IDs (`u1`/`k1`/`vm-a`) from cross-polluting each other.
 */
function shouldUseSharedCache(db, explicitCache = null) {
  if (explicitCache) return true
  if (!db) return false
  if (db.engine === 'postgres') return true
  return isDbOpen() && db === getDb()
}

function dbLoadEntityNames(db, table, ids) {
  const cfg = NAME_TABLE_QUERIES[table]
  const map = new Map()
  const list = uniq(ids)
  if (!cfg || !list.length || !db?.prepare) return map
  for (const r of db.prepare(cfg.sql.replace('$IN', placeholders(list))).all(...list)) {
    map.set(String(r.id), cfg.nameOf(r))
  }
  return map
}

async function dbLoadEntityNamesAsync(db, table, ids, { pgPool = null } = {}) {
  const cfg = NAME_TABLE_QUERIES[table]
  const list = uniq(ids)
  if (!cfg || !list.length) return new Map()
  const pool = resolveRepoPgPool(db, pgPool)
  if (pool) {
    const map = new Map()
    const res = await pool.query(cfg.pgSql, [list.map(String)])
    for (const r of res?.rows || []) {
      map.set(String(r.id), cfg.nameOf(r))
    }
    return map
  }
  return dbLoadEntityNames(db, table, list)
}

const PROVIDER_SORT_ORDER = { anthropic: 0, openai: 1, gemini: 2 }

function isGeminiRawId(val) {
  if (val == null) return false
  const s = String(val).trim()
  return s.startsWith('gemini:') || s.startsWith('gemini-') || s.startsWith('gmock-')
}

function expandSlotLookupIds(ids = []) {
  const out = []
  const seen = new Set()
  const add = (val) => {
    if (val == null) return
    const s = String(val).trim()
    if (!s || seen.has(s)) return
    seen.add(s)
    out.push(s)
  }
  for (const id of ids || []) {
    if (id == null) continue
    const s = String(id).trim()
    if (!s) continue
    add(s)
    if (s.startsWith('gemini:')) {
      add(rawIdFromSlotId(s))
    } else if (!s.includes(':')) {
      add(`gemini:${s}`)
    }
  }
  return out
}

export function loadSlotIdentitiesMap(db, ids = []) {
  const map = new Map()
  const list = expandSlotLookupIds(ids)
  if (!list.length || !db?.prepare) return map
  try {
    const ph = placeholders(list)
    const rows = db
      .prepare(
        `SELECT slot_id, raw_id, provider, slot_seq, slot_code, email, display_name, active, created_at, updated_at FROM slot_identities WHERE slot_id IN (${ph}) OR raw_id IN (${ph}) ORDER BY active DESC, updated_at DESC`,
      )
      .all(...list, ...list)
    for (const raw of rows) {
      const decoded = decodeSlotIdentityRow(raw)
      if (!decoded) continue
      if (!map.has(decoded.slot_id)) map.set(decoded.slot_id, decoded)
      if (!map.has(decoded.raw_id)) map.set(decoded.raw_id, decoded)
    }
  } catch {}
  return map
}

export async function loadSlotIdentitiesMapAsync(db, ids = [], { pgPool = null } = {}) {
  const list = expandSlotLookupIds(ids)
  if (!list.length) return new Map()
  const pool = resolveRepoPgPool(db, pgPool)
  if (pool) {
    try {
      return await listSlotIdentitiesByIdsPgAsync(pool, list)
    } catch {
      return new Map()
    }
  }
  return loadSlotIdentitiesMap(db, list)
}

export function lookupSlotFromMap(slotsMap, vmId, accountId = null) {
  if (!(slotsMap instanceof Map) || !slotsMap.size) return null
  const tryKey = (val) => {
    if (val == null) return null
    const s = String(val).trim()
    if (!s) return null
    const direct = slotsMap.get(s)
    if (direct) return direct
    if (s.startsWith('gemini:')) {
      return slotsMap.get(rawIdFromSlotId(s)) || null
    }
    return slotsMap.get(`gemini:${s}`) || null
  }
  const fromVm = tryKey(vmId)
  if (fromVm) return fromVm
  if (accountId != null && isGeminiRawId(accountId)) {
    return tryKey(accountId)
  }
  return null
}

function resolveLogSlotView(vmId, accountId, names) {
  const slot = lookupSlotFromMap(names?.slots, vmId, accountId)
  const vmCode = slot?.slot_code || null
  const rawVmName = vmId ? (names?.vms?.get(String(vmId)) ?? null) : null
  const rawAccountName = accountId ? (names?.accounts?.get(String(accountId)) ?? null) : null
  const vmDisplayName = slot?.display_name || (rawVmName && !isGeminiRawId(rawVmName) ? rawVmName : null)
  const vmEmail =
    slot?.email || (rawAccountName && String(rawAccountName).includes('@') ? String(rawAccountName) : null) || null
  const vmName = vmId ? (vmCode ?? rawVmName ?? String(vmId)) : vmCode
  let providerName = null
  if (accountId) {
    if (rawAccountName) {
      providerName = rawAccountName
    } else if (slot?.email) {
      providerName = slot.email
    } else if (isGeminiRawId(accountId) && vmCode) {
      providerName = vmCode
    } else {
      providerName = String(accountId)
    }
  } else if (slot?.email) {
    providerName = slot.email
  }
  return { vmCode, vmEmail, vmDisplayName, vmName, providerName }
}

function buildVmFilterOptions(vmIds, names) {
  const items = (vmIds || []).map((rawId) => {
    const id = String(rawId)
    const slot = lookupSlotFromMap(names?.slots, id)
    const rawVmName = names?.vms?.get(id) ?? null
    const code = slot?.slot_code || null
    const email = slot?.email || null
    const provider = slot?.provider || (isGeminiRawId(id) ? 'gemini' : null)
    const name = code || rawVmName || id
    return {
      id,
      name,
      code,
      email,
      provider,
      _seq: slot?.slot_seq ?? null,
    }
  })
  items.sort((a, b) => {
    const pa = a.provider && a.provider in PROVIDER_SORT_ORDER ? PROVIDER_SORT_ORDER[a.provider] : 99
    const pb = b.provider && b.provider in PROVIDER_SORT_ORDER ? PROVIDER_SORT_ORDER[b.provider] : 99
    if (pa !== pb) return pa - pb
    const sa = Number.isFinite(a._seq) ? a._seq : Number.POSITIVE_INFINITY
    const sb = Number.isFinite(b._seq) ? b._seq : Number.POSITIVE_INFINITY
    if (sa !== sb) return sa - sb
    return a.id.localeCompare(b.id)
  })
  return items.map(({ _seq, ...rest }) => rest)
}

export function enrichExportRows(db, items = [], { cache = null } = {}) {
  if (!Array.isArray(items) || !items.length) return items || []
  const names = lookupNames(
    db,
    {
      vmIds: items.map((r) => r?.vm_id),
      accountIds: items.map((r) => r?.final_account_id || r?.account_id),
    },
    { cache },
  )
  return items.map((row) => {
    const accountId = row?.final_account_id || row?.account_id || null
    const slotView = resolveLogSlotView(row?.vm_id, accountId, names)
    return {
      ...row,
      vm_code: slotView.vmCode,
      account_email: slotView.vmEmail,
    }
  })
}

/**
 * Batched display names for one page / one aggregate. Uses `EntityCache` L1
 * (60s TTL, auto-invalidated on table mutations) when backed by the shared DB
 * or an explicit cache runtime, falling back to one IN query per missing entity kind.
 */
export function lookupNames(
  db,
  { userIds = [], keyIds = [], vmIds = [], accountIds = [] } = {},
  { cache = null, bypass = false } = {},
) {
  const useCache = !bypass && shouldUseSharedCache(db, cache)
  const entity = useCache ? resolveCacheRuntime(cache)?.entity : null
  const resolve = (table, ids) => {
    const list = uniq(ids)
    if (!list.length) return new Map()
    if (entity && typeof entity.getEntityNamesSync === 'function') {
      return entity.getEntityNamesSync(table, list, (missing) => dbLoadEntityNames(db, table, missing), {
        ttlMs: ENTITY_NAMES_TTL_MS,
      })
    }
    return dbLoadEntityNames(db, table, list)
  }
  const slotQueryIds = [...(vmIds || []), ...(accountIds || []).filter(isGeminiRawId)]
  return {
    users: resolve('users', userIds),
    keys: resolve('api_keys', keyIds),
    vms: resolve('vms', vmIds),
    accounts: resolve('accounts', accountIds),
    slots: loadSlotIdentitiesMap(db, slotQueryIds),
  }
}

/**
 * Async L1 + Redis L2 batched entity name resolver (`EntityCache.getEntityNames`).
 * Collapses repeated 5s log polling name lookups from 4 PG queries down to 0 on cache hits.
 */
export async function lookupNamesAsync(
  db,
  { userIds = [], keyIds = [], vmIds = [], accountIds = [] } = {},
  { cache = null, bypass = false, pgPool = null } = {},
) {
  const useCache = !bypass && shouldUseSharedCache(db, cache)
  const entity = useCache ? resolveCacheRuntime(cache)?.entity : null
  const resolve = async (table, ids) => {
    const list = uniq(ids)
    if (!list.length) return new Map()
    if (entity && typeof entity.getEntityNames === 'function') {
      return entity.getEntityNames(table, list, (missing) => dbLoadEntityNamesAsync(db, table, missing, { pgPool }), {
        ttlMs: ENTITY_NAMES_TTL_MS,
      })
    }
    return dbLoadEntityNamesAsync(db, table, list, { pgPool })
  }
  const slotQueryIds = [...(vmIds || []), ...(accountIds || []).filter(isGeminiRawId)]
  const [users, keys, vms, accounts, slots] = await Promise.all([
    resolve('users', userIds),
    resolve('api_keys', keyIds),
    resolve('vms', vmIds),
    resolve('accounts', accountIds),
    loadSlotIdentitiesMapAsync(db, slotQueryIds, { pgPool }),
  ])
  return { users, keys, vms, accounts, slots }
}

function cacheTtlApplied(row) {
  const short = num(row.cache_creation_5m_tokens)
  const long = num(row.cache_creation_1h_tokens)
  if (short > 0 && long > 0) return 'mixed'
  if (long > 0) return '1h'
  if (short > 0) return '5m'
  return null
}

function costBreakdown(row) {
  if (
    [row.input_cost, row.output_cost, row.cache_read_cost, row.cache_creation_cost, row.total_cost].every(
      (v) => v == null,
    )
  )
    return null
  return {
    input: nullableNum(row.input_cost),
    output: nullableNum(row.output_cost),
    cacheRead: nullableNum(row.cache_read_cost),
    cacheCreation: nullableNum(row.cache_creation_cost),
    baseTotal: nullableNum(row.total_cost),
    groupMultiplier: nullableNum(row.rate_multiplier),
    pricingModel: row.pricing_model ?? null,
  }
}

/** Re-evaluate stored mismatch=1 rows so legacy Gemini tier-suffix rows do not falsely flag as redirected. */
function effectiveModelMismatch(row) {
  if (row.model_mismatch == null) return null
  const stored = Number(row.model_mismatch)
  if (stored !== 1) return stored
  const requested = row.requested_model || row.model
  const upstream = row.upstream_model
  if (requested && upstream && modelMismatch(requested, upstream) === 0) return 0
  return stored
}

/** Switches that changed how this request was served. Fixed order; the UI does not sort. */
function specialSettings(row) {
  const out = []
  if (row.stream) out.push({ key: 'stream', label: '流式' })
  if (row.has_tools) out.push({ key: 'tools', label: '工具调用' })
  if (row.log_mode === 'debug') out.push({ key: 'debug', label: '调试采样' })
  if (effectiveModelMismatch(row) === 1)
    out.push({ key: 'mismatch', label: '模型重定向', value: `${row.requested_model} → ${row.upstream_model}` })
  if (row.speed === 'fast') out.push({ key: 'fast', label: 'Fast 模式', value: row.speed })
  if (row.service_tier === 'priority') out.push({ key: 'priority', label: 'Priority', value: row.service_tier })
  if (row.service_tier === 'ultrafast') out.push({ key: 'ultrafast', label: 'Ultrafast', value: row.service_tier })
  if (['priority', 'fast', 'ultrafast'].includes(row.service_tier) && row.upstream_service_tier)
    out.push({ key: 'upstream_service_tier', label: '上游档位回显', value: row.upstream_service_tier })
  if (row.long_context === 1) out.push({ key: 'context1m', label: '1M 上下文' })
  if (row.via && row.via !== DEFAULT_VIA) out.push({ key: 'via', label: '路由', value: row.via })
  return out
}

function blockedBy(row) {
  if (BLOCKED_STATES[row.final_state]) return BLOCKED_STATES[row.final_state]
  if (row.error_class === 'distill') return 'distill'
  return null
}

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

function parseToolContinuations(recordJson) {
  if (!recordJson) return []
  try {
    const rec = typeof recordJson === 'string' ? JSON.parse(recordJson) : recordJson
    const raw = rec?.hop_meta?.tool_continuations
    if (!Array.isArray(raw) || !raw.length) return []
    const out = []
    for (const item of raw) {
      if (!item || typeof item !== 'object') continue
      const tools = Array.isArray(item.tools)
        ? item.tools.map((t) => (typeof t === 'string' ? t.trim() : '')).filter(Boolean)
        : []
      out.push({
        requestId: typeof item.request_id === 'string' && item.request_id.trim() ? item.request_id.trim() : null,
        ts: isoOrNull(item.ts),
        durationMs: nullableNum(item.duration_ms),
        conversationId:
          typeof item.conversation_id === 'string' && item.conversation_id.trim() ? item.conversation_id.trim() : null,
        tools,
      })
    }
    return out
  } catch {
    return []
  }
}

// Only the CRAGGemini route folds 0-token local tool drains into a parent row (`merge_into_request_id`),
// and those parent rows always record `via = 'craggemini'`. Querying every `has_tools` row would pull and
// JSON-parse multi-MB `record_json` debug payloads on the main thread for non-Gemini tool turns on every poll.
function candidateToolContinuationRequestIds(rows) {
  return uniq((rows || []).filter((r) => r?.request_id && r.via === 'craggemini').map((r) => String(r.request_id)))
}

const TOOL_CONTINUATIONS_LIKE = '%"tool_continuations"%'

function loadToolContinuations(db, rows) {
  const map = new Map()
  const ids = candidateToolContinuationRequestIds(rows)
  if (!ids.length || !db?.prepare) return map
  try {
    const dbgRows = db
      .prepare(
        `SELECT request_id, record_json FROM request_log_debug WHERE request_id IN (${placeholders(ids)}) AND record_json LIKE ?`,
      )
      .all(...ids, TOOL_CONTINUATIONS_LIKE)
    for (const r of dbgRows) {
      const list = parseToolContinuations(r?.record_json)
      if (list.length) map.set(String(r.request_id), list)
    }
  } catch {}
  return map
}

async function loadToolContinuationsAsync(db, rows, { pgPool = null } = {}) {
  const map = new Map()
  const ids = candidateToolContinuationRequestIds(rows)
  if (!ids.length) return map
  const pool = resolveRepoPgPool(db, pgPool)
  if (pool) {
    try {
      const res = await pool.query(
        'SELECT request_id, record_json FROM request_log_debug WHERE request_id = ANY($1::text[]) AND record_json LIKE $2',
        [ids, TOOL_CONTINUATIONS_LIKE],
      )
      for (const r of res?.rows || []) {
        const list = parseToolContinuations(r?.record_json)
        if (list.length) map.set(String(r.request_id), list)
      }
      return map
    } catch {
      return map
    }
  }
  return loadToolContinuations(db, rows)
}

function isMissingPgTableError(err) {
  if (!err) return false
  if (err.code === '42P01') return true
  return /no such table|does not exist/i.test(String(err.message || ''))
}

async function getRefusalEvidencePgAsync(pgPool, requestId) {
  if (!pgPool || !requestId) return null
  try {
    const res = await pgPool.query(
      'SELECT request_id, summary_json, attempts_json FROM refusal_evidence_logs WHERE request_id = $1',
      [requestId],
    )
    const row = res?.rows?.[0]
    if (!row) return null
    const summary = parseErrorDetails(row.summary_json)
    let attempts = []
    if (row.attempts_json) {
      try {
        const parsed = typeof row.attempts_json === 'string' ? JSON.parse(row.attempts_json) : row.attempts_json
        if (Array.isArray(parsed)) attempts = parsed
      } catch {}
    }
    return { request_id: row.request_id, summary, attempts }
  } catch (err) {
    if (isMissingPgTableError(err)) return null
    throw err
  }
}

async function evidenceSummaryBelongsToOwnerPgAsync(pgPool, summaryRow, ownerUserId) {
  if (!summaryRow || typeof summaryRow !== 'object') return false
  const owner = String(ownerUserId || '').trim()
  if (!owner) return true
  if (summaryRow.user_id != null && String(summaryRow.user_id) === owner) return true
  if (summaryRow.vm_owner_user_id != null && String(summaryRow.vm_owner_user_id) === owner) return true
  if (summaryRow.api_key_id && pgPool) {
    try {
      const res = await pgPool.query(
        'SELECT 1 AS ok FROM api_keys WHERE id = $1 AND user_id = $2 AND deleted_at IS NULL LIMIT 1',
        [String(summaryRow.api_key_id), owner],
      )
      if (res?.rows?.length) return true
    } catch {}
  }
  return false
}

function rawAttemptInputTokens(attempts) {
  if (!Array.isArray(attempts) || !attempts.length) return null
  let chosen = null
  for (let i = attempts.length - 1; i >= 0; i--) {
    const a = attempts[i]
    if (!a?.usage_json) continue
    if (a.downstream_committed) {
      chosen = a
      break
    }
    if (!chosen) chosen = a
  }
  if (!chosen) return null
  try {
    const parsed = typeof chosen.usage_json === 'string' ? JSON.parse(chosen.usage_json) : chosen.usage_json
    if (!parsed || typeof parsed !== 'object') return null
    const u = normalizeUsage(disjointOpenaiUsage(parsed) || parsed)
    const input = Math.max(0, Number(u.input_tokens) || 0)
    const cacheRead = Math.max(0, Number(u.cache_read_tokens ?? u.cache_read_input_tokens) || 0)
    const cacheWrite = Math.max(0, Number(u.cache_creation_tokens ?? u.cache_creation_input_tokens) || 0)
    const total = input + cacheRead + cacheWrite
    return total > 0 ? total : null
  } catch {
    return null
  }
}

/** Raw `usage_logs` row (already `enrichLogRow`-ed) + batched names → `UsageLogRow`. */
export function toUsageLogRow(row, names, chain = [], toolContinuations = [], rawAttempts = []) {
  const accountId = row.final_account_id || row.account_id || null
  const inputTokens = num(row.input_tokens)
  const outputTokens = num(row.output_tokens)
  const cacheCreation = nullableNum(row.cache_creation_tokens)
  const cacheRead = num(row.cache_read_tokens)
  const billedInputTotal = inputTokens + (cacheCreation ?? 0) + cacheRead
  const fromLiveRaw = nullableNum(row.actual_input_tokens)
  const fromAttemptRaw = rawAttemptInputTokens(rawAttempts)
  const actualInputTokens = Math.max(billedInputTotal, fromLiveRaw ?? 0, fromAttemptRaw ?? 0)
  const blocked = blockedBy(row)
  const errorDetails = parseErrorDetails(row.error_details)
  const slotView = resolveLogSlotView(row.vm_id, accountId, names)
  return {
    id: row.id,
    requestId: row.request_id ?? null,
    createdAt: row.created_at,
    userId: row.user_id ?? null,
    userName: row.user_id ? (names.users.get(row.user_id) ?? null) : null,
    keyId: row.api_key_id ?? null,
    keyName: row.api_key_id ? (names.keys.get(row.api_key_id) ?? null) : null,
    sessionId: row.outbound_session_id ?? null,
    /** What the caller sent; differs from sessionId whenever the gateway rebuilt it. */
    clientSessionId: clientSessionIdOf(row.session_id),
    providerName: slotView.providerName,
    accountId,
    vmId: row.vm_id ?? null,
    vmName: slotView.vmName,
    vmCode: slotView.vmCode,
    vmEmail: slotView.vmEmail,
    vmDisplayName: slotView.vmDisplayName,
    model: row.model ?? null,
    originalModel: row.requested_model ?? null,
    actualResponseModel: row.upstream_model ?? null,
    modelMismatch: effectiveModelMismatch(row),
    endpoint: row.path ?? null,
    protocol: row.protocol ?? null,
    method: row.method ?? null,
    statusCode: nullableNum(row.status),
    logMode: row.log_mode === 'debug' || row.log_mode === 'normal' ? row.log_mode : null,
    inputTokens,
    actualInputTokens,
    outputTokens,
    cacheCreationInputTokens: cacheCreation,
    cacheReadInputTokens: cacheRead,
    cacheCreation5mInputTokens: num(row.cache_creation_5m_tokens),
    cacheCreation1hInputTokens: num(row.cache_creation_1h_tokens),
    cacheTtlApplied: cacheTtlApplied(row),
    totalTokens: rowTotalTokens(row),
    costUsd: nullableNum(row.total_cost),
    actualCostUsd: nullableNum(row.actual_cost),
    groupCostMultiplier: nullableNum(row.rate_multiplier),
    costBreakdown: costBreakdown(row),
    durationMs: nullableNum(row.duration_ms),
    ttftMs: nullableNum(row.first_token_ms),
    firstByteMs: nullableNum(row.first_byte_ms),
    generationMs: nullableNum(row.generation_ms),
    stopReason: row.stop_reason ?? null,
    attemptCount: nullableNum(row.attempt_count),
    finalState: row.final_state ?? null,
    via: row.via ?? null,
    stream: row.stream == null ? null : !!row.stream,
    hasTools: row.has_tools == null ? null : !!row.has_tools,
    serviceTier: row.service_tier ?? null,
    /** `response.service_tier` the upstream echoed; billing uses serviceTier (the sent tier). */
    upstreamServiceTier: row.upstream_service_tier ?? null,
    speed: row.speed ?? null,
    context1mApplied: row.long_context == null ? null : row.long_context === 1,
    reasoningEffort: row.reasoning_effort ?? null,
    actualReasoningEffort: row.actual_reasoning_effort ?? null,
    inboundDeviceId: row.inbound_device_id ?? null,
    upstreamStatus: nullableNum(row.upstream_status),
    upstream400Message: row.upstream_400_message ?? null,
    intercept: parseErrorDetails(row.intercept),
    jevState: row.jev_state || null,
    errorClass: row.error_class ?? null,
    errorLabel: row.error_label ?? null,
    errorOwner: row.error_owner ?? null,
    errorCode: row.error_code || null,
    errorMessage: row.error_message || null,
    upstreamType: row.upstream_type ?? errorDetails?.upstream_type ?? null,
    errorDetails,
    blockedBy: blocked,
    blockedReason: blocked ? row.error_message || row.error_label || null : null,
    userAgent: row.user_agent || null,
    clientIp: row.ip_address || null,
    apiKeyPresented: row.api_key_presented || null,
    specialSettings: specialSettings(row),
    providerChain: chain,
    ...(Array.isArray(toolContinuations) && toolContinuations.length > 0 ? { toolContinuations } : {}),
  }
}

const ATTEMPT_CLOCK_SLACK_MS = 1000

/**
 * request_id can come from the client's `x-request-id`, so an id can be reused
 * across requests (and tenants) once one side's rows are purged. Only attach
 * attempts that started inside this row's own request lifetime:
 * [created_at - duration_ms, created_at], created_at being completion time.
 */
function attemptWithinRow(attempt, row) {
  const started = Date.parse(attempt.started_at)
  const finished = Date.parse(row.created_at)
  if (!Number.isFinite(started) || !Number.isFinite(finished)) return false
  if (started > finished + ATTEMPT_CLOCK_SLACK_MS) return false
  const duration = Number(row.duration_ms)
  if (row.duration_ms == null || !Number.isFinite(duration)) return true
  return started >= finished - duration - ATTEMPT_CLOCK_SLACK_MS
}

function toProviderChainItem(r, names) {
  const errorDetails = parseErrorDetails(r.error_details_json)
  const slotView = resolveLogSlotView(r.vm_id, r.account_id, names)
  return {
    attemptNumber: num(r.attempt_no),
    vmId: r.vm_id ?? null,
    vmName: slotView.vmName,
    vmCode: slotView.vmCode,
    vmEmail: slotView.vmEmail,
    vmDisplayName: slotView.vmDisplayName,
    accountId: r.account_id ?? null,
    providerName: slotView.providerName,
    model: r.model ?? null,
    selectionReason: r.selection_reason ?? null,
    upstreamStatus: nullableNum(r.upstream_status),
    errorScope: r.error_scope ?? null,
    errorCode: r.error_code ?? null,
    upstreamType: r.upstream_type ?? errorDetails?.upstream_type ?? null,
    errorDetails,
    terminalState: r.terminal_state ?? null,
    action: r.action ?? null,
    downstreamCommitted: !!r.downstream_committed,
    hopRequestId: r.hop_request_id ?? null,
    providerRunId: r.provider_run_id ?? null,
    providerTurnId: r.provider_turn_id ?? null,
    providerAttemptId: nullableNum(r.provider_attempt_id),
    providerRequestId: r.provider_request_id ?? null,
    waitMs: nullableNum(r.wait_ms),
    queueWaitMs: nullableNum(r.queue_wait_ms),
    schedulingMs: nullableNum(r.scheduling_ms),
    ttftMs: nullableNum(r.ttft_ms),
    latencyMs: nullableNum(r.latency_ms),
    startedAt: r.started_at ?? null,
    completedAt: r.completed_at ?? null,
  }
}

function splitClasses(raw) {
  return uniq(
    String(raw || '')
      .split(',')
      .map((s) => s.trim()),
  )
}

/**
 * Same muting rules as `RequestLogStore._mutedExclude`: an explicit error_class
 * or include_muted disables muting; an explicit exclude list replaces the
 * settings default; otherwise the settings default applies.
 */
function mutedClasses(filters, defaults) {
  if (filters.error_class || filters.include_muted) return []
  const explicit = splitClasses(filters.exclude_error_class)
  return explicit.length ? explicit : defaults.slice()
}

/**
 * Query-string filters (snake_case, see `UsageLogFilters`) → SQL fragment +
 * the JS predicate for what SQL cannot express (read-time error classes).
 */
/** A session filter may list several ids: an active session's `filterId` names every account's outbound id. */
function sessionFilterIds(value) {
  const raw = String(value)
  return uniq([raw, ...raw.split(',').map((id) => id.trim())])
}

// A VM owner can see multiple users. Keep learned aliases scoped to the request
// principal even when the caller is an admin or owns the shared VM.
const SESSION_SCOPE_SQL = `COALESCE('u:' || NULLIF(user_id, ''), 'k:' || NULLIF(api_key_id, ''), 'v:' || NULLIF(vm_owner_user_id, ''), 'platform')`

function sessionScope(row) {
  if (row.user_id) return `u:${row.user_id}`
  if (row.api_key_id) return `k:${row.api_key_id}`
  if (row.vm_owner_user_id) return `v:${row.vm_owner_user_id}`
  if (row.owner_user_id) return `u:${row.owner_user_id}`
  return 'platform'
}

function liveClientId(row) {
  return row.session_id ?? (row.in_flight && row.session_key !== row.outbound_session_id ? row.session_key : null)
}

function resolveSessions(filters, history, live = [], getOwnerKeyIds = null) {
  const direct = new Set(sessionFilterIds(filters.session_id || filters.session_key))
  const clients = new Map()
  const outbound = new Map()
  const learn = (aliases, id, row) => {
    if (!aliases.has(id)) aliases.set(id, new Set())
    aliases.get(id).add(sessionScope(row))
  }
  for (const rows of [history, live]) {
    for (const row of rows) {
      if (rows === live && (!row?.request_id || !entryBelongsToOwner(row, filters.owner_user_id, getOwnerKeyIds)))
        continue
      const client = liveClientId(row)
      const out = row.outbound_session_id
      if (!clientSessionIdOf(client) || !clientSessionIdOf(out) || client === out) continue
      // Never re-parse a learned id as a comma-separated list or expand it transitively.
      if (direct.has(out)) learn(clients, client, row)
      if (direct.has(client)) learn(outbound, out, row)
    }
  }
  return { direct, clients, outbound }
}

function sessionLookup(filters, pg) {
  const { where, params } = buildFilter(
    { owner_user_id: filters.owner_user_id, session_id: filters.session_id || filters.session_key },
    [],
    { pg },
  )
  const sql = `SELECT user_id, api_key_id, vm_owner_user_id, session_id, outbound_session_id
    FROM usage_logs ${whereSql(where)} AND session_id IS NOT NULL AND outbound_session_id IS NOT NULL
    AND session_id <> outbound_session_id AND session_id NOT IN ('', '第三方') AND outbound_session_id NOT IN ('', '第三方')
    GROUP BY user_id, api_key_id, vm_owner_user_id, session_id, outbound_session_id
    ORDER BY MAX(created_at) DESC, session_id, outbound_session_id, user_id, api_key_id, vm_owner_user_id
    LIMIT ${SCAN_CAP}`
  return { sql, params }
}

function buildFilter(filters, defaultMuted, { splitOr = false, pg = false, sessions = null } = {}) {
  const where = []
  const params = []
  const bind = (val) => {
    params.push(val)
    return pg ? `$${params.length}` : '?'
  }
  if (filters._pinned?.length) {
    const ids = filters._pinned
    const exclude = pg ? `<> ALL(${bind(ids)}::text[])` : `NOT IN (${ids.map(bind).join(',')})`
    where.push(`(request_id IS NULL OR request_id ${exclude})`)
  }
  let orSplit = null
  const own = pg ? ownerPredPg(filters.owner_user_id, params.length + 1) : ownerPred(filters.owner_user_id)
  if (own.sql) {
    where.push(own.sql)
    params.push(...own.params)
  }
  const eq = (col, val) => {
    if (val == null || val === '') return
    where.push(`${col} = ${bind(String(val))}`)
  }
  eq('user_id', filters.user_id)
  eq('api_key_id', filters.key_id)
  eq('vm_id', filters.vm_id)
  if (filters.session_id || filters.session_key) {
    const ids = sessionFilterIds(filters.session_id || filters.session_key)
    const terms = []
    if (pg) {
      const p = bind(ids)
      terms.push(`outbound_session_id = ANY(${p}::text[]) OR session_id = ANY(${p}::text[])`)
    } else {
      const match = ids.length > 1 ? `IN (${placeholders(ids)})` : '= ?'
      terms.push(`outbound_session_id ${match} OR session_id ${match}`)
      params.push(...ids, ...ids)
    }
    for (const [column, aliases] of [
      ['session_id', sessions?.clients],
      ['outbound_session_id', sessions?.outbound],
    ]) {
      if (!aliases?.size) continue
      const keys = [...aliases.keys()]
      const match = pg ? `= ANY(${bind(keys)}::text[])` : `IN (${keys.map(bind).join(',')})`
      const scopes = Object.fromEntries([...aliases].map(([key, values]) => [key, [...values]]))
      const pairs = bind(JSON.stringify(scopes))
      terms.push(`(${column} ${match} AND jsonb_exists(${pairs}::jsonb -> ${column}, ${SESSION_SCOPE_SQL}))`)
    }
    where.push(`(${terms.join(' OR ')})`)
  }
  eq('path', filters.endpoint)
  eq('protocol', filters.protocol)
  eq('via', filters.via)
  eq('final_state', filters.final_state)
  if (filters.upstream_risk_errors) where.push('upstream_status IN (400, 401, 403, 422)')
  else if (filters.upstream_400) where.push('upstream_status = 400')
  eq('request_id', filters.request_id)
  if (filters.account_id) {
    if (splitOr && !orSplit) {
      orSplit = { colA: 'account_id', colB: 'final_account_id', value: String(filters.account_id) }
    } else if (pg) {
      const p = bind(String(filters.account_id))
      where.push(`(account_id = ${p} OR final_account_id = ${p})`)
    } else {
      where.push('(account_id = ? OR final_account_id = ?)')
      params.push(filters.account_id, filters.account_id)
    }
  }
  if (filters.model) {
    if (splitOr && !orSplit) {
      orSplit = { colA: 'model', colB: 'requested_model', value: String(filters.model) }
    } else if (pg) {
      const p = bind(String(filters.model))
      where.push(`(model = ${p} OR requested_model = ${p})`)
    } else {
      where.push('(model = ? OR requested_model = ?)')
      params.push(filters.model, filters.model)
    }
  }
  const statusCode = clampInt(filters.status_code, 0, 999, null)
  if (statusCode != null) {
    where.push(`status = ${bind(statusCode)}`)
  } else if (filters.exclude_status_200) {
    where.push('(status IS NULL OR status < 200 OR status >= 300)')
  }
  if (filters.model_mismatch) where.push('model_mismatch = 1')
  const minAttempts = clampInt(filters.min_attempt_count, 0, 1000, null)
  if (minAttempts != null) {
    where.push(`COALESCE(attempt_count, 0) >= ${bind(minAttempts)}`)
  }
  if (filters.debug_only) where.push("log_mode = 'debug'")
  // Legacy export `status=error`: the error predicate without picking a class.
  if (filters.errors_only) where.push(ERROR_PRED)
  if (filters.failed_only) where.push(FAILED_ONLY_PRED)
  const start = isoOrNull(filters.start_time)
  if (start) {
    where.push(`created_at >= ${bind(start)}`)
  }
  const end = isoOrNull(filters.end_time)
  if (end) {
    where.push(`created_at < ${bind(end)}`)
  }
  if (filters.q) {
    const like = `%${String(filters.q).slice(0, 100).toLowerCase()}%`
    if (pg) {
      const p = bind(like)
      where.push(
        `(LOWER(path) LIKE ${p} OR LOWER(error_code) LIKE ${p} OR LOWER(error_message) LIKE ${p} OR LOWER(request_id) LIKE ${p} OR LOWER(upstream_type) LIKE ${p})`,
      )
    } else {
      where.push(
        '(LOWER(path) LIKE ? OR LOWER(error_code) LIKE ? OR LOWER(error_message) LIKE ? OR LOWER(request_id) LIKE ? OR LOWER(upstream_type) LIKE ?)',
      )
      params.push(like, like, like, like, like)
    }
  }
  const errorClass = filters.error_class ? String(filters.error_class) : null
  if (errorClass) where.push(ERROR_PRED)
  const muted = mutedClasses(filters, defaultMuted)
  // SQL can only pre-drop ingress auth; every other class is decided per row.
  const rawExcludeSql = excludeErrorClassSql(muted)
  const excludeSql = pg && rawExcludeSql ? rawExcludeSql.replaceAll('IFNULL(', 'COALESCE(') : rawExcludeSql
  if (excludeSql) where.push(excludeSql)
  const blocked = new Set(muted)
  const predicates = []
  if (errorClass) predicates.push((row) => row.error_class === errorClass)
  else if (blocked.size) predicates.push((row) => !row.error_class || !blocked.has(row.error_class))
  if (filters.model_mismatch) predicates.push((row) => effectiveModelMismatch(row) === 1)
  const keep = predicates.length ? (row) => predicates.every((fn) => fn(row)) : null
  return {
    where,
    params,
    orSplit,
    keep,
    sqlOnlySummary: !errorClass && !filters.model_mismatch && muted.every((c) => c === 'auth'),
  }
}

function exportRow(raw) {
  return enrichLogRow({
    ...raw,
    model_mismatch: effectiveModelMismatch(raw),
    ts: raw.created_at,
    ip: raw.ip_address,
    stream: !!raw.stream,
    has_tools: raw.has_tools == null ? null : !!raw.has_tools,
    upstream_type: raw.upstream_type ?? null,
    error_details: parseErrorDetails(raw.error_details),
  })
}

function whereSql(where) {
  return where.length ? `WHERE ${where.join(' AND ')}` : ''
}

function conversationKeyOf(entry) {
  const clientSess = clientSessionIdOf(entry?.session_id)
  if (clientSess) return clientSess
  const outSess = entry?.outbound_session_id != null ? String(entry.outbound_session_id).trim() : ''
  if (outSess) return outSess
  return clientSessionIdOf(entry?.session_key)
}

function queryOwnerKeyIdsSync(db, owner) {
  const ids = []
  if (!owner || !db?.prepare) return ids
  try {
    const rows = db.prepare('SELECT id FROM api_keys WHERE user_id = ? AND deleted_at IS NULL').all(owner)
    for (const r of rows) {
      if (r?.id != null) ids.push(String(r.id))
    }
  } catch {}
  return ids
}

async function queryOwnerKeyIdsAsync(db, owner, { pgPool = null } = {}) {
  if (!owner) return []
  const pool = resolveRepoPgPool(db, pgPool)
  if (pool) {
    try {
      const res = await pool.query('SELECT id FROM api_keys WHERE user_id = $1 AND deleted_at IS NULL', [owner])
      const ids = []
      for (const r of res?.rows || []) {
        if (r?.id != null) ids.push(String(r.id))
      }
      return ids
    } catch {
      return []
    }
  }
  return queryOwnerKeyIdsSync(db, owner)
}

/**
 * Load active API key IDs owned by `ownerUserId`, backed by the shared L1/L2 cache
 * (30s L2 / 15s L1) under the `entity:names:api_keys:` invalidation prefix so any
 * structural `api_keys` write invalidates it immediately across instances.
 */
function loadOwnerKeyIds(db, ownerUserId, { cache = null, bypass = false } = {}) {
  const owner = String(ownerUserId || '').trim()
  if (!owner) return new Set()
  const useCache = !bypass && shouldUseSharedCache(db, cache)
  const client = useCache ? resolveCacheRuntime(cache)?.client : null
  const cacheKey = `${OWNER_KEYS_KEY_PREFIX}${owner}`
  if (client?.enabled) {
    const hit = client.getL1(cacheKey)
    if (hit?.hit) {
      const list = Array.isArray(hit.value?.v) ? hit.value.v : Array.isArray(hit.value) ? hit.value : []
      return new Set(list)
    }
  }
  const ids = queryOwnerKeyIdsSync(db, owner)
  if (client?.enabled) {
    const wrapped = { v: ids }
    client.setL1(cacheKey, wrapped, OWNER_KEYS_L1_TTL_MS, 0, true)
    if (client.hasRedis) {
      client
        .set(cacheKey, wrapped, {
          ttlMs: OWNER_KEYS_TTL_MS,
          l1TtlMs: OWNER_KEYS_L1_TTL_MS,
          jitter: true,
          prefixes: OWNER_KEYS_INVALIDATION_PREFIXES,
        })
        .catch(() => {})
    }
  }
  return new Set(ids)
}

/**
 * Async L1 + Redis L2 cached owner API key IDs loader. Uses native async `pgPool`
 * on cache miss in PostgreSQL mode (0 main-thread `Atomics.wait`) and auto-invalidates
 * whenever `api_keys` is mutated (`entity.invalidateNames('api_keys')`).
 */
export async function loadOwnerKeyIdsAsync(db, ownerUserId, { cache = null, bypass = false, pgPool = null } = {}) {
  const owner = String(ownerUserId || '').trim()
  if (!owner) return new Set()
  const useCache = !bypass && shouldUseSharedCache(db, cache)
  const client = useCache ? resolveCacheRuntime(cache)?.client : null
  const cacheKey = `${OWNER_KEYS_KEY_PREFIX}${owner}`
  if (client?.enabled && typeof client.getOrLoad === 'function') {
    const wrapped = await client.getOrLoad(
      cacheKey,
      async () => ({ v: await queryOwnerKeyIdsAsync(db, owner, { pgPool }) }),
      {
        ttlMs: OWNER_KEYS_TTL_MS,
        l1TtlMs: OWNER_KEYS_L1_TTL_MS,
        jitter: true,
        prefixes: OWNER_KEYS_INVALIDATION_PREFIXES,
        maxL1TtlMs: OWNER_KEYS_L1_TTL_MS,
      },
    )
    const list = Array.isArray(wrapped?.v) ? wrapped.v : Array.isArray(wrapped) ? wrapped : []
    return new Set(list)
  }
  return new Set(await queryOwnerKeyIdsAsync(db, owner, { pgPool }))
}

function entryBelongsToOwner(entry, ownerUserId, getOwnerKeyIds) {
  if (!ownerUserId) return true
  const owner = String(ownerUserId).trim()
  if (!owner) return true
  if (!entry || typeof entry !== 'object') return false
  if (entry.user_id != null && String(entry.user_id) === owner) return true
  if (entry.owner_user_id != null && String(entry.owner_user_id) === owner) return true
  if (entry.vm_owner_user_id != null && String(entry.vm_owner_user_id) === owner) return true
  if (entry.api_key_id != null && entry.api_key_id !== '') {
    const keyIds = typeof getOwnerKeyIds === 'function' ? getOwnerKeyIds() : null
    if (keyIds && keyIds.has(String(entry.api_key_id))) return true
  }
  return false
}

function normalizeLiveRawEntry(entry, now) {
  const live = entry?._live && typeof entry._live === 'object' ? entry._live : null
  const inFlight = entry?.in_flight === true
  const startedAtMs =
    Number(live?.started_at ?? entry?.started_at) ||
    (entry?.created_at && Number.isFinite(Date.parse(entry.created_at)) ? Date.parse(entry.created_at) : now)
  const createdAt =
    entry?.created_at ||
    entry?.ts ||
    (inFlight ? new Date(startedAtMs).toISOString() : new Date(Number(entry?.completed_at) || now).toISOString())
  const vmId = live?.vm_id !== undefined ? live.vm_id : (entry?.vm_id ?? null)
  const accountId = live?.account_id !== undefined ? live.account_id : (entry?.account_id ?? null)
  const attemptCount = live?.attempt_count !== undefined ? live.attempt_count : (entry?.attempt_count ?? null)
  const firstTokenMs = live?.ttft_ms !== undefined ? live.ttft_ms : (entry?.first_token_ms ?? entry?.ttft_ms ?? null)
  const pathVal = entry?.path ?? entry?.endpoint ?? null
  const ipVal = entry?.ip_address ?? entry?.ip ?? entry?.client_ip ?? null
  const sessionId = liveClientId(entry)
  const outboundSessionId = entry?.outbound_session_id ?? null

  const base = {
    ...entry,
    id: entry?.id || `live_${entry?.request_id || ''}`,
    request_id: entry?.request_id != null ? String(entry.request_id) : null,
    created_at: createdAt,
    path: pathVal,
    ip_address: ipVal,
    vm_id: vmId,
    account_id: accountId,
    final_account_id: entry?.final_account_id ?? accountId,
    attempt_count: attemptCount,
    first_token_ms: firstTokenMs,
    session_id: sessionId,
    outbound_session_id: outboundSessionId,
    duration_ms: inFlight ? Math.max(0, now - startedAtMs) : (entry?.duration_ms ?? null),
    status: inFlight ? null : (entry?.status ?? null),
  }
  return inFlight ? { ...base, error_class: null, error_owner: null, error_label: null } : enrichLogRow(base)
}

/**
 * Apply tenant isolation and active query filters to a Redis/local live or recent entry.
 * Returns the normalized (and enriched) row on match so callers can reuse it without
 * running `normalizeLiveRawEntry` / `enrichLogRow` twice, or `null` when filtered out.
 */
function matchAndNormalizeLiveEntry(
  rawEntry,
  filters,
  defaultMuted,
  { now = Date.now(), getOwnerKeyIds = null, sessions = null } = {},
) {
  if (!rawEntry || typeof rawEntry !== 'object' || !rawEntry.request_id) return null
  if (!entryBelongsToOwner(rawEntry, filters.owner_user_id, getOwnerKeyIds)) return null

  const inFlight = rawEntry.in_flight === true
  const row = normalizeLiveRawEntry(rawEntry, now)

  if (filters.user_id && String(row.user_id || '') !== String(filters.user_id)) return null
  const keyFilter = filters.key_id ?? filters.api_key_id
  if (keyFilter && String(row.api_key_id || '') !== String(keyFilter)) return null
  if (filters.vm_id && String(row.vm_id || '') !== String(filters.vm_id)) return null
  if (filters.account_id) {
    const targetAcc = String(filters.account_id)
    if (String(row.account_id || '') !== targetAcc && String(row.final_account_id || '') !== targetAcc) return null
  }
  if (sessions) {
    const direct = [row.outbound_session_id, row.session_id, rawEntry.session_key].some((id) => sessions.direct.has(id))
    const scope = sessionScope(row)
    if (
      !direct &&
      !sessions.clients.get(row.session_id)?.has(scope) &&
      !sessions.outbound.get(row.outbound_session_id)?.has(scope)
    )
      return null
  }
  if (filters.endpoint && String(row.path || '') !== String(filters.endpoint)) return null
  if (filters.protocol && String(row.protocol || '') !== String(filters.protocol)) return null
  if (filters.via && String(row.via || '') !== String(filters.via)) return null
  if (filters.final_state) {
    if (inFlight || String(row.final_state || '') !== String(filters.final_state)) return null
  }
  if (filters.request_id && String(row.request_id || '') !== String(filters.request_id)) return null
  if (filters.model) {
    const targetModel = String(filters.model)
    if (String(row.model || '') !== targetModel && String(row.requested_model || '') !== targetModel) return null
  }

  const statusCode = clampInt(filters.status_code ?? filters.statusCode, 0, 999, null)
  if (statusCode != null) {
    if (inFlight || row.status == null || Number(row.status) !== statusCode) return null
  } else if (filters.status != null && filters.status !== '') {
    const rawStatus = String(filters.status).trim().toLowerCase()
    if (rawStatus === 'in_flight' || rawStatus === 'inflight') {
      if (!inFlight) return null
    } else if (rawStatus === 'ok' || rawStatus === 'success') {
      if (inFlight || row.status == null || Number(row.status) < 200 || Number(row.status) >= 400 || isErrorRow(row)) {
        return null
      }
    } else if (rawStatus === 'error') {
      if (inFlight || !isErrorRow(row)) return null
    } else if (/^\d+$/.test(rawStatus)) {
      if (inFlight || row.status == null || Number(row.status) !== Number(rawStatus)) return null
    }
  } else if (filters.exclude_status_200) {
    if (inFlight) return null
    if (row.status != null && Number(row.status) >= 200 && Number(row.status) < 300) return null
  }

  if (filters.upstream_risk_errors) {
    if (inFlight || !UPSTREAM_RISK_STATUSES.has(Number(row.upstream_status))) return null
  } else if (filters.upstream_400) {
    if (inFlight || Number(row.upstream_status) !== 400) return null
  }

  if (filters.model_mismatch) {
    if (inFlight || effectiveModelMismatch(row) !== 1) return null
  }

  const minAttempts = clampInt(filters.min_attempt_count, 0, 1000, null)
  if (minAttempts != null) {
    if ((Number(row.attempt_count) || 0) < minAttempts) return null
  }

  const rawMinLatency = filters.min_latency ?? filters.minLatency ?? filters.min_duration_ms
  if (rawMinLatency != null && rawMinLatency !== '') {
    const minLatency = Number(rawMinLatency)
    if (Number.isFinite(minLatency) && minLatency > 0) {
      if (inFlight || row.duration_ms == null || Number(row.duration_ms) < minLatency) return null
    }
  }

  if (filters.debug_only && row.log_mode !== 'debug') return null
  if (filters.errors_only && (inFlight || !isErrorRow(row))) return null
  if (filters.failed_only) {
    if (inFlight) return null
    const non2xx = row.status == null || Number(row.status) < 200 || Number(row.status) >= 300
    const badFinal = row.final_state != null && row.final_state !== '' && row.final_state !== 'verified'
    if (!non2xx && !badFinal && !isErrorRow(row)) return null
  }

  const start = isoOrNull(filters.start_time)
  const end = isoOrNull(filters.end_time)
  if (start || end) {
    const entryMs = Date.parse(row.created_at)
    if (!Number.isFinite(entryMs)) return null
    if (start && entryMs < Date.parse(start)) return null
    if (end && entryMs >= Date.parse(end)) return null
  }

  if (filters.q) {
    const needle = String(filters.q).slice(0, 100).toLowerCase()
    const hay = [row.path, row.error_code, row.error_message, row.request_id, row.upstream_type]
      .filter((v) => v != null && v !== '')
      .map((v) => String(v).toLowerCase())
    if (!hay.some((s) => s.includes(needle))) return null
  }

  const errorClass = filters.error_class ? String(filters.error_class) : null
  if (errorClass) {
    if (inFlight || row.error_class !== errorClass) return null
  } else {
    const muted = mutedClasses(filters, defaultMuted)
    if (muted.length && !inFlight && row.error_class && muted.includes(row.error_class)) return null
  }

  return row
}

function liveEntryToUsageLogRow(rawEntry, names, now = Date.now(), normalizedRow = null) {
  const inFlight = rawEntry.in_flight === true
  const row = normalizedRow || normalizeLiveRawEntry(rawEntry, now)
  const viewRow = toUsageLogRow(row, names, [])
  if (inFlight) {
    const live = rawEntry._live && typeof rawEntry._live === 'object' ? rawEntry._live : {}
    const startedAtMs =
      Number(live.started_at ?? rawEntry.started_at) ||
      (Number.isFinite(Date.parse(viewRow.createdAt)) ? Date.parse(viewRow.createdAt) : now)
    const liveVmId = live.vm_id ?? viewRow.vmId ?? null
    const liveAccountId = live.account_id ?? viewRow.accountId ?? null
    const liveSlotView = resolveLogSlotView(liveVmId, liveAccountId, names)
    const resolvedSlotOrAccount =
      liveSlotView.vmCode ||
      (liveVmId ? (names.vms.get(liveVmId) ?? null) : null) ||
      liveSlotView.vmEmail ||
      (liveAccountId ? (names.accounts.get(liveAccountId) ?? null) : null) ||
      null
    const rawActiveProvider = live.active_provider != null ? String(live.active_provider).trim() : ''
    const isGenericProvider =
      rawActiveProvider !== '' &&
      (GENERIC_LIVE_PROVIDERS.has(rawActiveProvider.toLowerCase()) || isGeminiRawId(rawActiveProvider))
    const activeProvider =
      (rawActiveProvider && !isGenericProvider ? rawActiveProvider : null) ||
      resolvedSlotOrAccount ||
      rawActiveProvider ||
      null
    const attemptCount = num(live.attempt_count ?? viewRow.attemptCount ?? 0)
    const ttftMs = nullableNum(live.ttft_ms ?? viewRow.ttftMs)
    viewRow.statusCode = null
    viewRow.durationMs = Math.max(0, now - startedAtMs)
    viewRow.attemptCount = attemptCount
    viewRow.ttftMs = ttftMs
    viewRow.vmId = liveVmId
    viewRow.vmName = liveSlotView.vmName
    viewRow.vmCode = liveSlotView.vmCode
    viewRow.vmEmail = liveSlotView.vmEmail
    viewRow.vmDisplayName = liveSlotView.vmDisplayName
    viewRow.accountId = liveAccountId
    viewRow.providerName = liveSlotView.providerName
    viewRow.in_flight = true
    viewRow.inFlight = true
    viewRow._live = {
      phase: String(live.phase || rawEntry.phase || 'routing'),
      attempt_count: attemptCount,
      started_at: startedAtMs,
      ttft_ms: ttftMs,
      vm_id: liveVmId,
      account_id: liveAccountId,
      active_provider: activeProvider,
    }
    return viewRow
  }
  viewRow.in_flight = false
  viewRow.inFlight = false
  return viewRow
}

function mapRawActiveSessionRow(r, names) {
  const slotView = resolveLogSlotView(r.vm_id, r.account, names)
  return {
    sessionId: r.sid,
    /** Session filter that finds every request of this conversation. */
    filterId: r.outbound_ids || r.sid,
    oneOff: r.one_off === 1,
    clientSessionId: clientSessionIdOf(r.client_session_id),
    userName: r.user_id ? (names.users.get(r.user_id) ?? null) : null,
    keyName: r.api_key_id ? (names.keys.get(r.api_key_id) ?? null) : null,
    providerName: slotView.providerName,
    vmId: r.vm_id ?? null,
    vmName: slotView.vmName,
    vmCode: slotView.vmCode,
    vmEmail: slotView.vmEmail,
    vmDisplayName: slotView.vmDisplayName,
    model: r.model ?? null,
    firstAt: r.first_at,
    lastAt: r.last_at,
    requests: num(r.requests),
    lastStatus: nullableNum(r.status),
    lastDurationMs: nullableNum(r.duration_ms),
    totalTokens: num(r.tokens),
    totalCost: num(r.cost),
  }
}

function finalizeListPage(matches, limit, exhausted, lastScanned) {
  let page
  let next
  let hasMore
  if (matches.length > limit) {
    page = matches.slice(0, limit)
    next = page[page.length - 1]
    hasMore = true
  } else if (exhausted) {
    page = matches
    next = null
    hasMore = false
  } else {
    page = matches
    next = lastScanned
    hasMore = true
  }
  return {
    page,
    nextCursor: next ? { createdAt: next.created_at, id: next.id } : null,
    hasMore,
  }
}

const SUMMARY_SELECT_COLUMNS = `
        SELECT COUNT(*) AS requests,
               COALESCE(SUM(CASE WHEN ${SUCCESS_PRED} THEN 1 ELSE 0 END), 0) AS success,
               COALESCE(SUM(CASE WHEN ${ERROR_PRED} THEN 1 ELSE 0 END), 0) AS errors,
               COALESCE(SUM(total_cost), 0) AS cost,
               COALESCE(SUM(actual_cost), 0) AS actual_cost,
               COALESCE(SUM(input_tokens), 0) AS input_tokens,
               COALESCE(SUM(output_tokens), 0) AS output_tokens,
               COALESCE(SUM(cache_creation_tokens), 0) AS cache_creation_tokens,
               COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
               COALESCE(SUM(cache_creation_5m_tokens), 0) AS cache_creation_5m_tokens,
               COALESCE(SUM(cache_creation_1h_tokens), 0) AS cache_creation_1h_tokens,
               COALESCE(SUM(${PROMPT_TOKENS_SQL}), 0) AS prompt_tokens,
               AVG(duration_ms) AS avg_duration_ms,
               AVG(first_token_ms) AS avg_ttft_ms`

function aggregateScannedSummaryRows(rawRows, keep) {
  const rows = (rawRows || []).map(enrichLogRow).filter(keep)
  const acc = {
    requests: rows.length,
    success: 0,
    errors: 0,
    cost: 0,
    actual_cost: 0,
    input_tokens: 0,
    output_tokens: 0,
    cache_creation_tokens: 0,
    cache_read_tokens: 0,
    cache_creation_5m_tokens: 0,
    cache_creation_1h_tokens: 0,
    prompt_tokens: 0,
  }
  let durSum = 0
  let durN = 0
  let ttftSum = 0
  let ttftN = 0
  for (const r of rows) {
    if (r.error_class) acc.errors++
    else if (r.status != null && r.status < 400) acc.success++
    acc.cost += num(r.total_cost)
    acc.actual_cost += num(r.actual_cost)
    for (const k of [
      'input_tokens',
      'output_tokens',
      'cache_creation_tokens',
      'cache_read_tokens',
      'cache_creation_5m_tokens',
      'cache_creation_1h_tokens',
      'prompt_tokens',
    ])
      acc[k] += num(r[k])
    if (r.duration_ms != null) {
      durSum += num(r.duration_ms)
      durN++
    }
    if (r.first_token_ms != null) {
      ttftSum += num(r.first_token_ms)
      ttftN++
    }
  }
  return toSummary({
    ...acc,
    avg_duration_ms: durN ? durSum / durN : null,
    avg_ttft_ms: ttftN ? ttftSum / ttftN : null,
  })
}

function formatOverviewResult(today, yesterday, activeSessions, rpm) {
  const avg = (v) => (v == null ? null : Math.round(Number(v)))
  const input = num(today?.input_tokens)
  const output = num(today?.output_tokens)
  const cacheRead = num(today?.cache_read_tokens)
  const cacheCreation = num(today?.cache_creation_tokens)
  const prompt = num(today?.prompt_tokens)
  return {
    activeSessions: num(activeSessions),
    rpm: num(rpm),
    todayRequests: num(today?.requests),
    todayCost: num(today?.cost),
    todayActualCost: num(today?.actual_cost),
    todayErrors: num(today?.errors),
    todayTokens: input + output + cacheRead + cacheCreation,
    todayInputTokens: input,
    todayOutputTokens: output,
    todayCacheReadTokens: cacheRead,
    todayCacheCreationTokens: cacheCreation,
    todayCacheCreation5mTokens: num(today?.cache_creation_5m_tokens),
    todayCacheCreation1hTokens: num(today?.cache_creation_1h_tokens),
    todayCacheHitRate: prompt > 0 ? Math.min(1, cacheRead / prompt) : 0,
    todayAvgDurationMs: avg(today?.avg_duration_ms),
    todayAvgTtftMs: avg(today?.avg_ttft_ms),
    yesterdayRequests: num(yesterday?.requests),
    yesterdayCost: num(yesterday?.cost),
    yesterdayAvgDurationMs: avg(yesterday?.avg_duration_ms),
  }
}

function comparePageRows(a, b) {
  const ta = a.created_at ?? a.createdAt
  const tb = b.created_at ?? b.createdAt
  if (ta !== tb) return ta > tb ? -1 : 1
  const flight = Number(Boolean(b.in_flight)) - Number(Boolean(a.in_flight))
  if (flight || a.id === b.id) return flight
  return a.id > b.id ? -1 : 1
}

export class UsageLogsView {
  /**
   * @param {import('../pg/pg-sync-db.mjs').PgSyncDb} db
   * @param {{ mutedErrorClasses?: string[], cache?: any, pgPool?: any }} [opts] settings default mute list
   */
  constructor(db = getDb(), { mutedErrorClasses = DEFAULT_MUTED_ERROR_CLASSES, cache = null, pgPool = null } = {}) {
    this.db = db
    this.mutedErrorClasses = Array.isArray(mutedErrorClasses) ? mutedErrorClasses.slice() : []
    this._cache = cache
    this._pgPool = pgPool || null
  }

  _resolvePgPool(explicitPgPool = null) {
    return resolveRepoPgPool(this.db, explicitPgPool ?? this._pgPool)
  }

  _sessionHistory(filters, pool) {
    const { sql, params } = sessionLookup(filters, Boolean(pool))
    if (pool) return pool.query(sql, params).then((res) => res.rows)
    return this.db.prepare(sql).all(...params)
  }

  _storedSessions(filters) {
    if (!filters.session_id && !filters.session_key) return null
    return filters._sessions ?? resolveSessions(filters, this._sessionHistory(filters, null))
  }

  async withSessionMappings(filters) {
    if (!filters.session_id && !filters.session_key) return filters
    const { sessions } = await this._liveContext(filters, this._resolvePgPool(), this._cache, Date.now())
    return { ...filters, _sessions: sessions }
  }

  async _liveContext(filters, pool, cache, now, includeLive = false, snapshotIds = []) {
    const owner = filters.owner_user_id
    const filtered = Boolean(filters.session_id || filters.session_key)
    if (!includeLive && !filtered) return { sessions: null }
    const liveLogs = resolveCacheRuntime(cache)?.liveLogs
    const loadLive = async () => {
      if (!liveLogs?.listLiveAndRecent) return []
      try {
        const entries = await liveLogs.listLiveAndRecent({
          // A pre-filter top-N would make older streams unreachable on later pages.
          sessionScan: true,
          snapshotIds,
          includeRecent: true,
          now,
        })
        return Array.isArray(entries) ? entries : []
      } catch {
        return []
      }
    }
    const [live, keys, history] = await Promise.all([
      loadLive(),
      owner ? loadOwnerKeyIdsAsync(this.db, owner, { cache, pgPool: pool }) : null,
      filtered ? this._sessionHistory(filters, pool) : [],
    ])
    const getOwnerKeyIds = () => keys
    const sessions = filtered ? resolveSessions(filters, history, live, getOwnerKeyIds) : null
    return { live, getOwnerKeyIds, sessions }
  }

  /**
   * One page, newest first, keyset on `(created_at DESC, id DESC)`.
   * When classes are filtered in JS the scan reads at most SCAN_CAP rows; if
   * that cap is hit before `limit` matches, the cursor points at the last
   * scanned row and `hasMore` stays true so the client keeps paging.
   */
  listBatch(filters = {}) {
    const limit = clampInt(filters.limit, 1, LIST_LIMIT_MAX, LIST_LIMIT_DEFAULT)
    const sessions = this._storedSessions(filters)
    const { where, params, orSplit, keep } = buildFilter(filters, this.mutedErrorClasses, { splitOr: true, sessions })
    let cursor =
      filters.cursor_created_at && filters.cursor_id
        ? { createdAt: String(filters.cursor_created_at), id: String(filters.cursor_id) }
        : null
    const matches = []
    let scanned = 0
    let lastScanned = null
    let exhausted = false
    while (matches.length <= limit) {
      const want = keep ? SCAN_CHUNK : limit + 1 - matches.length
      const w = where.slice()
      const p = params.slice()
      if (cursor && !scanned && cursor.id.startsWith(INFLIGHT_CURSOR)) {
        w.push('created_at <= ?')
        p.push(cursor.createdAt)
      } else if (cursor) {
        w.push('(created_at < ? OR (created_at = ? AND id < ?))')
        p.push(cursor.createdAt, cursor.createdAt, cursor.id)
      }
      let rows
      if (orSplit) {
        // Two mutually exclusive top-N branches avoid PG single-OR selectivity blowups
        // and dormant-entity full scans without adding high-write-amplification indexes.
        const wA = [...w, `${orSplit.colA} = ?`]
        const pA = [...p, orSplit.value, want]
        const wB = [...w, `${orSplit.colB} = ?`, `(${orSplit.colA} IS NULL OR ${orSplit.colA} <> ?)`]
        const pB = [...p, orSplit.value, orSplit.value, want]
        rows = this.db
          .prepare(
            `SELECT * FROM (SELECT * FROM usage_logs ${whereSql(wA)} ORDER BY created_at DESC, id DESC LIMIT ?) AS u1 ` +
              `UNION ALL ` +
              `SELECT * FROM (SELECT * FROM usage_logs ${whereSql(wB)} ORDER BY created_at DESC, id DESC LIMIT ?) AS u2 ` +
              `ORDER BY created_at DESC, id DESC LIMIT ?`,
          )
          .all(...pA, ...pB, want)
      } else {
        rows = this.db
          .prepare(`SELECT * FROM usage_logs ${whereSql(w)} ORDER BY created_at DESC, id DESC LIMIT ?`)
          .all(...p, want)
      }
      for (const raw of rows) {
        scanned++
        lastScanned = raw
        const row = enrichLogRow(raw)
        if (keep && !keep(row)) continue
        matches.push(row)
        if (matches.length > limit) break
      }
      if (matches.length > limit) break
      if (rows.length < want) {
        exhausted = true
        break
      }
      if (scanned >= SCAN_CAP) break
      cursor = { createdAt: lastScanned.created_at, id: lastScanned.id }
    }

    let evidenceAttempts = []
    if (matches.length === 0 && !cursor && filters.request_id) {
      const reqId = String(filters.request_id).trim()
      if (reqId) {
        const evidence = getRefusalEvidence(this.db, reqId)
        if (evidence?.summary) {
          const ownerOk =
            !filters.owner_user_id || evidenceSummaryBelongsToOwner(this.db, evidence.summary, filters.owner_user_id)
          if (ownerOk) {
            const matched = matchAndNormalizeLiveEntry(
              evidence.summary,
              { ...filters, owner_user_id: null },
              this.mutedErrorClasses,
              { sessions },
            )
            if (matched) {
              const row = enrichLogRow(evidence.summary)
              if (!keep || keep(row)) {
                matches.push(row)
                evidenceAttempts = evidence.attempts || []
              }
            }
          }
        }
      }
    }

    const { page, nextCursor, hasMore } = finalizeListPage(matches, limit, exhausted, lastScanned)
    if (filters._rawRows === true) {
      const requestIds = uniq(page.map((r) => r.request_id))
      let attempts = requestIds.length
        ? this.db
            .prepare(
              `SELECT * FROM request_attempts WHERE request_id IN (${placeholders(requestIds)}) ORDER BY request_id, attempt_no`,
            )
            .all(...requestIds)
        : []
      if (attempts.length === 0 && evidenceAttempts.length > 0) {
        attempts = evidenceAttempts
      }
      return {
        _rawRows: true,
        rows: page,
        attempts,
        nextCursor,
        hasMore,
      }
    }
    return {
      logs: this._hydrate(page, evidenceAttempts),
      nextCursor,
      hasMore,
    }
  }

  async _pageAttempts(pool, rows) {
    const ids = uniq(rows.map((row) => row.request_id))
    if (!ids.length) return []
    if (pool) {
      const result = await pool.query(
        'SELECT * FROM request_attempts WHERE request_id = ANY($1::text[]) ORDER BY request_id, attempt_no',
        [ids.map(String)],
      )
      return result.rows
    }
    return this.db
      .prepare(
        `SELECT * FROM request_attempts WHERE request_id IN (${placeholders(ids)}) ORDER BY request_id, attempt_no`,
      )
      .all(...ids)
  }

  async _listBatchPgAsync(pgPool, filters = {}) {
    const limit = clampInt(filters.limit, 1, LIST_LIMIT_MAX, LIST_LIMIT_DEFAULT)
    const sessions =
      filters._sessions === undefined
        ? (await this._liveContext(filters, pgPool, this._cache, Date.now())).sessions
        : filters._sessions
    const { where, params, orSplit, keep } = buildFilter(filters, this.mutedErrorClasses, {
      splitOr: true,
      pg: true,
      sessions,
    })
    let cursor =
      filters.cursor_created_at && filters.cursor_id
        ? { createdAt: String(filters.cursor_created_at), id: String(filters.cursor_id) }
        : null
    const matches = []
    let scanned = 0
    let lastScanned = null
    let exhausted = false
    while (matches.length <= limit) {
      const want = keep ? SCAN_CHUNK : limit + 1 - matches.length
      const w = where.slice()
      const p = params.slice()
      if (cursor && !scanned && cursor.id.startsWith(INFLIGHT_CURSOR)) {
        w.push(`created_at <= $${p.push(cursor.createdAt)}`)
      } else if (cursor) {
        const pCurTs = `$${p.push(cursor.createdAt)}`
        const pCurId = `$${p.push(cursor.id)}`
        w.push(`(created_at, id) < (${pCurTs}, ${pCurId})`)
      }
      let res
      if (orSplit) {
        // Two mutually exclusive top-N branches avoid PG single-OR selectivity blowups
        // and dormant-entity full scans without adding high-write-amplification indexes.
        const pVal = `$${p.push(orSplit.value)}`
        const pWant = `$${p.push(want)}`
        const wA = [...w, `${orSplit.colA} = ${pVal}`]
        const wB = [...w, `${orSplit.colB} = ${pVal}`, `(${orSplit.colA} IS NULL OR ${orSplit.colA} <> ${pVal})`]
        res = await pgPool.query(
          `SELECT * FROM (SELECT * FROM usage_logs ${whereSql(wA)} ORDER BY created_at DESC, id DESC LIMIT ${pWant}) AS u1 ` +
            `UNION ALL ` +
            `SELECT * FROM (SELECT * FROM usage_logs ${whereSql(wB)} ORDER BY created_at DESC, id DESC LIMIT ${pWant}) AS u2 ` +
            `ORDER BY created_at DESC, id DESC LIMIT ${pWant}`,
          p,
        )
      } else {
        const pWant = `$${p.push(want)}`
        res = await pgPool.query(
          `SELECT * FROM usage_logs ${whereSql(w)} ORDER BY created_at DESC, id DESC LIMIT ${pWant}`,
          p,
        )
      }
      const rows = res?.rows || []
      for (const raw of rows) {
        scanned++
        lastScanned = raw
        const row = enrichLogRow(raw)
        if (keep && !keep(row)) continue
        matches.push(row)
        if (matches.length > limit) break
      }
      if (matches.length > limit) break
      if (rows.length < want) {
        exhausted = true
        break
      }
      if (scanned >= SCAN_CAP) break
      cursor = { createdAt: lastScanned.created_at, id: lastScanned.id }
    }

    let evidenceAttempts = []
    if (matches.length === 0 && !cursor && filters.request_id) {
      const reqId = String(filters.request_id).trim()
      if (reqId) {
        const evidence = await getRefusalEvidencePgAsync(pgPool, reqId)
        if (evidence?.summary) {
          const ownerOk =
            !filters.owner_user_id ||
            (await evidenceSummaryBelongsToOwnerPgAsync(pgPool, evidence.summary, filters.owner_user_id))
          if (ownerOk) {
            const matched = matchAndNormalizeLiveEntry(
              evidence.summary,
              { ...filters, owner_user_id: null },
              this.mutedErrorClasses,
              { sessions },
            )
            if (matched) {
              const row = enrichLogRow(evidence.summary)
              if (!keep || keep(row)) {
                matches.push(row)
                evidenceAttempts = evidence.attempts || []
              }
            }
          }
        }
      }
    }

    const { page, nextCursor, hasMore } = finalizeListPage(matches, limit, exhausted, lastScanned)
    let attempts = await this._pageAttempts(pgPool, page)
    if (attempts.length === 0 && evidenceAttempts.length > 0) {
      attempts = evidenceAttempts
    }
    return {
      _rawRows: true,
      rows: page,
      attempts,
      nextCursor,
      hasMore,
    }
  }

  /**
   * Async list endpoint powering `GET /api/panel/usage-logs`:
   * - Every page uses one cursor across live, recent and persisted rows. PG wins
   *   on request_id before live hydration and the same tenant filters apply throughout.
   * - Resolves display names via `EntityCache.getEntityNames` (L1 + Redis L2, 60s TTL),
   *   collapsing 5s polling from 6+ PG queries down to 1–2.
   */
  async listBatchAsync(
    filters = {},
    { baseLoader = null, cache = this._cache, now = Date.now(), pgPool = this._pgPool } = {},
  ) {
    const limit = clampInt(filters.limit, 1, LIST_LIMIT_MAX, LIST_LIMIT_DEFAULT)
    const runtime = resolveCacheRuntime(cache)
    const client = runtime?.client ?? runtime?.liveLogs?.cache
    const token = /^~page:([a-f0-9]{64}):/.exec(filters.cursor_id || '')
    let snapshot = null
    if (token) {
      const key = `log-page:${token[1]}`
      const saved = localPages.get(key).value ?? (await client?.get(key))?.value
      if (!saved) throw cursorExpired()
      snapshot = new Map(saved)
      filters = { ...filters, cursor_id: filters.cursor_id.slice(token[0].length) }
    }
    const cursorId = String(filters.cursor_id || '')
    const cursor =
      filters.cursor_created_at && cursorId
        ? {
            createdAt: filters.cursor_created_at,
            in_flight: cursorId.startsWith(INFLIGHT_CURSOR),
            id: cursorId.startsWith(INFLIGHT_CURSOR) ? cursorId.slice(INFLIGHT_CURSOR.length) : cursorId,
          }
        : null
    const pool = this._resolvePgPool(pgPool)
    const pending = snapshot
      ? [...snapshot.keys()].filter((id) => !cursor || comparePageRows(snapshot.get(id), cursor) > 0)
      : []
    const unresolved = new Set(pending)
    const { live, getOwnerKeyIds, sessions } = await this._liveContext(filters, pool, cache, now, true, pending)
    const candidates = new Map()
    const persistedFilters = { ...filters, owner_user_id: null }
    const add = (entry, persisted = false) => {
      const id = entry?.request_id
      if (!id || (snapshot && !snapshot.has(id))) return
      // A display filter may hide a row, but only a tenant-verified source can
      // resolve a pinned position. The persisted query already applies ownerPred.
      if (snapshot && (persisted || entryBelongsToOwner(entry, filters.owner_user_id, getOwnerKeyIds))) {
        unresolved.delete(id)
      }
      const row = matchAndNormalizeLiveEntry(entry, persisted ? persistedFilters : filters, this.mutedErrorClasses, {
        now,
        getOwnerKeyIds,
        sessions,
      })
      if (row) candidates.set(id, { entry, row, persisted })
    }
    for (const entry of live) add(entry)

    // Probe the tenant's full history before the keyset read. A persisted row wins
    // even when the cursor or a display filter puts it outside the current page.
    const ids = snapshot ? pending : [...candidates.keys()]
    if (ids.length) {
      const owner = pool ? ownerPredPg(filters.owner_user_id, 1) : ownerPred(filters.owner_user_id)
      const params = [...owner.params]
      const predicate = pool ? `= ANY($${params.push(ids)}::text[])` : `IN (${placeholders(ids)})`
      const sql = `SELECT ${snapshot ? '*' : 'request_id'} FROM usage_logs WHERE ${owner.sql ? `(${owner.sql}) AND ` : ''}request_id ${predicate}`
      const persisted = pool ? (await pool.query(sql, params)).rows : this.db.prepare(sql).all(...params, ...ids)
      for (const entry of persisted) {
        candidates.delete(entry.request_id)
        if (snapshot) add(entry, true)
      }
    }
    if (unresolved.size) throw cursorExpired()
    // Freeze positions only. Payloads, status and tenant visibility are evaluated anew on every page.
    const keys =
      snapshot ??
      new Map(
        [...candidates].map(([req, { row }]) => [
          req,
          {
            createdAt: row.created_at,
            in_flight: Boolean(row.in_flight),
            id: row.id,
          },
        ]),
      )
    const rawFilters = { ...filters, _rawRows: true, _sessions: sessions, _pinned: [...keys.keys()] }
    const baseRes =
      typeof baseLoader === 'function'
        ? await baseLoader(rawFilters)
        : pool
          ? await this._listBatchPgAsync(pool, rawFilters)
          : this.listBatch(rawFilters)
    const loadedIds = new Set((baseRes?.rows ?? baseRes?.logs ?? []).map((r) => r.request_id ?? r.requestId))
    let filteredLive = []
    for (const [req, item] of candidates) {
      if (loadedIds.has(req)) continue
      const key = keys.get(req)
      if (cursor && comparePageRows(key, cursor) <= 0) continue
      if (baseRes?.nextCursor && comparePageRows(key, baseRes.nextCursor) > 0) continue
      filteredLive.push({ ...item, key })
    }
    filteredLive.sort((a, b) => comparePageRows(a.key, b.key))
    filteredLive.splice(limit + 1)

    // Hydrate DB rows + deduplicated filtered live/recent entries using ONE batched EntityCache lookup.
    let pgLogs
    if (baseRes && baseRes._rawRows === true) {
      const completed = filteredLive.filter((item) => item.persisted).map((item) => item.row)
      filteredLive = filteredLive.filter((item) => !item.persisted)
      const rows = [...baseRes.rows, ...completed]
      const attempts = [...(baseRes.attempts ?? []), ...(await this._pageAttempts(pool, completed))]
      const [names, continuations] = await Promise.all([
        lookupNamesAsync(
          this.db,
          {
            userIds: [...rows.map((r) => r.user_id), ...filteredLive.map((item) => item.entry.user_id)],
            keyIds: [...rows.map((r) => r.api_key_id), ...filteredLive.map((item) => item.entry.api_key_id)],
            vmIds: [
              ...rows.map((r) => r.vm_id),
              ...attempts.map((a) => a.vm_id),
              ...filteredLive.map((item) => item.entry._live?.vm_id ?? item.entry.vm_id),
            ],
            accountIds: [
              ...rows.map((r) => r.final_account_id || r.account_id),
              ...attempts.map((a) => a.account_id),
              ...filteredLive.map(
                (item) => item.entry._live?.account_id ?? item.entry.final_account_id ?? item.entry.account_id,
              ),
            ],
          },
          { cache, pgPool: pool },
        ),
        loadToolContinuationsAsync(this.db, rows, { pgPool: pool }),
      ])
      pgLogs = this._hydrateWithNames(rows, attempts, names, continuations).map((row) => ({
        ...row,
        in_flight: false,
        inFlight: false,
      }))
      if (!keys.size) {
        return {
          logs: pgLogs,
          nextCursor: baseRes.nextCursor ?? null,
          hasMore: Boolean(baseRes.hasMore),
        }
      }
      return this._mergePageWithLive({
        keys,
        client,
        pgLogs,
        filteredLive,
        names,
        limit,
        baseRes,
        now,
      })
    }

    // Fallback path when a custom baseLoader returned already-hydrated `{ logs, nextCursor, hasMore }`.
    pgLogs = (Array.isArray(baseRes?.logs) ? baseRes.logs : []).map((row) => ({
      ...row,
      in_flight: row.in_flight === true,
      inFlight: row.in_flight === true || row.inFlight === true,
    }))
    if (!keys.size) {
      return {
        logs: pgLogs,
        nextCursor: baseRes?.nextCursor ?? null,
        hasMore: Boolean(baseRes?.hasMore),
      }
    }
    const liveNames = await lookupNamesAsync(
      this.db,
      {
        userIds: filteredLive.map((item) => item.entry.user_id),
        keyIds: filteredLive.map((item) => item.entry.api_key_id),
        vmIds: filteredLive.map((item) => item.entry._live?.vm_id ?? item.entry.vm_id),
        accountIds: filteredLive.map(
          (item) => item.entry._live?.account_id ?? item.entry.final_account_id ?? item.entry.account_id,
        ),
      },
      { cache, pgPool: pool },
    )
    return this._mergePageWithLive({
      keys,
      client,
      pgLogs,
      filteredLive,
      names: liveNames,
      limit,
      baseRes,
      now,
    })
  }

  async _mergePageWithLive({ pgLogs, filteredLive, names, limit, baseRes, now, keys, client }) {
    const logs = filteredLive.map(({ entry, row }) => liveEntryToUsageLogRow(entry, names, now, row))
    logs.push(...pgLogs)
    const keyOf = (row) => keys.get(row.requestId) ?? row
    logs.sort((a, b) => comparePageRows(keyOf(a), keyOf(b)))
    let nextCursor = baseRes?.nextCursor ?? null
    let hasMore = Boolean(baseRes?.hasMore)
    if (logs.length > limit) {
      logs.length = limit
      const last = keyOf(logs.at(-1))
      const id = last.in_flight ? `${INFLIGHT_CURSOR}${last.id}` : last.id
      nextCursor = { createdAt: last.createdAt, id }
      hasMore = true
    }
    if (nextCursor && [...keys.values()].some((key) => key.createdAt <= nextCursor.createdAt)) {
      const positions = [...keys]
      const token = createHash('sha256').update(JSON.stringify(positions)).digest('hex')
      const key = `log-page:${token}`
      localPages.set(key, positions, PAGE_TTL_MS)
      if (client?.hasRedis) await client.set(key, positions, { ttlMs: PAGE_TTL_MS })
      nextCursor = { ...nextCursor, id: `~page:${token}:${nextCursor.id}` }
    }
    return { logs, nextCursor, hasMore }
  }

  _hydrateWithNames(rows, attempts, names, continuations = null) {
    if (!rows.length) return []
    const chains = new Map()
    for (const a of attempts) {
      const list = chains.get(a.request_id) || []
      list.push(a)
      chains.set(a.request_id, list)
    }
    return rows.map((row) => {
      const own = (row.request_id && chains.get(row.request_id)) || []
      const ownWithinRow = own.filter((a) => attemptWithinRow(a, row))
      const chain = ownWithinRow.map((a) => toProviderChainItem(a, names))
      const mergedTools = (row.request_id && continuations?.get(String(row.request_id))) || []
      return toUsageLogRow(row, names, chain, mergedTools, ownWithinRow)
    })
  }

  /** Names + provider chains for a whole page: one attempts query, one lookup per entity kind. */
  _hydrate(rows, fallbackAttempts = []) {
    if (!rows.length) return []
    const requestIds = uniq(rows.map((r) => r.request_id))
    let attempts = requestIds.length
      ? this.db
          .prepare(
            `SELECT * FROM request_attempts WHERE request_id IN (${placeholders(requestIds)}) ORDER BY request_id, attempt_no`,
          )
          .all(...requestIds)
      : []
    if (attempts.length === 0 && fallbackAttempts.length > 0) {
      attempts = fallbackAttempts
    }
    const names = lookupNames(
      this.db,
      {
        userIds: rows.map((r) => r.user_id),
        keyIds: rows.map((r) => r.api_key_id),
        vmIds: [...rows.map((r) => r.vm_id), ...attempts.map((a) => a.vm_id)],
        accountIds: [...rows.map((r) => r.final_account_id || r.account_id), ...attempts.map((a) => a.account_id)],
      },
      { cache: this._cache },
    )
    const continuations = loadToolContinuations(this.db, rows)
    return this._hydrateWithNames(rows, attempts, names, continuations)
  }

  /**
   * Totals for the current filters. SQL-only when muting is limited to the
   * SQL-expressible `auth` class; otherwise aggregates the newest
   * SUMMARY_SCAN_CAP rows after JS classification.
   */
  summary(filters = {}) {
    const { where, params, keep, sqlOnlySummary } = buildFilter(filters, this.mutedErrorClasses, {
      sessions: this._storedSessions(filters),
    })
    const cond = whereSql(where)
    if (sqlOnlySummary) {
      const row = this.db.prepare(`${SUMMARY_SELECT_COLUMNS}\n        FROM usage_logs ${cond}\n      `).get(...params)
      return toSummary(row)
    }
    const rawRows = this.db
      .prepare(
        `SELECT *, (${PROMPT_TOKENS_SQL}) AS prompt_tokens FROM usage_logs ${cond} ORDER BY created_at DESC, id DESC LIMIT ?`,
      )
      .all(...params, SUMMARY_SCAN_CAP)
    return aggregateScannedSummaryRows(rawRows, keep)
  }

  async _summaryPgAsync(pgPool, filters = {}) {
    const { sessions } = await this._liveContext(filters, pgPool, this._cache, Date.now())
    const { where, params, keep, sqlOnlySummary } = buildFilter(filters, this.mutedErrorClasses, { pg: true, sessions })
    const cond = whereSql(where)
    if (sqlOnlySummary) {
      const res = await pgPool.query(`${SUMMARY_SELECT_COLUMNS}\n        FROM usage_logs ${cond}\n      `, params)
      return toSummary(res?.rows?.[0] || {})
    }
    const pLimit = `$${params.length + 1}`
    const res = await pgPool.query(
      `SELECT *, (${PROMPT_TOKENS_SQL}) AS prompt_tokens FROM usage_logs ${cond} ORDER BY created_at DESC, id DESC LIMIT ${pLimit}`,
      [...params, SUMMARY_SCAN_CAP],
    )
    return aggregateScannedSummaryRows(res?.rows || [], keep)
  }

  async summaryAsync(filters = {}, { baseLoader = null, pgPool = this._pgPool } = {}) {
    if (typeof baseLoader === 'function') return baseLoader(await this.withSessionMappings(filters))
    const pool = this._resolvePgPool(pgPool)
    if (pool) return this._summaryPgAsync(pool, filters)
    return this.summary(await this.withSessionMappings(filters))
  }

  /**
   * Export rows under the same filters as the list, in the snake_case
   * `/request-logs` shape. Muting beyond `auth` is decided per row: then at
   * most EXPORT_SCAN_CAP newest rows are read and `capped` says the scan ended
   * before the table did.
   */
  exportRows(filters = {}) {
    const limit = clampInt(filters.limit, 1, EXPORT_LIMIT_MAX, EXPORT_LIMIT_DEFAULT)
    const { where, params, keep, sqlOnlySummary } = buildFilter(filters, this.mutedErrorClasses, {
      sessions: this._storedSessions(filters),
    })
    const cond = whereSql(where)
    const select = `SELECT * FROM usage_logs ${cond} ORDER BY created_at DESC, id DESC LIMIT ?`
    if (!keep || sqlOnlySummary) {
      const total = this.db.prepare(`SELECT COUNT(*) AS c FROM usage_logs ${cond}`).get(...params).c
      const rawItems = this.db
        .prepare(select)
        .all(...params, limit)
        .map(exportRow)
      return {
        items: enrichExportRows(this.db, rawItems, { cache: this._cache }),
        total,
        capped: false,
      }
    }
    const scanned = this.db.prepare(select).all(...params, EXPORT_SCAN_CAP)
    const matched = scanned.map(exportRow).filter(keep)
    return {
      items: enrichExportRows(this.db, matched.slice(0, limit), { cache: this._cache }),
      total: matched.length,
      capped: scanned.length >= EXPORT_SCAN_CAP,
    }
  }

  /** Lazy dropdown values. Entity lists come from their tables; free-form columns from recent rows. */
  filterOptions({ owner_user_id = null, _rawRows = false } = {}) {
    const own = ownerPred(owner_user_id)
    const recentWhere = own.sql ? `WHERE ${own.sql}` : ''
    const recent = `(SELECT * FROM usage_logs ${recentWhere} ORDER BY created_at DESC LIMIT ${RECENT_SCAN}) _recent`
    const distinct = (col, { numeric = false } = {}) =>
      this.db
        .prepare(
          `SELECT ${col} AS v FROM ${recent} WHERE ${col} IS NOT NULL${numeric ? '' : ` AND ${col} != ''`} GROUP BY ${col} ORDER BY MAX(created_at) DESC LIMIT ${OPTION_LIMIT}`,
        )
        .all(...own.params)
        .map((r) => r.v)
    const named = (ids, map) => ids.map((id) => ({ id: String(id), name: map.get(id) ?? String(id) }))

    let users
    let keys
    let vmIds
    let accountIds
    if (owner_user_id) {
      users = this.db.prepare('SELECT id, username, email FROM users WHERE id = ?').all(String(owner_user_id))
      keys = this.db
        .prepare('SELECT id, name, user_id FROM api_keys WHERE user_id = ? AND deleted_at IS NULL ORDER BY name')
        .all(String(owner_user_id))
      let ownedGeminiIds = []
      try {
        ownedGeminiIds = this.db
          .prepare('SELECT env_id FROM gemini_environment_owners WHERE owner_user_id = ?')
          .all(String(owner_user_id))
          .map((r) => (r?.env_id ? `gemini:${r.env_id}` : null))
          .filter(Boolean)
      } catch {}
      // Pool slots that served this tenant appear in its rows even when not owned.
      vmIds = uniq([
        ...this.db
          .prepare('SELECT id FROM vms WHERE owner_user_id = ?')
          .all(String(owner_user_id))
          .map((r) => r.id),
        ...ownedGeminiIds,
        ...distinct('vm_id'),
      ])
      accountIds = uniq([...distinct('final_account_id'), ...distinct('account_id')])
    } else {
      users = this.db.prepare('SELECT id, username, email FROM users WHERE deleted_at IS NULL ORDER BY username').all()
      keys = this.db.prepare('SELECT id, name, user_id FROM api_keys WHERE deleted_at IS NULL ORDER BY name').all()
      let activeSlotIds = []
      const inactiveSlotIds = new Set()
      try {
        for (const r of this.db
          .prepare('SELECT slot_id, active FROM slot_identities ORDER BY provider ASC, slot_seq ASC')
          .all()) {
          if (!r?.slot_id) continue
          if (Number(r.active) === 1 || r.active === true) activeSlotIds.push(r.slot_id)
          else inactiveSlotIds.add(String(r.slot_id))
        }
      } catch {}
      const tableVmIds = this.db
        .prepare('SELECT id FROM vms ORDER BY id')
        .all()
        .map((r) => r.id)
      const recentGeminiVmIds = distinct('vm_id').filter((id) => isGeminiRawId(id) && !inactiveSlotIds.has(String(id)))
      vmIds = uniq([...activeSlotIds, ...tableVmIds, ...recentGeminiVmIds])
      accountIds = this.db
        .prepare('SELECT id FROM accounts WHERE deleted_at IS NULL ORDER BY id')
        .all()
        .map((r) => r.id)
    }
    const base = {
      users: users.map((u) => ({ id: String(u.id), name: u.username || u.email || String(u.id) })),
      keys: keys.map((k) => ({ id: String(k.id), name: k.name || String(k.id), userId: k.user_id ?? null })),
      models: uniq([...distinct('model'), ...distinct('requested_model')]).sort(),
      protocols: distinct('protocol').sort(),
      endpoints: distinct('path').sort(),
      statusCodes: distinct('status', { numeric: true })
        .map(Number)
        .sort((a, b) => a - b),
    }
    if (_rawRows === true) {
      return { _rawRows: true, ...base, vmIds, accountIds }
    }
    const names = lookupNames(this.db, { vmIds, accountIds }, { cache: this._cache })
    return {
      ...base,
      vms: buildVmFilterOptions(vmIds, names),
      accounts: named(accountIds, names.accounts),
    }
  }

  async _filterOptionsPgAsync(pgPool, { owner_user_id = null } = {}) {
    const ownerId = owner_user_id ? String(owner_user_id).trim() : null
    const own = ownerPredPg(ownerId, 1)
    const recentWhere = own.sql ? `WHERE ${own.sql}` : ''
    const branch = (col, { numeric = false } = {}) =>
      `(SELECT '${col}'::text AS kind, ${col}::text AS v, MAX(created_at) AS max_at FROM recent WHERE ${col} IS NOT NULL${numeric ? '' : ` AND ${col} <> ''`} GROUP BY ${col} ORDER BY MAX(created_at) DESC LIMIT ${OPTION_LIMIT})`
    const branches = [
      branch('model'),
      branch('requested_model'),
      branch('protocol'),
      branch('path'),
      branch('status', { numeric: true }),
      branch('vm_id'),
    ]
    if (ownerId) {
      branches.push(branch('final_account_id'), branch('account_id'))
    }
    const recentSql = `
      WITH recent AS MATERIALIZED (
        SELECT created_at, model, requested_model, protocol, path, status, vm_id, account_id, final_account_id
        FROM usage_logs ${recentWhere}
        ORDER BY created_at DESC
        LIMIT ${RECENT_SCAN}
      )
      SELECT kind, v FROM (
        ${branches.join('\n        UNION ALL\n        ')}
      ) AS opts
      ORDER BY kind, max_at DESC
    `

    const buckets = {
      model: [],
      requested_model: [],
      protocol: [],
      path: [],
      status: [],
      vm_id: [],
      final_account_id: [],
      account_id: [],
    }
    const collectRecent = (res) => {
      for (const r of res?.rows || []) {
        const list = buckets[r.kind]
        if (list && r.v != null) list.push(r.v)
      }
    }

    let users
    let keys
    let vmIds
    let accountIds
    if (ownerId) {
      const [usersRes, keysRes, geminiRes, vmsRes, recentRes] = await Promise.all([
        pgPool.query('SELECT id, username, email FROM users WHERE id = $1', [ownerId]),
        pgPool.query('SELECT id, name, user_id FROM api_keys WHERE user_id = $1 AND deleted_at IS NULL ORDER BY name', [
          ownerId,
        ]),
        pgPool
          .query('SELECT env_id FROM gemini_environment_owners WHERE owner_user_id = $1', [ownerId])
          .catch(() => ({ rows: [] })),
        pgPool.query('SELECT id FROM vms WHERE owner_user_id = $1', [ownerId]),
        pgPool.query(recentSql, own.params),
      ])
      collectRecent(recentRes)
      users = usersRes?.rows || []
      keys = keysRes?.rows || []
      const ownedGeminiIds = (geminiRes?.rows || [])
        .map((r) => (r?.env_id ? `gemini:${r.env_id}` : null))
        .filter(Boolean)
      // Pool slots that served this tenant appear in its rows even when not owned.
      vmIds = uniq([...(vmsRes?.rows || []).map((r) => r.id), ...ownedGeminiIds, ...buckets.vm_id])
      accountIds = uniq([...buckets.final_account_id, ...buckets.account_id])
    } else {
      const [usersRes, keysRes, slotsRes, vmsRes, accountsRes, recentRes] = await Promise.all([
        pgPool.query('SELECT id, username, email FROM users WHERE deleted_at IS NULL ORDER BY username'),
        pgPool.query('SELECT id, name, user_id FROM api_keys WHERE deleted_at IS NULL ORDER BY name'),
        pgPool
          .query('SELECT slot_id, active FROM slot_identities ORDER BY provider ASC, slot_seq ASC')
          .catch(() => ({ rows: [] })),
        pgPool.query('SELECT id FROM vms ORDER BY id'),
        pgPool.query('SELECT id FROM accounts WHERE deleted_at IS NULL ORDER BY id'),
        pgPool.query(recentSql),
      ])
      collectRecent(recentRes)
      users = usersRes?.rows || []
      keys = keysRes?.rows || []
      const activeSlotIds = []
      const inactiveSlotIds = new Set()
      for (const r of slotsRes?.rows || []) {
        if (!r?.slot_id) continue
        if (Number(r.active) === 1 || r.active === true) activeSlotIds.push(r.slot_id)
        else inactiveSlotIds.add(String(r.slot_id))
      }
      const tableVmIds = (vmsRes?.rows || []).map((r) => r.id)
      const recentGeminiVmIds = buckets.vm_id.filter((id) => isGeminiRawId(id) && !inactiveSlotIds.has(String(id)))
      vmIds = uniq([...activeSlotIds, ...tableVmIds, ...recentGeminiVmIds])
      accountIds = (accountsRes?.rows || []).map((r) => r.id)
    }

    return {
      _rawRows: true,
      users: users.map((u) => ({ id: String(u.id), name: u.username || u.email || String(u.id) })),
      keys: keys.map((k) => ({ id: String(k.id), name: k.name || String(k.id), userId: k.user_id ?? null })),
      models: uniq([...buckets.model, ...buckets.requested_model]).sort(),
      protocols: buckets.protocol.slice().sort(),
      endpoints: buckets.path.slice().sort(),
      statusCodes: buckets.status.map(Number).sort((a, b) => a - b),
      vmIds,
      accountIds,
    }
  }

  /**
   * Cached dropdown options (60s fresh / 180s hard SWR TTL, scoped by owner).
   * Eliminates 6×5000-row subqueries + 4 table scans on every page open.
   */
  async filterOptionsAsync(
    { owner_user_id = null, bypass = false } = {},
    { baseLoader = null, cache = this._cache, withMeta = false, pgPool = this._pgPool } = {},
  ) {
    const ownerId = owner_user_id ? String(owner_user_id).trim() : null
    const useCache = shouldUseSharedCache(this.db, cache)
    const dashboard = useCache ? resolveCacheRuntime(cache)?.dashboard : null
    const pool = this._resolvePgPool(pgPool)

    const load = async () => {
      const opts = { owner_user_id: ownerId, _rawRows: true }
      let raw
      if (typeof baseLoader === 'function') {
        raw = await baseLoader(opts)
      } else if (pool) {
        raw = await this._filterOptionsPgAsync(pool, opts)
      } else {
        raw = this.filterOptions(opts)
      }
      if (raw && raw._rawRows === true) {
        const names = await lookupNamesAsync(
          this.db,
          { vmIds: raw.vmIds || [], accountIds: raw.accountIds || [] },
          { cache, pgPool: pool },
        )
        const named = (ids, map) =>
          (ids || []).map((id) => ({ id: String(id), name: map.get(String(id)) ?? String(id) }))
        return {
          users: raw.users,
          keys: raw.keys,
          vms: buildVmFilterOptions(raw.vmIds, names),
          accounts: named(raw.accountIds, names.accounts),
          models: raw.models,
          protocols: raw.protocols,
          endpoints: raw.endpoints,
          statusCodes: raw.statusCodes,
        }
      }
      return raw
    }

    if (dashboard && typeof dashboard.getOrSetSWR === 'function') {
      return dashboard.getOrSetSWR('filter-options', { owner: ownerId || '__all__' }, load, {
        freshTtlMs: FILTER_OPTIONS_FRESH_TTL_MS,
        ttlMs: FILTER_OPTIONS_HARD_TTL_MS,
        bypass,
        withMeta,
      })
    }
    const value = await load()
    return withMeta ? { value, etag: null, cacheStatus: 'bypass' } : value
  }

  async _sessionSuggestionsPgAsync(pgPool, { q = '', limit = 20, owner_user_id = null } = {}) {
    const n = clampInt(limit, 1, 50, 20)
    const prefix = String(q || '').trim()
    if (prefix) {
      const where = ['outbound_session_id >= $1', 'outbound_session_id < $2']
      const params = [prefix, `${prefix}\uffff`]
      const own = ownerPredPg(owner_user_id, params.length + 1)
      if (own.sql) {
        where.push(own.sql)
        params.push(...own.params)
      }
      const pLimit = `$${params.push(n)}`
      const res = await pgPool.query(
        `SELECT outbound_session_id AS sid FROM usage_logs WHERE ${where.join(' AND ')} GROUP BY outbound_session_id ORDER BY MAX(created_at) DESC LIMIT ${pLimit}`,
        params,
      )
      return (res?.rows || []).map((r) => r.sid)
    }
    const where = ['outbound_session_id IS NOT NULL']
    const own = ownerPredPg(owner_user_id, 1)
    const params = [...own.params]
    if (own.sql) where.push(own.sql)
    const pLimit = `$${params.push(n)}`
    const res = await pgPool.query(
      `SELECT sid FROM (SELECT outbound_session_id AS sid, created_at FROM usage_logs WHERE ${where.join(' AND ')} ORDER BY created_at DESC LIMIT ${RECENT_SCAN}) _recent GROUP BY sid ORDER BY MAX(created_at) DESC LIMIT ${pLimit}`,
      params,
    )
    return (res?.rows || []).map((r) => r.sid)
  }

  async sessionSuggestionsAsync(
    { q = '', limit = 20, owner_user_id = null } = {},
    { baseLoader = null, pgPool = this._pgPool } = {},
  ) {
    const opts = { q, limit, owner_user_id }
    if (typeof baseLoader === 'function') return baseLoader(opts)
    const pool = this._resolvePgPool(pgPool)
    if (pool) return this._sessionSuggestionsPgAsync(pool, opts)
    return this.sessionSuggestions(opts)
  }

  /** Outbound session ids starting with `q`, most recently used first (index range scan). */
  sessionSuggestions({ q = '', limit = 20, owner_user_id = null } = {}) {
    const n = clampInt(limit, 1, 50, 20)
    const own = ownerPred(owner_user_id)
    const prefix = String(q || '').trim()
    if (prefix) {
      const where = ['outbound_session_id >= ?', 'outbound_session_id < ?']
      const params = [prefix, `${prefix}\uffff`]
      if (own.sql) {
        where.push(own.sql)
        params.push(...own.params)
      }
      return this.db
        .prepare(
          `SELECT outbound_session_id AS sid FROM usage_logs WHERE ${where.join(' AND ')} GROUP BY outbound_session_id ORDER BY MAX(created_at) DESC LIMIT ?`,
        )
        .all(...params, n)
        .map((r) => r.sid)
    }
    const where = ['outbound_session_id IS NOT NULL']
    if (own.sql) where.push(own.sql)
    return this.db
      .prepare(
        `SELECT sid FROM (SELECT outbound_session_id AS sid, created_at FROM usage_logs WHERE ${where.join(' AND ')} ORDER BY created_at DESC LIMIT ${RECENT_SCAN}) _recent GROUP BY sid ORDER BY MAX(created_at) DESC LIMIT ?`,
      )
      .all(...own.params, n)
      .map((r) => r.sid)
  }

  _buildActiveSessionsSql({ sinceIso, ownerId, ownerKeyIds, pg = false }) {
    const cols =
      'id, session_id, scheduler_session_id, outbound_session_id, created_at, has_tools, input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, total_cost, user_id, api_key_id, vm_id, model, status, duration_ms, final_account_id, account_id'
    let scopedSql
    const params = []
    let limitPlaceholder
    if (ownerId) {
      if (pg) {
        // 3-way index-friendly UNION (each branch pushes `created_at >= $1` into its composite index:
        // idx_usage_logs_user_created, idx_usage_logs_vm_owner, idx_reqlog_key) — eliminates OR + subquery seq_scan.
        params.push(sinceIso, ownerId)
        const branches = [
          `SELECT ${cols} FROM usage_logs WHERE user_id = $2 AND created_at >= $1 AND outbound_session_id IS NOT NULL`,
          `SELECT ${cols} FROM usage_logs WHERE vm_owner_user_id = $2 AND created_at >= $1 AND outbound_session_id IS NOT NULL`,
        ]
        if (ownerKeyIds.length > 0) {
          params.push(ownerKeyIds)
          branches.push(
            `SELECT ${cols} FROM usage_logs WHERE api_key_id = ANY($3::text[]) AND created_at >= $1 AND outbound_session_id IS NOT NULL`,
          )
          limitPlaceholder = '$4'
        } else {
          limitPlaceholder = '$3'
        }
        scopedSql = branches.join('\n          UNION\n          ')
      } else {
        const branches = [
          `SELECT ${cols} FROM usage_logs WHERE user_id = ? AND created_at >= ? AND outbound_session_id IS NOT NULL`,
          `SELECT ${cols} FROM usage_logs WHERE vm_owner_user_id = ? AND created_at >= ? AND outbound_session_id IS NOT NULL`,
        ]
        params.push(ownerId, sinceIso, ownerId, sinceIso)
        if (ownerKeyIds.length > 0) {
          branches.push(
            `SELECT ${cols} FROM usage_logs WHERE api_key_id IN (${placeholders(ownerKeyIds)}) AND created_at >= ? AND outbound_session_id IS NOT NULL`,
          )
          params.push(...ownerKeyIds, sinceIso)
        }
        scopedSql = branches.join('\n          UNION\n          ')
        limitPlaceholder = '?'
      }
    } else if (pg) {
      params.push(sinceIso)
      scopedSql = `SELECT ${cols} FROM usage_logs WHERE created_at >= $1 AND outbound_session_id IS NOT NULL`
      limitPlaceholder = '$2'
    } else {
      params.push(sinceIso)
      scopedSql = `SELECT ${cols} FROM usage_logs WHERE created_at >= ? AND outbound_session_id IS NOT NULL`
      limitPlaceholder = '?'
    }

    // One-off = a single tool-less request in the window from a session key that has
    // no row before the window. Judging by the window alone flagged a long
    // conversation whose only in-window turn happened to be a plain message.
    // `sinceIso` is `$1` on every PG branch; SQLite binds `?` positionally, so the
    // three probes below (after the scoped CTE, before LIMIT) take their own copies.
    // They carry the same tenant restriction as `scoped`: another tenant's rows under
    // the same session key are not this one's history.
    const sincePh = pg ? '$1' : '?'
    const userPh = pg ? '$2' : '?'
    const keysSql = pg ? '= ANY($3::text[])' : `IN (${placeholders(ownerKeyIds || [])})`
    const ownerSql = ownerId
      ? ` AND (p.user_id = ${userPh} OR p.vm_owner_user_id = ${userPh}${ownerKeyIds.length > 0 ? ` OR p.api_key_id ${keysSql}` : ''})`
      : ''
    const probeParams = [sinceIso, ...(ownerId ? [ownerId, ownerId, ...ownerKeyIds] : [])]

    // Single-pass CTE: computes exact totals, one-off counts, per-session aggregates,
    // and latest row metadata via ROW_NUMBER(). The only correlated lookups are the
    // three index probes (session_id / outbound_session_id / scheduler_session_id, created_at) that one-off
    // candidates need, and CASE stops before them for every other session.
    // Ordered by recency only; listing one-offs after conversations is the client's call.
    const sql = `
      WITH scoped AS (
        ${scopedSql}
      ),
      keyed AS (
        -- Conversations without a caller id are shown (and filtered) by their newest outbound id.
        SELECT *,
               COALESCE(${CLIENT_SESSION_SQL}, FIRST_VALUE(outbound_session_id) OVER (
                 PARTITION BY ${CONVERSATION_KEY_SQL}
                 ORDER BY created_at DESC, id DESC
               )) AS sid
        FROM scoped
      ),
      outbounds AS (
        SELECT sid, STRING_AGG(outbound_session_id, ',') AS outbound_ids
        FROM (SELECT DISTINCT sid, outbound_session_id FROM keyed WHERE ${CLIENT_SESSION_SQL} IS NULL) AS d
        GROUP BY sid
      ),
      ranked AS (
        SELECT *,
               ROW_NUMBER() OVER (PARTITION BY sid ORDER BY created_at DESC, id DESC) AS rn
        FROM keyed LEFT JOIN outbounds USING (sid)
      ),
      agg AS (
        SELECT sid,
               MAX(created_at) AS last_at,
               MIN(created_at) AS first_at,
               COUNT(*) AS requests,
               SUM(COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0) + COALESCE(cache_read_tokens, 0) + COALESCE(cache_creation_tokens, 0)) AS tokens,
               COALESCE(SUM(total_cost), 0) AS cost,
               SUM(COALESCE(has_tools, 0)) AS tool_requests,
               MAX(CASE WHEN ${CLIENT_SESSION_SQL} IS NULL
                         AND scheduler_session_id NOT LIKE '%${BATCH_MEMBER_MARK}%'
                        THEN scheduler_session_id END) AS scheduler_key
        FROM ranked
        GROUP BY sid
      ),
      flagged AS (
        SELECT sid, last_at, first_at, requests, tokens, cost,
               CASE
                 WHEN requests <> 1 OR tool_requests <> 0 THEN 0
                 WHEN EXISTS (
                   SELECT 1 FROM usage_logs p
                   WHERE p.session_id = agg.sid AND p.created_at < ${sincePh}${ownerSql}
                 ) THEN 0
                 WHEN EXISTS (
                   SELECT 1 FROM usage_logs p
                   WHERE p.outbound_session_id = agg.sid AND p.created_at < ${sincePh}${ownerSql}
                     AND (p.session_id IS NULL OR p.session_id IN ('', '${THIRD_PARTY_CLIENT_SESSION_ID}'))
                 ) THEN 0
                 WHEN agg.scheduler_key IS NOT NULL AND EXISTS (
                   SELECT 1 FROM usage_logs p
                   WHERE p.scheduler_session_id = agg.scheduler_key AND p.created_at < ${sincePh}${ownerSql}
                 ) THEN 0
                 ELSE 1
               END AS one_off
        FROM agg
      ),
      totals AS (
        SELECT COUNT(*) AS total,
               COALESCE(SUM(one_off), 0) AS one_off_total
        FROM flagged
      )
      SELECT a.sid, a.last_at, a.first_at, a.requests, a.tokens, a.cost, a.one_off,
             r.session_id AS client_session_id, r.outbound_ids, r.user_id, r.api_key_id, r.vm_id, r.model, r.status, r.duration_ms,
             COALESCE(r.final_account_id, r.account_id) AS account,
             t.total AS _total, t.one_off_total AS _one_off_total
      FROM flagged a
      JOIN ranked r ON r.sid = a.sid AND r.rn = 1
      CROSS JOIN totals t
      ORDER BY a.last_at DESC
      LIMIT ${limitPlaceholder}
    `
    return { sql, params: pg ? params : [...params, ...probeParams, ...probeParams, ...probeParams] }
  }

  async _activeSessionsPgAsync(
    pgPool,
    { minutes = 5, limit = 50, owner_user_id = null, now = Date.now(), cache = this._cache } = {},
  ) {
    const mins = clampInt(minutes, 1, 1440, 5)
    const n = clampInt(limit, 1, 200, 50)
    const ownerId = owner_user_id ? String(owner_user_id).trim() : null
    const sinceIso = new Date(now - mins * 60_000).toISOString()
    const ownerKeyIds = ownerId ? [...(await loadOwnerKeyIdsAsync(this.db, ownerId, { cache, pgPool }))] : []
    const { sql, params } = this._buildActiveSessionsSql({ sinceIso, ownerId, ownerKeyIds, pg: true })
    const res = await pgPool.query(sql, [...params, n])
    const rows = res?.rows || []
    const total = rows.length ? num(rows[0]._total) : 0
    const oneOffTotal = rows.length ? num(rows[0]._one_off_total) : 0
    return {
      _rawRows: true,
      minutes: mins,
      total,
      oneOffTotal,
      rows,
    }
  }

  /**
   * Conversations with a completed request in the last `minutes`, grouped by the
   * caller's session_id (see CONVERSATION_KEY_SQL). Grouping by outbound id
   * splits one conversation into many: side requests (title / topic / suggestion
   * forks) mint their own session id while sharing the main prompt cache.
   */
  activeSessions({ minutes = 5, limit = 50, owner_user_id = null, now = Date.now(), _rawRows = false } = {}) {
    const mins = clampInt(minutes, 1, 1440, 5)
    const n = clampInt(limit, 1, 200, 50)
    const ownerId = owner_user_id ? String(owner_user_id).trim() : null
    const sinceIso = new Date(now - mins * 60_000).toISOString()
    const ownerKeyIds = ownerId ? [...loadOwnerKeyIds(this.db, ownerId, { cache: this._cache })] : []
    const { sql, params } = this._buildActiveSessionsSql({ sinceIso, ownerId, ownerKeyIds, pg: false })
    const rows = this.db.prepare(sql).all(...params, n)
    const total = rows.length ? num(rows[0]._total) : 0
    const oneOffTotal = rows.length ? num(rows[0]._one_off_total) : 0
    if (_rawRows === true) {
      return {
        _rawRows: true,
        minutes: mins,
        total,
        oneOffTotal,
        rows,
      }
    }
    const names = lookupNames(
      this.db,
      {
        userIds: rows.map((r) => r.user_id),
        keyIds: rows.map((r) => r.api_key_id),
        vmIds: rows.map((r) => r.vm_id),
        accountIds: rows.map((r) => r.account),
      },
      { cache: this._cache },
    )
    return {
      minutes: mins,
      total,
      oneOffTotal,
      sessions: rows.map((r) => mapRawActiveSessionRow(r, names)),
    }
  }

  /**
   * Active sessions backed by DashboardCache SWR (5s fresh / 15s hard TTL) +
   * real-time `LiveLogCache` overlay (`in_progress`, `inflight_count`, and live-only
   * sessions not yet persisted to PG). Strictly enforces tenant isolation.
   */
  async activeSessionsAsync(
    { minutes = 5, limit = 50, owner_user_id = null, now = Date.now(), bypass = false } = {},
    { baseLoader = null, cache = this._cache, pgPool = this._pgPool } = {},
  ) {
    const mins = clampInt(minutes, 1, 1440, 5)
    const n = clampInt(limit, 1, 200, 50)
    const ownerId = owner_user_id ? String(owner_user_id).trim() : null
    const runtime = resolveCacheRuntime(cache)
    const useCache = shouldUseSharedCache(this.db, cache)
    const dashboard = useCache ? runtime?.dashboard : null
    const liveLogs = runtime?.liveLogs
    const pool = this._resolvePgPool(pgPool)

    const loadBase = async () => {
      const opts = { minutes: mins, limit: n, owner_user_id: ownerId, now, _rawRows: true }
      let raw
      if (typeof baseLoader === 'function') {
        raw = await baseLoader(opts)
      } else if (pool) {
        raw = await this._activeSessionsPgAsync(pool, { ...opts, cache })
      } else {
        raw = this.activeSessions(opts)
      }
      if (raw && raw._rawRows === true) {
        const rows = Array.isArray(raw.rows) ? raw.rows : []
        const names = await lookupNamesAsync(
          this.db,
          {
            userIds: rows.map((r) => r.user_id),
            keyIds: rows.map((r) => r.api_key_id),
            vmIds: rows.map((r) => r.vm_id),
            accountIds: rows.map((r) => r.account),
          },
          { cache, pgPool: pool },
        )
        return {
          minutes: raw.minutes ?? mins,
          total: num(raw.total),
          oneOffTotal: num(raw.oneOffTotal),
          sessions: rows.map((r) => mapRawActiveSessionRow(r, names)),
        }
      }
      return raw || { minutes: mins, total: 0, oneOffTotal: 0, sessions: [] }
    }

    const base =
      dashboard && typeof dashboard.getOrSetSWR === 'function'
        ? await dashboard.getOrSetSWR(
            'active-sessions',
            { minutes: mins, limit: n, owner: ownerId || '__all__' },
            loadBase,
            { freshTtlMs: ACTIVE_SESSIONS_FRESH_TTL_MS, ttlMs: ACTIVE_SESSIONS_HARD_TTL_MS, bypass },
          )
        : await loadBase()

    const baseSessions = Array.isArray(base?.sessions) ? base.sessions : []
    const sessionKeys = uniq(baseSessions.flatMap((s) => [s.sessionId, s.clientSessionId]))

    let concMap = new Map()
    let rawLiveInflight = []
    let preloadedOwnerKeys = null
    if (liveLogs) {
      const [countsRes, liveRes, ownerKeysRes] = await Promise.all([
        !ownerId && sessionKeys.length && typeof liveLogs.getActiveSessionCounts === 'function'
          ? liveLogs.getActiveSessionCounts(sessionKeys).catch(() => new Map())
          : Promise.resolve(new Map()),
        typeof liveLogs.listLiveAndRecent === 'function'
          ? liveLogs
              .listLiveAndRecent({
                limit: Math.min(500, Math.max(n * 4, 200)),
                ownerUserId: null,
                includeRecent: false,
                now,
              })
              .catch(() => [])
          : Promise.resolve([]),
        ownerId ? loadOwnerKeyIdsAsync(this.db, ownerId, { cache, pgPool: pool }) : Promise.resolve(null),
      ])
      if (countsRes instanceof Map) concMap = countsRes
      if (Array.isArray(liveRes)) rawLiveInflight = liveRes
      preloadedOwnerKeys = ownerKeysRes
    }

    let ownerKeyIdsLoaded = preloadedOwnerKeys != null
    let ownerKeyIds = preloadedOwnerKeys
    const getOwnerKeyIds = () => {
      if (!ownerKeyIdsLoaded) {
        ownerKeyIdsLoaded = true
        ownerKeyIds = loadOwnerKeyIds(this.db, ownerId, { cache })
      }
      return ownerKeyIds
    }

    const liveBySession = new Map()
    const windowCutoff = now - mins * 60_000
    for (const entry of rawLiveInflight) {
      if (entry?.in_flight !== true) continue
      if (!entryBelongsToOwner(entry, ownerId, getOwnerKeyIds)) continue
      const sid = conversationKeyOf(entry)
      if (!sid) continue
      const startedMs = Number(entry._live?.started_at ?? entry.started_at) || Date.parse(entry.created_at || '') || now
      if (startedMs < windowCutoff) continue
      const list = liveBySession.get(sid) || []
      list.push(entry)
      liveBySession.set(sid, list)
    }

    const existingIds = new Set()
    const overlaid = baseSessions.map((s) => {
      existingIds.add(s.sessionId)
      if (s.clientSessionId) existingIds.add(s.clientSessionId)
      const liveGroup =
        liveBySession.get(s.sessionId) || (s.clientSessionId ? liveBySession.get(s.clientSessionId) : null) || []
      const liveCount = ownerId
        ? liveGroup.length
        : Math.max(
            concMap.get(s.sessionId) || 0,
            s.clientSessionId ? concMap.get(s.clientSessionId) || 0 : 0,
            liveGroup.length,
          )
      let lastAt = s.lastAt
      if (liveGroup.length) {
        for (const e of liveGroup) {
          const ms = Number(e._live?.started_at ?? e.started_at) || Date.parse(e.created_at || '') || 0
          const iso = ms > 0 ? new Date(ms).toISOString() : null
          if (iso && (!lastAt || iso > lastAt)) lastAt = iso
        }
      }
      const inProgress = liveCount > 0
      return {
        ...s,
        lastAt,
        in_progress: inProgress,
        inProgress,
        inflight_count: liveCount,
        inflightCount: liveCount,
      }
    })

    // Synthesize live-only active sessions that have no completed PG row yet.
    const liveOnlyGroups = []
    for (const [sid, group] of liveBySession) {
      if (existingIds.has(sid)) continue
      liveOnlyGroups.push([sid, group])
    }

    let addedCount = 0
    if (liveOnlyGroups.length) {
      const flat = liveOnlyGroups.flatMap(([, g]) => g)
      const liveNames = await lookupNamesAsync(
        this.db,
        {
          userIds: flat.map((e) => e.user_id),
          keyIds: flat.map((e) => e.api_key_id),
          vmIds: flat.map((e) => e._live?.vm_id ?? e.vm_id),
          accountIds: flat.map((e) => e._live?.account_id ?? e.final_account_id ?? e.account_id),
        },
        { cache, pgPool: pool },
      )
      for (const [sid, group] of liveOnlyGroups) {
        let earliestMs = Infinity
        let latestMs = 0
        let newest = group[0]
        for (const e of group) {
          const ms = Number(e._live?.started_at ?? e.started_at) || Date.parse(e.created_at || '') || now
          if (ms < earliestMs) earliestMs = ms
          if (ms >= latestMs) {
            latestMs = ms
            newest = e
          }
        }
        const vmId = newest._live?.vm_id ?? newest.vm_id ?? null
        const accountId = newest._live?.account_id ?? newest.final_account_id ?? newest.account_id ?? null
        const count = group.length
        const slotView = resolveLogSlotView(vmId, accountId, liveNames)
        overlaid.push({
          sessionId: sid,
          oneOff: false,
          clientSessionId: clientSessionIdOf(newest.session_id),
          userName: newest.user_id ? (liveNames.users.get(String(newest.user_id)) ?? null) : null,
          keyName: newest.api_key_id ? (liveNames.keys.get(String(newest.api_key_id)) ?? null) : null,
          providerName: slotView.providerName,
          vmId,
          vmName: slotView.vmName,
          vmCode: slotView.vmCode,
          vmEmail: slotView.vmEmail,
          vmDisplayName: slotView.vmDisplayName,
          model: newest.model ?? newest.requested_model ?? null,
          firstAt: new Date(Number.isFinite(earliestMs) ? earliestMs : now).toISOString(),
          lastAt: new Date(latestMs > 0 ? latestMs : now).toISOString(),
          requests: count,
          lastStatus: null,
          lastDurationMs: Math.max(0, now - (latestMs > 0 ? latestMs : now)),
          totalTokens: 0,
          totalCost: 0,
          in_progress: true,
          inProgress: true,
          inflight_count: count,
          inflightCount: count,
        })
        addedCount += 1
      }
    }

    // No one-off demotion here: the statistics panel takes the first rows as "who is
    // active right now", so the newest request must not sink below older sessions.
    overlaid.sort((a, b) => {
      const pa = a.in_progress ? 1 : 0
      const pb = b.in_progress ? 1 : 0
      if (pb !== pa) return pb - pa
      return String(b.lastAt || '').localeCompare(String(a.lastAt || ''))
    })

    return {
      minutes: base?.minutes ?? mins,
      total: num(base?.total) + addedCount,
      oneOffTotal: num(base?.oneOffTotal),
      sessions: overlaid.slice(0, n),
    }
  }

  /**
   * Header cards. "Today" = local midnight in `tz` → now; "yesterday" = the
   * same elapsed span starting at yesterday's local midnight.
   */
  overview({ tz = 'UTC', owner_user_id = null, now = Date.now() } = {}) {
    const zone = reportTimezone(tz)
    const own = ownerPred(owner_user_id)
    const todayStart = zonedDayStartMs(now, zone)
    const yesterdayStart = zonedDayStartMs(now, zone, -1)
    const yesterdayEnd = Math.min(todayStart, yesterdayStart + (now - todayStart))
    const agg = (sinceMs, untilMs) => {
      const where = ['created_at >= ?', 'created_at < ?']
      const params = [new Date(sinceMs).toISOString(), new Date(untilMs).toISOString()]
      if (own.sql) {
        where.push(own.sql)
        params.push(...own.params)
      }
      return this.db
        .prepare(`
        SELECT COUNT(*) AS requests,
               COALESCE(SUM(CASE WHEN ${ERROR_PRED} THEN 1 ELSE 0 END), 0) AS errors,
               COALESCE(SUM(total_cost), 0) AS cost,
               COALESCE(SUM(actual_cost), 0) AS actual_cost,
               COALESCE(SUM(input_tokens), 0) AS input_tokens,
               COALESCE(SUM(output_tokens), 0) AS output_tokens,
               COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
               COALESCE(SUM(cache_creation_tokens), 0) AS cache_creation_tokens,
               COALESCE(SUM(cache_creation_5m_tokens), 0) AS cache_creation_5m_tokens,
               COALESCE(SUM(cache_creation_1h_tokens), 0) AS cache_creation_1h_tokens,
               COALESCE(SUM(${PROMPT_TOKENS_SQL}), 0) AS prompt_tokens,
               AVG(duration_ms) AS avg_duration_ms,
               AVG(first_token_ms) AS avg_ttft_ms,
               COUNT(DISTINCT CASE WHEN outbound_session_id IS NOT NULL THEN ${CONVERSATION_KEY_SQL} END) AS sessions
        FROM usage_logs WHERE ${where.join(' AND ')}
      `)
        .get(...params)
    }
    // +1ms so a row stamped exactly `now` still counts.
    const today = agg(todayStart, now + 1)
    const yesterday = agg(yesterdayStart, yesterdayEnd)
    const active = agg(now - 5 * 60_000, now + 1)
    const lastMinute = agg(now - 60_000, now + 1)
    return formatOverviewResult(today, yesterday, active.sessions, lastMinute.requests)
  }

  async _overviewPgAsync(pgPool, { tz = 'UTC', owner_user_id = null, now = Date.now() } = {}) {
    const zone = reportTimezone(tz)
    const todayStart = zonedDayStartMs(now, zone)
    const yesterdayStart = zonedDayStartMs(now, zone, -1)
    const yesterdayEnd = Math.min(todayStart, yesterdayStart + (now - todayStart))
    const activeStart = now - 5 * 60_000
    const minuteStart = now - 60_000
    const recentStart = Math.min(todayStart, activeStart)

    // +1ms so a row stamped exactly `now` still counts.
    const recentParams = [
      new Date(recentStart).toISOString(),
      new Date(now + 1).toISOString(),
      new Date(todayStart).toISOString(),
      new Date(activeStart).toISOString(),
      new Date(minuteStart).toISOString(),
    ]
    const recentWhere = ['created_at >= $1', 'created_at < $2']
    const recentOwn = ownerPredPg(owner_user_id, recentParams.length + 1)
    if (recentOwn.sql) {
      recentWhere.push(recentOwn.sql)
      recentParams.push(...recentOwn.params)
    }

    const recentQuery = pgPool.query(
      `
      SELECT COUNT(*) FILTER (WHERE created_at >= $3) AS requests,
             COUNT(*) FILTER (WHERE created_at >= $3 AND ${ERROR_PRED}) AS errors,
             COALESCE(SUM(total_cost) FILTER (WHERE created_at >= $3), 0) AS cost,
             COALESCE(SUM(actual_cost) FILTER (WHERE created_at >= $3), 0) AS actual_cost,
             COALESCE(SUM(input_tokens) FILTER (WHERE created_at >= $3), 0) AS input_tokens,
             COALESCE(SUM(output_tokens) FILTER (WHERE created_at >= $3), 0) AS output_tokens,
             COALESCE(SUM(cache_read_tokens) FILTER (WHERE created_at >= $3), 0) AS cache_read_tokens,
             COALESCE(SUM(cache_creation_tokens) FILTER (WHERE created_at >= $3), 0) AS cache_creation_tokens,
             COALESCE(SUM(cache_creation_5m_tokens) FILTER (WHERE created_at >= $3), 0) AS cache_creation_5m_tokens,
             COALESCE(SUM(cache_creation_1h_tokens) FILTER (WHERE created_at >= $3), 0) AS cache_creation_1h_tokens,
             COALESCE(SUM(${PROMPT_TOKENS_SQL}) FILTER (WHERE created_at >= $3), 0) AS prompt_tokens,
             AVG(duration_ms) FILTER (WHERE created_at >= $3) AS avg_duration_ms,
             AVG(first_token_ms) FILTER (WHERE created_at >= $3) AS avg_ttft_ms,
             COUNT(DISTINCT CASE WHEN outbound_session_id IS NOT NULL THEN ${CONVERSATION_KEY_SQL} END)
               FILTER (WHERE created_at >= $4) AS active_sessions,
             COUNT(*) FILTER (WHERE created_at >= $5) AS rpm
      FROM usage_logs WHERE ${recentWhere.join(' AND ')}
      `,
      recentParams,
    )

    let yesterdayQuery
    if (yesterdayEnd > yesterdayStart) {
      const yParams = [new Date(yesterdayStart).toISOString(), new Date(yesterdayEnd).toISOString()]
      const yWhere = ['created_at >= $1', 'created_at < $2']
      const yOwn = ownerPredPg(owner_user_id, yParams.length + 1)
      if (yOwn.sql) {
        yWhere.push(yOwn.sql)
        yParams.push(...yOwn.params)
      }
      yesterdayQuery = pgPool.query(
        `
        SELECT COUNT(*) AS requests,
               COALESCE(SUM(total_cost), 0) AS cost,
               AVG(duration_ms) AS avg_duration_ms
        FROM usage_logs WHERE ${yWhere.join(' AND ')}
        `,
        yParams,
      )
    } else {
      yesterdayQuery = Promise.resolve({ rows: [{ requests: 0, cost: 0, avg_duration_ms: null }] })
    }

    const [recentRes, yesterdayRes] = await Promise.all([recentQuery, yesterdayQuery])
    const recent = recentRes?.rows?.[0] || {}
    const yesterday = yesterdayRes?.rows?.[0] || {}
    return formatOverviewResult(recent, yesterday, recent.active_sessions, recent.rpm)
  }

  /**
   * Overview cards backed by DashboardCache SWR (5s fresh / 15s hard TTL, scoped by
   * tz + owner) with real-time `LiveLogCache` in-flight count overlaid on every read.
   */
  async overviewAsync(
    { tz = 'UTC', owner_user_id = null, now = Date.now(), bypass = false } = {},
    { baseLoader = null, cache = this._cache, pgPool = this._pgPool } = {},
  ) {
    const zone = reportTimezone(tz)
    const ownerId = owner_user_id ? String(owner_user_id).trim() : null
    const runtime = resolveCacheRuntime(cache)
    const useCache = shouldUseSharedCache(this.db, cache)
    const dashboard = useCache ? runtime?.dashboard : null
    const liveLogs = runtime?.liveLogs
    const pool = this._resolvePgPool(pgPool)

    const loadBase = async () => {
      const opts = { tz: zone, owner_user_id: ownerId, now }
      if (typeof baseLoader === 'function') return baseLoader(opts)
      if (pool) return this._overviewPgAsync(pool, opts)
      return this.overview(opts)
    }

    const loadInflight = async () => {
      if (!liveLogs) return 0
      try {
        if (!ownerId && typeof liveLogs.getInflightCount === 'function') {
          return Math.max(0, Number(await liveLogs.getInflightCount({ now })) || 0)
        }
        if (typeof liveLogs.listLiveAndRecent === 'function') {
          const [entries, preloadedOwnerKeys] = await Promise.all([
            liveLogs.listLiveAndRecent({
              limit: 500,
              ownerUserId: null,
              includeRecent: false,
              now,
            }),
            ownerId ? loadOwnerKeyIdsAsync(this.db, ownerId, { cache, pgPool: pool }) : Promise.resolve(null),
          ])
          let ownerKeyIdsLoaded = preloadedOwnerKeys != null
          let ownerKeyIds = preloadedOwnerKeys
          const getOwnerKeyIds = () => {
            if (!ownerKeyIdsLoaded) {
              ownerKeyIdsLoaded = true
              ownerKeyIds = loadOwnerKeyIds(this.db, ownerId, { cache })
            }
            return ownerKeyIds
          }
          let count = 0
          for (const e of entries || []) {
            if (e?.in_flight === true && entryBelongsToOwner(e, ownerId, getOwnerKeyIds)) count += 1
          }
          return count
        }
      } catch {
        return 0
      }
      return 0
    }

    const [base, inflightCount] = await Promise.all([
      dashboard && typeof dashboard.getOrSetSWR === 'function'
        ? dashboard.getOrSetSWR('overview', { tz: zone, owner: ownerId || '__all__' }, loadBase, {
            freshTtlMs: OVERVIEW_FRESH_TTL_MS,
            ttlMs: OVERVIEW_HARD_TTL_MS,
            bypass,
          })
        : loadBase(),
      loadInflight(),
    ])

    return {
      ...base,
      inflightCount,
      inflight_count: inflightCount,
    }
  }
}

function toSummary(row) {
  const input = num(row.input_tokens)
  const output = num(row.output_tokens)
  const cacheCreation = num(row.cache_creation_tokens)
  const cacheRead = num(row.cache_read_tokens)
  const prompt = num(row.prompt_tokens)
  return {
    totalRequests: num(row.requests),
    successRequests: num(row.success),
    errorRequests: num(row.errors),
    totalCost: num(row.cost),
    totalActualCost: num(row.actual_cost),
    totalTokens: rowTotalTokens(row),
    totalInputTokens: input,
    totalOutputTokens: output,
    totalCacheCreationTokens: cacheCreation,
    totalCacheReadTokens: cacheRead,
    totalCacheCreation5mTokens: num(row.cache_creation_5m_tokens),
    totalCacheCreation1hTokens: num(row.cache_creation_1h_tokens),
    cacheHitRate: prompt > 0 ? Math.min(1, cacheRead / prompt) : 0,
    avgDurationMs: row.avg_duration_ms == null ? null : Math.round(Number(row.avg_duration_ms)),
    avgTtftMs: row.avg_ttft_ms == null ? null : Math.round(Number(row.avg_ttft_ms)),
  }
}
