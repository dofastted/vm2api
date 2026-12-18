/**
 * True async non-blocking PostgreSQL micro-batch log writer and retention cleaner.
 *
 * Replaces main-thread synchronous `Atomics.wait` per-row RPC writes on PG with:
 * - Bounded in-memory buffers (defaults: batchSize=256, flushIntervalMs=200, maxPending=20000)
 * - Fixed-parameter `UNNEST($1::type[], ...)` batch INSERTs for `usage_logs` (77 params),
 *   `request_attempts` (29 params), and `request_log_debug` (3 params) — reusable PG prepared
 *   plans and completely free from PG's 65,535 bind-parameter ceiling
 * - Multi-channel concurrent writer pool (defaults: concurrency=2, configurable 1-4),
 *   reusing 1 client + 1 transaction per channel (`usage_logs` + `request_attempts`,
 *   with `request_log_debug` isolated inside a `SAVEPOINT`)
 * - Scoped `SET LOCAL synchronous_commit = off` inside dedicated batch transactions
 *   (controlled by `VM2API_LOG_SYNC_COMMIT=on|off`, default `off`, auto-compatible with
 *   mock `pool.query`-only test pools)
 * - Automatic per-row fallback on batch SQL failure (poison-row isolation)
 * - Hard-bounded overflow backpressure (synchronously dispatches idle channels up to
 *   `concurrency`, sheds low-value debug rows first, and drops excess rows once full so
 *   queued memory stays strictly <= `maxPending`)
 * - Graceful shutdown drain barrier (`flush()` / `close()`) awaiting all active channels
 * - Async `ctid`-batched retention cleanup (`runRetentionCleanupAsync`) preserving
 *   exact `account_lifetime_usage_archive`, `usage_logs_pruned_through`, `request_log_debug`
 *   window-cutoff size trim, and `request_attempts` retention semantics.
 */

import crypto from 'node:crypto'
import {
  archiveReferencedRefusalEvidencePgAsync,
  pruneOrphanedRefusalEvidencePgAsync,
} from '../repos/refusal-evidence-logs-repo.mjs'
import { markDashboardUsageDirty } from './dashboard-aggregator.mjs'

// SSOT column specs matching PostgreSQL DDL (`001_init.sql` + `006` + `007`).
const USAGE_LOG_COLUMN_SPECS = Object.freeze([
  ['id', 'text'],
  ['request_id', 'text'],
  ['created_at', 'text'],
  ['log_mode', 'text'],
  ['method', 'text'],
  ['path', 'text'],
  ['protocol', 'text'],
  ['model', 'text'],
  ['stream', 'integer'],
  ['status', 'integer'],
  ['duration_ms', 'bigint'],
  ['api_key_kind', 'text'],
  ['api_key_id', 'text'],
  ['vm_id', 'text'],
  ['account_id', 'text'],
  ['workspace', 'text'],
  ['input_tokens', 'bigint'],
  ['output_tokens', 'bigint'],
  ['error_code', 'text'],
  ['error_message', 'text'],
  ['user_agent', 'text'],
  ['ip_address', 'text'],
  ['api_key_presented', 'text'],
  ['has_tools', 'integer'],
  ['via', 'text'],
  ['cache_read_tokens', 'bigint'],
  ['cache_creation_tokens', 'bigint'],
  ['cache_creation_5m_tokens', 'bigint'],
  ['cache_creation_1h_tokens', 'bigint'],
  ['requested_model', 'text'],
  ['upstream_model', 'text'],
  ['model_mismatch', 'integer'],
  ['first_token_ms', 'bigint'],
  ['first_byte_ms', 'bigint'],
  ['generation_ms', 'bigint'],
  ['stop_reason', 'text'],
  ['attempt_count', 'integer'],
  ['final_state', 'text'],
  ['final_account_id', 'text'],
  ['usage_account_id', 'text'],
  ['input_cost', 'double precision'],
  ['output_cost', 'double precision'],
  ['cache_read_cost', 'double precision'],
  ['cache_creation_cost', 'double precision'],
  ['web_search_requests', 'integer'],
  ['web_search_cost', 'double precision'],
  ['total_cost', 'double precision'],
  ['pricing_model', 'text'],
  ['price_source', 'text'],
  ['price_version', 'text'],
  ['user_id', 'text'],
  ['group_id', 'bigint'],
  ['actual_cost', 'double precision'],
  ['rate_multiplier', 'double precision'],
  ['service_tier', 'text'],
  ['upstream_service_tier', 'text'],
  ['speed', 'text'],
  ['long_context', 'integer'],
  ['session_id', 'text'],
  ['outbound_session_id', 'text'],
  ['scheduler_session_id', 'text'],
  ['reasoning_effort', 'text'],
  ['actual_reasoning_effort', 'text'],
  ['inbound_device_id', 'text'],
  ['upstream_status', 'integer'],
  ['upstream_400_message', 'text'],
  ['intercept', 'text'],
  ['jev_state', 'text'],
  ['vm_owner_user_id', 'text'],
  ['image_model', 'text'],
  ['image_usage', 'text'],
  ['image_input_tokens', 'bigint'],
  ['image_output_tokens', 'bigint'],
  ['image_cost', 'double precision'],
  ['advisor_usage', 'text'],
  ['advisor_cost', 'double precision'],
  ['upstream_type', 'text'],
  ['error_details', 'text'],
])

const REQUEST_ATTEMPT_COLUMN_SPECS = Object.freeze([
  ['request_id', 'text'],
  ['attempt_no', 'integer'],
  ['vm_id', 'text'],
  ['account_id', 'text'],
  ['model', 'text'],
  ['selection_reason', 'text'],
  ['selection_notes_json', 'text'],
  ['started_at', 'text'],
  ['completed_at', 'text'],
  ['upstream_status', 'integer'],
  ['error_scope', 'text'],
  ['action', 'text'],
  ['cooldown_until', 'bigint'],
  ['downstream_committed', 'integer'],
  ['terminal_state', 'text'],
  ['usage_json', 'text'],
  ['wait_ms', 'bigint'],
  ['ttft_ms', 'bigint'],
  ['latency_ms', 'bigint'],
  ['queue_wait_ms', 'bigint'],
  ['scheduling_ms', 'bigint'],
  ['error_code', 'text'],
  ['upstream_type', 'text'],
  ['error_details_json', 'text'],
  ['hop_request_id', 'text'],
  ['provider_run_id', 'text'],
  ['provider_turn_id', 'text'],
  ['provider_attempt_id', 'bigint'],
  ['provider_request_id', 'text'],
])

const REQUEST_DEBUG_COLUMN_SPECS = Object.freeze([
  ['request_id', 'text'],
  ['ts', 'text'],
  ['record_json', 'text'],
])

export const USAGE_LOG_COLUMNS = Object.freeze(USAGE_LOG_COLUMN_SPECS.map(([c]) => c))
export const USAGE_LOG_COLUMN_TYPES = Object.freeze(USAGE_LOG_COLUMN_SPECS.map(([, t]) => t))

export const REQUEST_ATTEMPT_COLUMNS = Object.freeze(REQUEST_ATTEMPT_COLUMN_SPECS.map(([c]) => c))
export const REQUEST_ATTEMPT_COLUMN_TYPES = Object.freeze(REQUEST_ATTEMPT_COLUMN_SPECS.map(([, t]) => t))

export const REQUEST_DEBUG_COLUMNS = Object.freeze(REQUEST_DEBUG_COLUMN_SPECS.map(([c]) => c))
export const REQUEST_DEBUG_COLUMN_TYPES = Object.freeze(REQUEST_DEBUG_COLUMN_SPECS.map(([, t]) => t))

const ZERO_DEFAULT_USAGE_COLUMNS = new Set([
  'input_tokens',
  'output_tokens',
  'cache_read_tokens',
  'cache_creation_5m_tokens',
  'cache_creation_1h_tokens',
  'web_search_requests',
  'image_input_tokens',
  'image_output_tokens',
])

const JSON_TEXT_USAGE_COLUMNS = new Set(['error_details', 'advisor_usage', 'image_usage'])

const DEFAULT_BATCH_SIZE = 256
const DEFAULT_FLUSH_INTERVAL_MS = 200
const DEFAULT_MAX_PENDING = 20_000
const DEFAULT_CONCURRENCY = 2
const MAX_CONCURRENCY = 4
const DEFAULT_MAX_DEBUG_BYTES = 4 * 1024 * 1024
const DEFAULT_MAX_PARAMS_PER_QUERY = 60_000
const DEFAULT_CLEANUP_BATCH_SIZE = 5000
const DEFAULT_CLEANUP_MAX_BATCHES = 200

const RETENTION_LOCK_KEY = 'vm2api_retention_cleanup_v1'
const PRUNED_THROUGH_KEY = 'usage_logs_pruned_through'
const V2_WATERMARK_KEY = 'dashboard_rollup_v2_watermark'

function parseSettingIsoMs(raw) {
  if (raw == null || raw === '') return NaN
  let val = raw
  if (typeof val === 'string') {
    const trimmed = val.trim()
    if (!trimmed) return NaN
    try {
      val = JSON.parse(trimmed)
    } catch {
      val = trimmed
    }
  }
  if (typeof val !== 'string') return NaN
  const s = val.trim()
  return s ? Date.parse(s) : NaN
}

/**
 * Guard `usage_logs` retention pruning against deleting rows that have not yet been
 * aggregated into `usage_dashboard_*` (including v2 `usage_dashboard_hourly_accounts`).
 *
 * - Missing/empty watermark -> skip usage_logs pruning (`ok: false`) so raw rows are never lost.
 * - Otherwise clamp cutoff to `min(usageCutoffIso, lastAggregatedAt, v2Watermark)`.
 */
export function resolveRetentionUsageCutoff(usageCutoffIso, { lastAggregatedAt = null, v2Watermark = null } = {}) {
  const wmStr = typeof lastAggregatedAt === 'string' ? lastAggregatedAt.trim() : ''
  const wmMs = wmStr ? Date.parse(wmStr) : NaN
  if (!Number.isFinite(wmMs)) {
    return { ok: false, cutoff: null, clamped: false, reason: 'aggregation_watermark_empty' }
  }
  const v2Ms = parseSettingIsoMs(v2Watermark)
  if (!Number.isFinite(v2Ms)) {
    return { ok: false, cutoff: null, clamped: false, reason: 'v2_watermark_empty' }
  }
  const safeMs = Math.min(wmMs, v2Ms)
  const cutoffMs = Date.parse(String(usageCutoffIso || ''))
  if (!Number.isFinite(cutoffMs) || cutoffMs <= safeMs) {
    return { ok: true, cutoff: usageCutoffIso, clamped: false, watermark: new Date(safeMs).toISOString() }
  }
  const clampedIso = new Date(safeMs).toISOString()
  return { ok: true, cutoff: clampedIso, clamped: true, watermark: clampedIso }
}

const PG_AGGREGATION_WATERMARK_SQL = `
SELECT
  (SELECT last_aggregated_at FROM usage_dashboard_aggregation_watermark WHERE id = 1) AS last_aggregated_at,
  (SELECT value FROM settings WHERE key = $1) AS v2_watermark
`

// Matches `LIFETIME_ACCOUNT_SQL` and `TOTAL_TOKENS_SQL` in `src/lib/db/repos/usage-logs-repo.mjs`
// (using PostgreSQL-native COALESCE instead of SQLite IFNULL).
const PG_LIFETIME_ACCOUNT_SQL = `COALESCE(NULLIF(usage_account_id, ''),
  NULLIF(NULLIF(COALESCE(NULLIF(final_account_id, ''), NULLIF(account_id, '')), COALESCE(vm_id, '')), '—'))`
const PG_TOTAL_TOKENS_SQL =
  'COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0) + COALESCE(cache_read_tokens, 0) + COALESCE(cache_creation_tokens, 0)'

const USAGE_LOG_CONFLICT_SQL = 'ON CONFLICT (request_id) DO NOTHING'

const REQUEST_ATTEMPT_CONFLICT_SQL = `ON CONFLICT (request_id, attempt_no) DO UPDATE SET
  vm_id = COALESCE(EXCLUDED.vm_id, request_attempts.vm_id),
  account_id = COALESCE(EXCLUDED.account_id, request_attempts.account_id),
  model = COALESCE(EXCLUDED.model, request_attempts.model),
  selection_reason = COALESCE(EXCLUDED.selection_reason, request_attempts.selection_reason),
  selection_notes_json = COALESCE(EXCLUDED.selection_notes_json, request_attempts.selection_notes_json),
  completed_at = COALESCE(EXCLUDED.completed_at, request_attempts.completed_at),
  upstream_status = COALESCE(EXCLUDED.upstream_status, request_attempts.upstream_status),
  error_scope = COALESCE(EXCLUDED.error_scope, request_attempts.error_scope),
  action = COALESCE(EXCLUDED.action, request_attempts.action),
  cooldown_until = COALESCE(EXCLUDED.cooldown_until, request_attempts.cooldown_until),
  downstream_committed = GREATEST(request_attempts.downstream_committed, EXCLUDED.downstream_committed),
  terminal_state = CASE
    WHEN EXCLUDED.terminal_state IS NOT NULL AND EXCLUDED.terminal_state <> 'started' THEN EXCLUDED.terminal_state
    ELSE COALESCE(request_attempts.terminal_state, EXCLUDED.terminal_state)
  END,
  usage_json = COALESCE(EXCLUDED.usage_json, request_attempts.usage_json),
  wait_ms = COALESCE(EXCLUDED.wait_ms, request_attempts.wait_ms),
  ttft_ms = COALESCE(EXCLUDED.ttft_ms, request_attempts.ttft_ms),
  latency_ms = COALESCE(EXCLUDED.latency_ms, request_attempts.latency_ms),
  queue_wait_ms = COALESCE(EXCLUDED.queue_wait_ms, request_attempts.queue_wait_ms),
  scheduling_ms = COALESCE(EXCLUDED.scheduling_ms, request_attempts.scheduling_ms),
  error_code = COALESCE(EXCLUDED.error_code, request_attempts.error_code),
  upstream_type = COALESCE(EXCLUDED.upstream_type, request_attempts.upstream_type),
  error_details_json = COALESCE(EXCLUDED.error_details_json, request_attempts.error_details_json),
  hop_request_id = COALESCE(EXCLUDED.hop_request_id, request_attempts.hop_request_id),
  provider_run_id = COALESCE(EXCLUDED.provider_run_id, request_attempts.provider_run_id),
  provider_turn_id = COALESCE(EXCLUDED.provider_turn_id, request_attempts.provider_turn_id),
  provider_attempt_id = COALESCE(EXCLUDED.provider_attempt_id, request_attempts.provider_attempt_id),
  provider_request_id = COALESCE(EXCLUDED.provider_request_id, request_attempts.provider_request_id)`

const REQUEST_DEBUG_CONFLICT_SQL = `ON CONFLICT (request_id) DO UPDATE SET
  ts = EXCLUDED.ts,
  record_json = EXCLUDED.record_json`

function stripNul(value) {
  if (typeof value !== 'string') return value
  return value.includes('\0') ? value.replace(/\0/g, '') : value
}

function normalizeCooldownUntilMs(value) {
  if (value == null || value === '') return null
  if (typeof value === 'bigint') return Number(value)
  if (typeof value === 'number') return Number.isFinite(value) ? Math.trunc(value) : null
  if (typeof value === 'string') {
    const trimmed = value.trim()
    if (!trimmed) return null
    if (/^-?\d+(\.\d+)?$/.test(trimmed)) {
      const n = Number(trimmed)
      return Number.isFinite(n) ? Math.trunc(n) : null
    }
    const parsed = Date.parse(trimmed)
    return Number.isFinite(parsed) ? Math.trunc(parsed) : null
  }
  return null
}

function normalizeProviderAttemptId(value) {
  if (value == null || value === '') return null
  if (typeof value === 'bigint') {
    const n = Number(value)
    return Number.isSafeInteger(n) && n >= 0 ? n : null
  }
  if (typeof value === 'number') return Number.isSafeInteger(value) && value >= 0 ? value : null
  if (typeof value === 'string' && /^\d+$/.test(value.trim())) {
    const n = Number(value.trim())
    return Number.isSafeInteger(n) && n >= 0 ? n : null
  }
  return null
}

function safeJsonStringify(value, fallback = '{"_error":"serialize_failed"}') {
  try {
    const seen = new WeakSet()
    const raw = JSON.stringify(value, (_key, v) => {
      if (typeof v === 'string') return stripNul(v)
      if (typeof v === 'bigint') return Number.isSafeInteger(Number(v)) ? Number(v) : String(v)
      if (v && typeof v === 'object') {
        if (seen.has(v)) return '[Circular]'
        seen.add(v)
        if (!Array.isArray(v) && Object.keys(v).some((k) => k.includes('\0'))) {
          const cleaned = Object.create(null)
          for (const [ok, ov] of Object.entries(v)) cleaned[stripNul(ok)] = ov
          seen.add(cleaned)
          return cleaned
        }
      }
      return v
    })
    return stripNul(raw ?? 'null')
  } catch {
    return fallback
  }
}

function truncateUtf8ByBytes(str, maxBytes) {
  if (maxBytes <= 0 || !str) return ''
  if (Buffer.byteLength(str, 'utf8') <= maxBytes) return str
  // Binary search on UTF-16 code units while avoiding trailing half-surrogates.
  let lo = 0
  let hi = Math.min(str.length, maxBytes)
  while (lo < hi) {
    const mid = (lo + hi + 1) >> 1
    let slice = str.slice(0, mid)
    if (slice.length > 0) {
      const last = slice.charCodeAt(slice.length - 1)
      if (last >= 0xd800 && last <= 0xdbff) slice = slice.slice(0, -1)
    }
    if (Buffer.byteLength(slice, 'utf8') <= maxBytes) lo = mid
    else hi = mid - 1
  }
  let out = str.slice(0, lo)
  if (out.length > 0) {
    const last = out.charCodeAt(out.length - 1)
    if (last >= 0xd800 && last <= 0xdbff) out = out.slice(0, -1)
  }
  return out
}

function coerceUnnestValue(value, pgType) {
  if (value == null) return null
  if (pgType === 'integer' || pgType === 'bigint') {
    if (value === '') return null
    if (typeof value === 'boolean') return value ? 1 : 0
    if (typeof value === 'bigint') {
      const n = Number(value)
      return Number.isSafeInteger(n) ? n : String(value)
    }
    const n = Number(value)
    return Number.isFinite(n) ? Math.trunc(n) : null
  }
  if (pgType === 'double precision') {
    if (value === '') return null
    const n = Number(value)
    return Number.isFinite(n) ? n : null
  }
  if (pgType === 'boolean') {
    if (value === '') return null
    return Boolean(value)
  }
  // text and other string-like types
  return typeof value === 'string' ? stripNul(value) : stripNul(String(value))
}

function resolveSynchronousCommit(optValue, envValue = process.env.VM2API_LOG_SYNC_COMMIT) {
  if (typeof optValue === 'boolean') return optValue
  const raw = optValue != null && optValue !== '' ? String(optValue) : String(envValue ?? '')
  const norm = raw.trim().toLowerCase()
  if (norm === 'on' || norm === 'true' || norm === '1') return true
  return false
}

/**
 * Convert a usage log summary object to the ordered parameter array matching `USAGE_LOG_COLUMNS`.
 * Preserves full parity with `UsageLogsRepo`'s `toRow()` (including `ts` -> `created_at`,
 * `ip` -> `ip_address`, nullable `cache_creation_tokens`, and boolean -> 0/1 conversions).
 */
export function usageLogToRow(rec = {}) {
  return USAGE_LOG_COLUMNS.map((c) => {
    if (c === 'id') return stripNul(rec.id ?? rec.request_id ?? crypto.randomUUID())
    if (c === 'created_at') return stripNul(rec.created_at ?? rec.ts ?? new Date().toISOString())
    if (c === 'ip_address') return stripNul(rec.ip_address ?? rec.ip ?? null)
    if (c === 'stream') return rec.stream ? 1 : 0
    if (c === 'has_tools') return rec.has_tools == null ? null : rec.has_tools ? 1 : 0
    if (c === 'model_mismatch') return rec.model_mismatch == null ? null : rec.model_mismatch ? 1 : 0
    if (c === 'long_context') return rec.long_context == null ? null : rec.long_context ? 1 : 0
    if (JSON_TEXT_USAGE_COLUMNS.has(c)) {
      const val = rec[c]
      if (val == null || val === '') return null
      return typeof val === 'string' ? stripNul(val) : safeJsonStringify(val)
    }
    if (c === 'cache_creation_tokens') {
      return rec[c] == null ? null : Number(rec[c]) || 0
    }
    if (ZERO_DEFAULT_USAGE_COLUMNS.has(c)) {
      return Number(rec[c]) || 0
    }
    return rec[c] == null ? null : stripNul(rec[c])
  })
}

/**
 * Normalize a `request_attempts` record (accepting both snake_case and camelCase inputs).
 */
export function normalizeAttemptRecord(rec = {}) {
  const requestId = stripNul(rec.request_id ?? rec.requestId ?? null)
  const attemptNoRaw = rec.attempt_no ?? rec.attemptNo
  const attemptNo = attemptNoRaw == null ? null : Number(attemptNoRaw)

  let usageJson = null
  if (rec.usage_json !== undefined) {
    usageJson =
      rec.usage_json == null
        ? null
        : typeof rec.usage_json === 'string'
          ? stripNul(rec.usage_json)
          : safeJsonStringify(rec.usage_json)
  } else if (rec.usage !== undefined) {
    usageJson = rec.usage == null ? null : safeJsonStringify(rec.usage)
  }

  let errorDetailsJson = null
  if (rec.error_details_json !== undefined) {
    errorDetailsJson =
      rec.error_details_json == null
        ? null
        : typeof rec.error_details_json === 'string'
          ? stripNul(rec.error_details_json)
          : safeJsonStringify(rec.error_details_json)
  } else {
    const rawErrDetails = rec.error_details ?? rec.errorDetails
    if (rawErrDetails != null) {
      errorDetailsJson = typeof rawErrDetails === 'string' ? stripNul(rawErrDetails) : safeJsonStringify(rawErrDetails)
    }
  }

  const rawCommitted = rec.downstream_committed ?? rec.downstreamCommitted
  const rawTurnId = rec.provider_turn_id ?? rec.providerTurnId
  const providerTurnId =
    typeof rawTurnId === 'number' && Number.isSafeInteger(rawTurnId) && rawTurnId >= 0
      ? String(rawTurnId)
      : rawTurnId == null
        ? null
        : stripNul(String(rawTurnId))

  return {
    request_id: requestId,
    attempt_no: attemptNo,
    vm_id: stripNul(rec.vm_id ?? rec.vmId ?? null),
    account_id: stripNul(rec.account_id ?? rec.accountId ?? null),
    model: stripNul(rec.model ?? null),
    selection_reason: stripNul(rec.selection_reason ?? rec.selectionReason ?? null),
    selection_notes_json: stripNul(rec.selection_notes_json ?? null),
    started_at: stripNul(rec.started_at ?? rec.startedAt ?? null),
    completed_at: stripNul(rec.completed_at ?? rec.completedAt ?? null),
    upstream_status: rec.upstream_status ?? rec.upstreamStatus ?? null,
    error_scope: stripNul(rec.error_scope ?? rec.errorScope ?? null),
    action: stripNul(rec.action ?? null),
    cooldown_until: normalizeCooldownUntilMs(rec.cooldown_until ?? rec.cooldownUntil),
    downstream_committed: rawCommitted ? 1 : 0,
    terminal_state: stripNul(rec.terminal_state ?? rec.terminalState ?? null),
    usage_json: usageJson,
    wait_ms: rec.wait_ms ?? rec.waitMs ?? null,
    ttft_ms: rec.ttft_ms ?? rec.ttftMs ?? null,
    latency_ms: rec.latency_ms ?? rec.latencyMs ?? null,
    queue_wait_ms: rec.queue_wait_ms ?? rec.queueWaitMs ?? null,
    scheduling_ms: rec.scheduling_ms ?? rec.schedulingMs ?? null,
    error_code: stripNul(rec.error_code ?? rec.errorCode ?? null),
    upstream_type: stripNul(rec.upstream_type ?? rec.upstreamType ?? null),
    error_details_json: errorDetailsJson,
    hop_request_id: stripNul(rec.hop_request_id ?? rec.hopRequestId ?? null),
    provider_run_id: stripNul(rec.provider_run_id ?? rec.providerRunId ?? null),
    provider_turn_id: providerTurnId,
    provider_attempt_id: normalizeProviderAttemptId(rec.provider_attempt_id ?? rec.providerAttemptId),
    provider_request_id: stripNul(rec.provider_request_id ?? rec.providerRequestId ?? null),
  }
}

function mergeAttemptRecords(prev, next) {
  const out = { ...prev }
  out.started_at = prev.started_at || next.started_at || null
  out.downstream_committed = Math.max(prev.downstream_committed ? 1 : 0, next.downstream_committed ? 1 : 0)
  out.terminal_state =
    next.terminal_state != null && next.terminal_state !== 'started'
      ? next.terminal_state
      : (prev.terminal_state ?? next.terminal_state ?? null)

  for (const col of REQUEST_ATTEMPT_COLUMNS) {
    if (
      col === 'request_id' ||
      col === 'attempt_no' ||
      col === 'started_at' ||
      col === 'downstream_committed' ||
      col === 'terminal_state'
    ) {
      continue
    }
    out[col] = next[col] != null ? next[col] : (prev[col] ?? null)
  }
  return out
}

function attemptToRow(norm) {
  const startedAt = norm.started_at || norm.completed_at || new Date().toISOString()
  return REQUEST_ATTEMPT_COLUMNS.map((c) => {
    if (c === 'started_at') return startedAt
    if (c === 'downstream_committed') return norm.downstream_committed ? 1 : 0
    return norm[c] ?? null
  })
}

/**
 * Normalize and size-cap a `request_log_debug` record to `maxDebugBytes` UTF-8 bytes.
 * Always produces valid JSON so `UsageLogsRepo.getDebug()` can parse truncated rows cleanly.
 */
export function normalizeDebugRecord(requestIdOrObj, ts, record, maxDebugBytes = DEFAULT_MAX_DEBUG_BYTES) {
  let reqId
  let timestamp
  let rawRecord
  if (requestIdOrObj && typeof requestIdOrObj === 'object') {
    reqId = requestIdOrObj.request_id ?? requestIdOrObj.requestId ?? requestIdOrObj.id ?? null
    timestamp = requestIdOrObj.ts ?? requestIdOrObj.created_at ?? null
    rawRecord =
      requestIdOrObj.record_json !== undefined
        ? requestIdOrObj.record_json
        : requestIdOrObj.record !== undefined
          ? requestIdOrObj.record
          : requestIdOrObj
  } else {
    reqId = requestIdOrObj
    timestamp = ts
    rawRecord = record
  }

  const request_id = stripNul(reqId == null ? '' : String(reqId))
  const finalTs = stripNul(timestamp || new Date().toISOString())
  let recordJson = typeof rawRecord === 'string' ? stripNul(rawRecord) : safeJsonStringify(rawRecord ?? {})

  const cap = Number.isFinite(Number(maxDebugBytes))
    ? Math.max(0, Math.trunc(Number(maxDebugBytes)))
    : DEFAULT_MAX_DEBUG_BYTES
  const byteLen = Buffer.byteLength(recordJson, 'utf8')

  if (cap > 0 && byteLen > cap) {
    const base = {
      _truncated: true,
      _original_bytes: byteLen,
      _max_bytes: cap,
    }
    let metaObj = rawRecord && typeof rawRecord === 'object' && !Array.isArray(rawRecord) ? rawRecord : null
    if (
      !metaObj &&
      typeof rawRecord === 'string' &&
      byteLen <= 8 * 1024 * 1024 &&
      recordJson.trimStart().startsWith('{')
    ) {
      try {
        const parsed = JSON.parse(recordJson)
        if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) metaObj = parsed
      } catch {
        // Leave non-JSON strings without extracted metadata.
      }
    }
    const fitsWithPreview = (obj) => Buffer.byteLength(safeJsonStringify({ ...obj, preview: '' }), 'utf8') < cap
    if (metaObj) {
      if (metaObj.headers && typeof metaObj.headers === 'object' && !Array.isArray(metaObj.headers)) {
        const hdrJson = stripNul(safeJsonStringify(metaObj.headers))
        if (Buffer.byteLength(hdrJson, 'utf8') <= 8192) {
          try {
            const clonedHeaders = JSON.parse(hdrJson)
            if (
              clonedHeaders &&
              typeof clonedHeaders === 'object' &&
              !Array.isArray(clonedHeaders) &&
              fitsWithPreview({ ...base, headers: clonedHeaders })
            ) {
              base.headers = clonedHeaders
            }
          } catch {
            // Skip unparseable header snapshots on truncated records.
          }
        }
      }
      for (const k of ['id', 'request_id', 'ts', 'status', 'model', 'path', 'method', 'error_code']) {
        if (metaObj[k] != null && typeof metaObj[k] !== 'object') {
          const val = stripNul(metaObj[k])
          if (fitsWithPreview({ ...base, [k]: val })) {
            base[k] = val
          }
        }
      }
    }
    const baseJson = safeJsonStringify({ ...base, preview: '' })
    const baseBytes = Buffer.byteLength(baseJson, 'utf8')
    if (baseBytes < cap) {
      // Reserve extra headroom for JSON string escaping (quotes/backslashes/newlines).
      const room = cap - baseBytes
      let preview = truncateUtf8ByBytes(recordJson, room)
      let candidate = safeJsonStringify({ ...base, preview })
      while (Buffer.byteLength(candidate, 'utf8') > cap && preview.length > 0) {
        preview = preview.slice(0, Math.floor(preview.length * 0.75))
        if (preview.length > 0) {
          const last = preview.charCodeAt(preview.length - 1)
          if (last >= 0xd800 && last <= 0xdbff) preview = preview.slice(0, -1)
        }
        candidate = safeJsonStringify({ ...base, preview })
      }
      recordJson = candidate
    } else {
      const minimal = safeJsonStringify({ _truncated: true, _original_bytes: byteLen })
      recordJson = Buffer.byteLength(minimal, 'utf8') <= cap ? minimal : '{"_truncated":true}'
    }
  }

  return {
    request_id,
    ts: finalTs,
    record_json: recordJson,
  }
}

/**
 * Build a single parameterized multi-row PostgreSQL `VALUES` `INSERT` statement.
 * Kept exported for backwards compatibility and unit tests.
 * @returns {{ sql: string, params: any[] }}
 */
export function buildMultiRowInsert(table, columns, rows, conflictClause = '') {
  const colCount = columns.length
  const params = new Array(rows.length * colCount)
  const tuplePlaceholders = new Array(rows.length)
  let p = 0

  for (let r = 0; r < rows.length; r += 1) {
    const row = rows[r]
    const placeholders = new Array(colCount)
    for (let c = 0; c < colCount; c += 1) {
      params[p] = row[c]
      p += 1
      placeholders[c] = `$${p}`
    }
    tuplePlaceholders[r] = `(${placeholders.join(', ')})`
  }

  const suffix = conflictClause ? ` ${conflictClause}` : ''
  const sql = `INSERT INTO ${table} (${columns.join(', ')}) VALUES ${tuplePlaceholders.join(', ')}${suffix}`
  return { sql, params }
}

const _unnestSqlCache = new Map()

/**
 * Build a fixed-parameter PostgreSQL `UNNEST($1::type[], ...)` batch `INSERT` statement.
 * Parameter count is fixed at `columns.length` regardless of row count, enabling PG
 * prepared-plan reuse and eliminating the 65,535 parameter ceiling.
 * @returns {{ sql: string, params: any[][] }}
 */
export function buildUnnestInsert(table, columns, columnTypes, rows, conflictClause = '') {
  if (!Array.isArray(columnTypes) || columnTypes.length !== columns.length) {
    throw new TypeError(`buildUnnestInsert(${table}) requires columnTypes matching columns length`)
  }
  const colCount = columns.length
  const rowCount = rows.length
  const cacheKey = `${table}\0${columns.join(',')}\0${columnTypes.join(',')}\0${conflictClause}`
  let sql = _unnestSqlCache.get(cacheKey)
  if (!sql) {
    const unnestArgs = new Array(colCount)
    for (let c = 0; c < colCount; c += 1) {
      unnestArgs[c] = `$${c + 1}::${columnTypes[c]}[]`
    }
    const suffix = conflictClause ? ` ${conflictClause}` : ''
    sql = `INSERT INTO ${table} (${columns.join(', ')}) SELECT * FROM UNNEST(${unnestArgs.join(', ')})${suffix}`
    _unnestSqlCache.set(cacheKey, sql)
  }

  const params = new Array(colCount)
  for (let c = 0; c < colCount; c += 1) {
    const pgType = columnTypes[c]
    const colArr = new Array(rowCount)
    for (let r = 0; r < rowCount; r += 1) {
      colArr[r] = coerceUnnestValue(rows[r][c], pgType)
    }
    params[c] = colArr
  }
  return { sql, params }
}

function clampPositiveInt(value, fallback, min = 1, max = Number.MAX_SAFE_INTEGER) {
  const n = Number(value)
  if (!Number.isFinite(n)) return fallback
  return Math.min(max, Math.max(min, Math.trunc(n)))
}

export class PgLogWriter {
  constructor(pool, opts = {}) {
    if (!pool || typeof pool.query !== 'function') {
      throw new TypeError('PgLogWriter requires a pg pool with a query() method')
    }
    this.pool = pool
    this.batchSize = clampPositiveInt(opts.batchSize, DEFAULT_BATCH_SIZE, 1, 10_000)
    this.flushIntervalMs = clampPositiveInt(opts.flushIntervalMs, DEFAULT_FLUSH_INTERVAL_MS, 5, 60_000)
    this.maxPending = clampPositiveInt(opts.maxPending, DEFAULT_MAX_PENDING, 1, 500_000)
    this.concurrency = clampPositiveInt(opts.concurrency, DEFAULT_CONCURRENCY, 1, MAX_CONCURRENCY)
    this.synchronousCommit = resolveSynchronousCommit(opts.synchronousCommit)
    this.useUnnest = opts.useUnnest !== false
    this.maxDebugBytes = clampPositiveInt(
      opts.maxDebugBytes ?? opts.maxDebugRecordBytes ?? process.env.VM2API_PG_LOG_MAX_DEBUG_BYTES,
      DEFAULT_MAX_DEBUG_BYTES,
      0,
      50 * 1024 * 1024,
    )
    this.maxParamsPerQuery = clampPositiveInt(opts.maxParamsPerQuery, DEFAULT_MAX_PARAMS_PER_QUERY, 256, 65_535)
    this.maxRowsPerQuery = clampPositiveInt(opts.maxRowsPerQuery, Math.max(this.batchSize, 10_000), 1, 50_000)
    this.onFlushed = typeof opts.onFlushed === 'function' ? opts.onFlushed : null
    this.onError =
      typeof opts.onError === 'function'
        ? opts.onError
        : (err, ctx) => {
            console.warn(`[pg-log-writer] ${ctx?.table || 'write'} ${ctx?.phase || 'error'}:`, err?.message || err)
          }

    this._usageQueue = []
    this._attemptQueue = []
    this._debugQueue = []

    this._timer = null
    this._urgentScheduled = false
    this._activeChannels = new Set()
    this._closing = false
    this._closed = false
    this._lastOverflowWarnAt = 0

    this._stats = {
      enqueued: 0,
      flushed: 0,
      batches: 0,
      fallbacks: 0,
      overflowDirect: 0,
      dropped: 0,
      errors: 0,
      lastFlushMs: 0,
      lastFlushAt: null,
    }
  }

  pending() {
    return this._usageQueue.length + this._attemptQueue.length + this._debugQueue.length
  }

  stats() {
    return {
      queued: this.pending(),
      enqueued: this._stats.enqueued,
      flushed: this._stats.flushed,
      batches: this._stats.batches,
      fallbacks: this._stats.fallbacks,
      overflowDirect: this._stats.overflowDirect,
      dropped: this._stats.dropped,
      errors: this._stats.errors,
      lastFlushMs: this._stats.lastFlushMs,
      lastFlushAt: this._stats.lastFlushAt,
      concurrency: this.concurrency,
      activeChannels: this._activeChannels.size,
      synchronousCommit: this.synchronousCommit,
      queues: {
        usageLogs: this._usageQueue.length,
        attempts: this._attemptQueue.length,
        debugRecords: this._debugQueue.length,
      },
      closed: this._closed,
    }
  }

  /**
   * Enqueue a `usage_logs` summary row (and optional paired `request_log_debug` record).
   * Never silently drops: overflows trigger urgent flush + direct async write.
   */
  enqueueUsageLog(record, debugRecord = null) {
    if (!record || typeof record !== 'object') return false
    const okMain = this._enqueueItem('usage_logs', record)
    if (debugRecord != null) {
      const reqId = record.request_id || record.id
      const ts = record.created_at || record.ts || new Date().toISOString()
      this._enqueueItem('request_log_debug', normalizeDebugRecord(reqId, ts, debugRecord, this.maxDebugBytes))
    }
    return okMain
  }

  /**
   * Enqueue a `request_attempts` row (supports begin, complete, or full attempt upsert).
   */
  enqueueAttempt(attempt) {
    if (!attempt || typeof attempt !== 'object') return false
    return this._enqueueItem('request_attempts', normalizeAttemptRecord(attempt))
  }

  /**
   * Merge a Gemini tool-continuation drain turn directly into a parent row that is
   * still buffered in `_usageQueue` / `_debugQueue` (zero DB I/O, keeps micro-batch intact).
   * Returns `true` if handled in-memory, or `false` if the parent has already left the queue.
   */
  mergeToolContinuationInQueue(parentRequestId, { durationMs = 0, continuation = null } = {}) {
    if (this._closed || !parentRequestId) return false
    const targetId = String(parentRequestId).trim()
    if (!targetId) return false
    const usageItem = this._usageQueue.find((item) => item && String(item.request_id || '') === targetId)
    if (!usageItem) return false

    const hasContinuation = continuation != null && typeof continuation === 'object'
    let debugIdx = -1
    if (hasContinuation) {
      for (let i = this._debugQueue.length - 1; i >= 0; i -= 1) {
        if (this._debugQueue[i]?.request_id === targetId) {
          debugIdx = i
          break
        }
      }
      // If parent was logged in debug mode but its debug row already left the queue,
      // fall back to the flush + DB merge path so debug continuation is not lost.
      if (usageItem.log_mode === 'debug' && debugIdx === -1) return false
    }

    const deltaMs = Number.isFinite(Number(durationMs)) && Number(durationMs) > 0 ? Math.trunc(Number(durationMs)) : 0
    if (deltaMs > 0) {
      usageItem.duration_ms = (Number(usageItem.duration_ms) || 0) + deltaMs
    }

    if (hasContinuation) {
      if (debugIdx !== -1) {
        const dbgItem = this._debugQueue[debugIdx]
        if (dbgItem?.record_json) {
          try {
            const rec = JSON.parse(dbgItem.record_json)
            if (rec && typeof rec === 'object' && !rec._truncated) {
              if (deltaMs > 0) rec.duration_ms = (Number(rec.duration_ms) || 0) + deltaMs
              const hopMeta = rec.hop_meta && typeof rec.hop_meta === 'object' ? rec.hop_meta : {}
              const list = Array.isArray(hopMeta.tool_continuations) ? [...hopMeta.tool_continuations] : []
              if (list.length < 64) list.push(continuation)
              rec.hop_meta = { ...hopMeta, tool_continuations: list }
              this._debugQueue[debugIdx] = normalizeDebugRecord(
                targetId,
                rec.ts || dbgItem.ts || new Date().toISOString(),
                rec,
                this.maxDebugBytes,
              )
            }
          } catch {}
        }
      } else {
        const ts = usageItem.created_at || usageItem.ts || continuation.ts || new Date().toISOString()
        this._enqueueItem(
          'request_log_debug',
          normalizeDebugRecord(
            targetId,
            ts,
            {
              request_id: targetId,
              ts,
              duration_ms: Number(usageItem.duration_ms) || deltaMs,
              hop_meta: { tool_continuations: [continuation] },
            },
            this.maxDebugBytes,
          ),
        )
      }
    }
    return true
  }

  _warnOverflowDrop(table) {
    const now = Date.now()
    if (now - this._lastOverflowWarnAt < 5_000) return
    this._lastOverflowWarnAt = now
    this._reportError(new Error(`PgLogWriter queue full (maxPending=${this.maxPending}), dropping ${table} row`), {
      table,
      phase: 'overflow_drop',
      queued: this.pending(),
      maxPending: this.maxPending,
    })
  }

  _enqueueItem(table, item) {
    if (this._closed) {
      this._stats.dropped += 1
      return false
    }

    // Hard-bounded backpressure: when buffered items hit `maxPending`, synchronously
    // dispatch idle writer channels first so normal bursts drain without dropping.
    // If all channels are busy (PG stalled) and the buffer remains full, shed low-value
    // debug rows first and reject overflow rows so queued memory stays <= maxPending.
    const overflowing = this.pending() >= this.maxPending
    if (overflowing) {
      this._dispatchFlushChannels()
      this._stats.overflowDirect += 1
      if (this.pending() >= this.maxPending) {
        if (table === 'request_log_debug') {
          this._stats.dropped += 1
          this._warnOverflowDrop(table)
          return false
        }
        if (this._debugQueue.length > 0) {
          this._debugQueue.shift()
          this._stats.dropped += 1
          this._warnOverflowDrop('request_log_debug')
        } else {
          this._stats.dropped += 1
          this._warnOverflowDrop(table)
          return false
        }
      }
    }

    this._stats.enqueued += 1
    if (table === 'usage_logs') this._usageQueue.push(item)
    else if (table === 'request_attempts') this._attemptQueue.push(item)
    else this._debugQueue.push(item)

    if (overflowing || this.pending() >= this.batchSize) {
      this._triggerUrgentFlush()
    } else if (!this._closing) {
      this._armTimer()
    }
    return true
  }

  _armTimer() {
    if (this._timer || this._closing || this._closed || this.pending() === 0) return
    this._timer = setTimeout(() => {
      this._timer = null
      this._dispatchFlushChannels()
    }, this.flushIntervalMs)
    this._timer.unref?.()
  }

  _clearTimer() {
    if (this._timer) {
      clearTimeout(this._timer)
      this._timer = null
    }
  }

  _triggerUrgentFlush() {
    this._clearTimer()
    if (this._urgentScheduled || this._closed) return
    this._urgentScheduled = true
    queueMicrotask(() => {
      this._urgentScheduled = false
      if (this._closed || this.pending() === 0) return
      this._dispatchFlushChannels()
    })
  }

  _buildInsert(table, columns, columnTypes, rows, conflictClause) {
    if (this.useUnnest) {
      return buildUnnestInsert(table, columns, columnTypes, rows, conflictClause)
    }
    return buildMultiRowInsert(table, columns, rows, conflictClause)
  }

  async _queryWithSyncCommit(sql, params) {
    // Use `SET LOCAL synchronous_commit = off` inside a dedicated client transaction when
    // disabled and `pool.connect()` is available. Falls back cleanly to `pool.query()` for
    // mock test pools without `connect()` or when `synchronousCommit === true`.
    if (!this.synchronousCommit && typeof this.pool.connect === 'function') {
      const client = await this.pool.connect()
      try {
        await client.query('BEGIN')
        await client.query('SET LOCAL synchronous_commit = off')
        const res = await client.query(sql, params)
        await client.query('COMMIT')
        return res
      } catch (err) {
        try {
          await client.query('ROLLBACK')
        } catch {}
        throw err
      } finally {
        if (typeof client.release === 'function') client.release()
      }
    }
    return this.pool.query(sql, params)
  }

  _reportError(err, ctx) {
    try {
      this.onError(err, ctx)
    } catch {}
  }

  _notifyFlushed(summary) {
    if (!this.onFlushed) return
    try {
      this.onFlushed(summary)
    } catch {}
  }

  /**
   * Launch up to `this.concurrency` parallel writer channels while queued items remain.
   */
  _dispatchFlushChannels() {
    if (this._closed || this.pending() === 0) return
    this._clearTimer()
    while (!this._closed && this._activeChannels.size < this.concurrency && this.pending() > 0) {
      const usageItems = this._usageQueue.splice(0, this.batchSize)
      const attemptItems = this._attemptQueue.splice(0, this.batchSize)
      const debugItems = this._debugQueue.splice(0, this.batchSize)
      if (usageItems.length === 0 && attemptItems.length === 0 && debugItems.length === 0) break

      const channelPromise = this._executeFlushChannel(usageItems, attemptItems, debugItems)
      this._activeChannels.add(channelPromise)
      channelPromise.finally(() => {
        this._activeChannels.delete(channelPromise)
        if (!this._closing && !this._closed && this.pending() > 0) {
          if (this.pending() >= this.batchSize || this.pending() >= this.maxPending) this._triggerUrgentFlush()
          else this._armTimer()
        }
      })
    }
  }

  async _executeFlushChannel(usageItems, attemptItems, debugItems) {
    const started = performance.now()
    const usageEntries = usageItems.length > 0 ? this._prepareUsageEntries(usageItems) : []
    const attemptEntries = attemptItems.length > 0 ? this._prepareAttemptEntries(attemptItems) : []
    const debugEntries = debugItems.length > 0 ? this._prepareDebugEntries(debugItems) : []

    const tableCount =
      (usageEntries.length > 0 ? 1 : 0) + (attemptEntries.length > 0 ? 1 : 0) + (debugEntries.length > 0 ? 1 : 0)
    const useChannelTx = typeof this.pool.connect === 'function' && (!this.synchronousCommit || tableCount > 1)

    let usageFlushed = 0
    let attemptsFlushed = 0
    let debugFlushed = 0

    if (useChannelTx && tableCount > 0) {
      const res = await this._executeChannelTx(usageEntries, attemptEntries, debugEntries)
      usageFlushed = res.usageFlushed
      attemptsFlushed = res.attemptsFlushed
      debugFlushed = res.debugFlushed
    } else {
      if (usageEntries.length > 0) {
        usageFlushed = await this._executeChunkedBatch(
          'usage_logs',
          USAGE_LOG_COLUMNS,
          USAGE_LOG_COLUMN_TYPES,
          usageEntries,
          USAGE_LOG_CONFLICT_SQL,
        )
      }
      if (attemptEntries.length > 0) {
        attemptsFlushed = await this._executeChunkedBatch(
          'request_attempts',
          REQUEST_ATTEMPT_COLUMNS,
          REQUEST_ATTEMPT_COLUMN_TYPES,
          attemptEntries,
          REQUEST_ATTEMPT_CONFLICT_SQL,
        )
      }
      if (debugEntries.length > 0) {
        debugFlushed = await this._executeChunkedBatch(
          'request_log_debug',
          REQUEST_DEBUG_COLUMNS,
          REQUEST_DEBUG_COLUMN_TYPES,
          debugEntries,
          REQUEST_DEBUG_CONFLICT_SQL,
        )
      }
    }

    this._stats.batches += 1
    this._stats.lastFlushMs = Math.round(Math.max(0, performance.now() - started) * 1000) / 1000
    this._stats.lastFlushAt = new Date().toISOString()

    if (usageFlushed > 0) {
      markDashboardUsageDirty()
    }
    if (usageFlushed + attemptsFlushed + debugFlushed > 0) {
      this._notifyFlushed({
        usageLogs: usageFlushed,
        attempts: attemptsFlushed,
        debugRecords: debugFlushed,
      })
    }
  }

  _prepareUsageEntries(items) {
    // Deduplicate identical non-null request_id within the same batch (keep first, matching DO NOTHING).
    const deduped = []
    const byReqId = new Map()
    for (const item of items) {
      const reqId = item.request_id != null && item.request_id !== '' ? String(item.request_id) : null
      if (reqId && byReqId.has(reqId)) {
        byReqId.get(reqId).count += 1
        continue
      }
      const entry = { row: usageLogToRow(item), count: 1, requestId: reqId }
      if (reqId) byReqId.set(reqId, entry)
      deduped.push(entry)
    }
    return deduped
  }

  _prepareAttemptEntries(items) {
    // Merge same (request_id, attempt_no) within the batch to avoid PG 21000
    // ("ON CONFLICT DO UPDATE command cannot affect row a second time") when
    // begin() and complete() land in the same micro-batch.
    const merged = []
    const byKey = new Map()
    for (const item of items) {
      const key = `${item.request_id ?? ''}\0${item.attempt_no ?? ''}`
      if (item.request_id && item.attempt_no != null && byKey.has(key)) {
        const existing = byKey.get(key)
        existing.norm = mergeAttemptRecords(existing.norm, item)
        existing.count += 1
        continue
      }
      const entry = { norm: item, count: 1, requestId: item.request_id ?? null }
      if (item.request_id && item.attempt_no != null) byKey.set(key, entry)
      merged.push(entry)
    }

    // Deterministic key order prevents ON CONFLICT DO UPDATE deadlocks across concurrent channels.
    merged.sort((a, b) => {
      const ra = String(a.norm.request_id ?? '')
      const rb = String(b.norm.request_id ?? '')
      if (ra !== rb) return ra < rb ? -1 : 1
      return (Number(a.norm.attempt_no) || 0) - (Number(b.norm.attempt_no) || 0)
    })

    return merged.map((e) => ({
      row: attemptToRow(e.norm),
      count: e.count,
      requestId: e.requestId,
    }))
  }

  _prepareDebugEntries(items) {
    // Deduplicate same request_id within batch (keep latest, matching ON CONFLICT DO UPDATE).
    const byReqId = new Map()
    for (const item of items) {
      const existing = byReqId.get(item.request_id)
      if (existing) {
        existing.item = item
        existing.count += 1
      } else {
        byReqId.set(item.request_id, { item, count: 1, requestId: item.request_id })
      }
    }
    return [...byReqId.values()]
      .sort((a, b) => (a.requestId < b.requestId ? -1 : a.requestId > b.requestId ? 1 : 0))
      .map((e) => ({
        row: [e.item.request_id, e.item.ts, e.item.record_json],
        count: e.count,
        requestId: e.requestId,
      }))
  }

  _maxRowsFor(columns) {
    return this.useUnnest ? this.maxRowsPerQuery : Math.max(1, Math.floor(this.maxParamsPerQuery / columns.length))
  }

  async _runChunksOnClient(
    client,
    table,
    columns,
    columnTypes,
    entries,
    conflictClause,
    { useSavepoint = false, savepointName = 'sp_batch' } = {},
  ) {
    const maxRows = this._maxRowsFor(columns)
    let flushed = 0

    for (let offset = 0; offset < entries.length; offset += maxRows) {
      const chunk = entries.slice(offset, offset + maxRows)
      const rows = chunk.map((e) => e.row)
      const { sql, params } = this._buildInsert(table, columns, columnTypes, rows, conflictClause)

      if (useSavepoint) {
        await client.query(`SAVEPOINT ${savepointName}`)
      }
      try {
        await client.query(sql, params)
        if (useSavepoint) {
          await client.query(`RELEASE SAVEPOINT ${savepointName}`)
        }
        flushed += chunk.reduce((sum, e) => sum + e.count, 0)
      } catch (batchErr) {
        this._stats.errors += 1
        this._stats.fallbacks += 1
        this._reportError(batchErr, { table, phase: 'batch', count: chunk.length })
        if (!useSavepoint) {
          return { flushed: 0, abortedAtOffset: offset }
        }
        await client.query(`ROLLBACK TO SAVEPOINT ${savepointName}`)
        await client.query(`RELEASE SAVEPOINT ${savepointName}`)

        const rowSp = `${savepointName}_row`
        for (const entry of chunk) {
          const single = this._buildInsert(table, columns, columnTypes, [entry.row], conflictClause)
          await client.query(`SAVEPOINT ${rowSp}`)
          try {
            await client.query(single.sql, single.params)
            await client.query(`RELEASE SAVEPOINT ${rowSp}`)
            flushed += entry.count
          } catch (rowErr) {
            await client.query(`ROLLBACK TO SAVEPOINT ${rowSp}`)
            await client.query(`RELEASE SAVEPOINT ${rowSp}`)
            this._stats.errors += 1
            this._stats.dropped += entry.count
            this._reportError(rowErr, { table, phase: 'fallback_row', requestId: entry.requestId })
          }
        }
      }
    }
    return { flushed, abortedAtOffset: -1 }
  }

  async _executeChannelTx(usageEntries, attemptEntries, debugEntries) {
    let usageFlushed = 0
    let attemptsFlushed = 0
    let debugFlushed = 0

    let client = null
    let inTx = false
    let txAborted = false
    let failedUsageOffset = -1
    let failedAttemptOffset = -1

    try {
      client = await this.pool.connect()
      await client.query('BEGIN')
      inTx = true
      if (!this.synchronousCommit) {
        await client.query('SET LOCAL synchronous_commit = off')
      }

      if (usageEntries.length > 0) {
        const res = await this._runChunksOnClient(
          client,
          'usage_logs',
          USAGE_LOG_COLUMNS,
          USAGE_LOG_COLUMN_TYPES,
          usageEntries,
          USAGE_LOG_CONFLICT_SQL,
          { useSavepoint: false },
        )
        if (res.abortedAtOffset >= 0) {
          txAborted = true
          failedUsageOffset = res.abortedAtOffset
          try {
            await client.query('ROLLBACK')
          } catch {}
          inTx = false
        } else {
          usageFlushed = res.flushed
        }
      }

      if (!txAborted && attemptEntries.length > 0) {
        const res = await this._runChunksOnClient(
          client,
          'request_attempts',
          REQUEST_ATTEMPT_COLUMNS,
          REQUEST_ATTEMPT_COLUMN_TYPES,
          attemptEntries,
          REQUEST_ATTEMPT_CONFLICT_SQL,
          { useSavepoint: usageEntries.length > 0, savepointName: 'sp_attempts' },
        )
        if (res.abortedAtOffset >= 0) {
          txAborted = true
          failedAttemptOffset = res.abortedAtOffset
          try {
            await client.query('ROLLBACK')
          } catch {}
          inTx = false
        } else {
          attemptsFlushed = res.flushed
        }
      }

      if (!txAborted && debugEntries.length > 0) {
        // Isolate debug writes inside a SAVEPOINT so debug errors never abort
        // or roll back `usage_logs` / `request_attempts` in the outer transaction.
        const res = await this._runChunksOnClient(
          client,
          'request_log_debug',
          REQUEST_DEBUG_COLUMNS,
          REQUEST_DEBUG_COLUMN_TYPES,
          debugEntries,
          REQUEST_DEBUG_CONFLICT_SQL,
          { useSavepoint: true, savepointName: 'sp_debug' },
        )
        debugFlushed = res.flushed
      }

      if (inTx) {
        await client.query('COMMIT')
        inTx = false
        this._stats.flushed += usageFlushed + attemptsFlushed + debugFlushed
      }
    } catch (txErr) {
      if (inTx && client) {
        try {
          await client.query('ROLLBACK')
        } catch {}
        inTx = false
      }
      usageFlushed = 0
      attemptsFlushed = 0
      debugFlushed = 0
      if (!txAborted) {
        txAborted = true
        if (usageEntries.length > 0) {
          this._stats.errors += 1
          this._stats.fallbacks += 1
          this._reportError(txErr, { table: 'usage_logs', phase: 'tx', count: usageEntries.length })
          failedUsageOffset = 0
        } else if (attemptEntries.length > 0) {
          this._stats.errors += 1
          this._stats.fallbacks += 1
          this._reportError(txErr, { table: 'request_attempts', phase: 'tx', count: attemptEntries.length })
          failedAttemptOffset = 0
        } else if (debugEntries.length > 0) {
          this._stats.errors += 1
          this._stats.fallbacks += 1
          this._reportError(txErr, { table: 'request_log_debug', phase: 'tx', count: debugEntries.length })
          debugFlushed = await this._executeRowsFallback(
            'request_log_debug',
            REQUEST_DEBUG_COLUMNS,
            REQUEST_DEBUG_COLUMN_TYPES,
            debugEntries,
            REQUEST_DEBUG_CONFLICT_SQL,
          )
        }
      }
    } finally {
      if (client && typeof client.release === 'function') client.release()
    }

    if (txAborted) {
      if (failedUsageOffset >= 0) {
        usageFlushed = await this._replayAfterTxAbort(
          'usage_logs',
          USAGE_LOG_COLUMNS,
          USAGE_LOG_COLUMN_TYPES,
          usageEntries,
          USAGE_LOG_CONFLICT_SQL,
          failedUsageOffset,
        )
        if (attemptEntries.length > 0) {
          attemptsFlushed = await this._executeChunkedBatch(
            'request_attempts',
            REQUEST_ATTEMPT_COLUMNS,
            REQUEST_ATTEMPT_COLUMN_TYPES,
            attemptEntries,
            REQUEST_ATTEMPT_CONFLICT_SQL,
          )
        }
        if (debugEntries.length > 0) {
          debugFlushed = await this._executeChunkedBatch(
            'request_log_debug',
            REQUEST_DEBUG_COLUMNS,
            REQUEST_DEBUG_COLUMN_TYPES,
            debugEntries,
            REQUEST_DEBUG_CONFLICT_SQL,
          )
        }
      } else if (failedAttemptOffset >= 0) {
        attemptsFlushed = await this._replayAfterTxAbort(
          'request_attempts',
          REQUEST_ATTEMPT_COLUMNS,
          REQUEST_ATTEMPT_COLUMN_TYPES,
          attemptEntries,
          REQUEST_ATTEMPT_CONFLICT_SQL,
          failedAttemptOffset,
        )
        if (debugEntries.length > 0) {
          debugFlushed = await this._executeChunkedBatch(
            'request_log_debug',
            REQUEST_DEBUG_COLUMNS,
            REQUEST_DEBUG_COLUMN_TYPES,
            debugEntries,
            REQUEST_DEBUG_CONFLICT_SQL,
          )
        }
      }
    }

    return { usageFlushed, attemptsFlushed, debugFlushed }
  }

  async _replayAfterTxAbort(table, columns, columnTypes, entries, conflictClause, failedOffset) {
    const maxRows = this._maxRowsFor(columns)
    let totalFlushed = 0
    if (failedOffset > 0) {
      totalFlushed += await this._executeChunkedBatch(
        table,
        columns,
        columnTypes,
        entries.slice(0, failedOffset),
        conflictClause,
      )
    }
    const failedChunk = entries.slice(failedOffset, failedOffset + maxRows)
    totalFlushed += await this._executeRowsFallback(table, columns, columnTypes, failedChunk, conflictClause)
    if (failedOffset + maxRows < entries.length) {
      totalFlushed += await this._executeChunkedBatch(
        table,
        columns,
        columnTypes,
        entries.slice(failedOffset + maxRows),
        conflictClause,
      )
    }
    return totalFlushed
  }

  async _executeRowsFallback(table, columns, columnTypes, chunk, conflictClause) {
    let totalFlushed = 0
    for (const entry of chunk) {
      const single = this._buildInsert(table, columns, columnTypes, [entry.row], conflictClause)
      try {
        await this._queryWithSyncCommit(single.sql, single.params)
        this._stats.flushed += entry.count
        totalFlushed += entry.count
      } catch (rowErr) {
        this._stats.errors += 1
        this._stats.dropped += entry.count
        this._reportError(rowErr, { table, phase: 'fallback_row', requestId: entry.requestId })
      }
    }
    return totalFlushed
  }

  async _executeChunkedBatch(table, columns, columnTypes, entries, conflictClause) {
    const maxRows = this._maxRowsFor(columns)
    let totalFlushed = 0

    for (let offset = 0; offset < entries.length; offset += maxRows) {
      const chunk = entries.slice(offset, offset + maxRows)
      const rows = chunk.map((e) => e.row)
      const { sql, params } = this._buildInsert(table, columns, columnTypes, rows, conflictClause)

      try {
        await this._queryWithSyncCommit(sql, params)
        const chunkCount = chunk.reduce((sum, e) => sum + e.count, 0)
        this._stats.flushed += chunkCount
        totalFlushed += chunkCount
      } catch (batchErr) {
        this._stats.errors += 1
        this._stats.fallbacks += 1
        this._reportError(batchErr, { table, phase: 'batch', count: chunk.length })
        totalFlushed += await this._executeRowsFallback(table, columns, columnTypes, chunk, conflictClause)
      }
    }

    return totalFlushed
  }

  /**
   * Drain barrier: flush all currently queued items and wait for all active
   * concurrent writer channels until completely drained.
   */
  async flush() {
    this._clearTimer()
    for (;;) {
      if (this.pending() > 0 && !this._closed) {
        this._dispatchFlushChannels()
      }
      if (this._activeChannels.size > 0) {
        await Promise.allSettled([...this._activeChannels])
        continue
      }
      if (this.pending() === 0 || this._closed) {
        return this.stats()
      }
    }
  }

  /**
   * Graceful shutdown barrier: stop scheduling new periodic flushes, drain all
   * pending items, active concurrent channels, and in-flight overflow writes,
   * then mark the writer closed.
   */
  async close() {
    if (this._closed) return this.stats()
    this._closing = true
    this._clearTimer()
    try {
      await this.flush()
    } finally {
      this._closed = true
      this._closing = false
      this._clearTimer()
    }
    return this.stats()
  }
}

export function createPgLogWriter(pool, opts = {}) {
  return new PgLogWriter(pool, opts)
}

// ---------------------------------------------------------------------------
// Module-level singleton lifecycle helpers (for database.mjs / server.mjs)
// ---------------------------------------------------------------------------

let _singletonWriter = null

export function getPgLogWriter() {
  return _singletonWriter
}

export function setPgLogWriter(writer) {
  _singletonWriter = writer || null
  return _singletonWriter
}

export function startPgLogWriter(pool, opts = {}) {
  if (!pool) return null
  _singletonWriter = new PgLogWriter(pool, opts)
  return _singletonWriter
}

export async function flushPgLogWriter() {
  if (!_singletonWriter) return null
  return _singletonWriter.flush()
}

export async function stopPgLogWriter() {
  const writer = _singletonWriter
  _singletonWriter = null
  if (!writer) return null
  return writer.close()
}

// ---------------------------------------------------------------------------
// Async ctid-batched retention cleanup (100% parity with UsageLogsRepo.cleanup)
// ---------------------------------------------------------------------------

function resolveCleanupOptions(opts) {
  const raw = typeof opts === 'number' ? { retainDays: opts } : opts || {}
  const retainDays = Math.max(1, Number(raw.retainDays) || 7)
  let debugDays = Math.max(1, Number(raw.debugRetainDays) || 3)
  if (debugDays > retainDays) debugDays = retainDays
  const nowMs = Number.isFinite(Number(raw.now)) ? Number(raw.now) : Date.now()
  return {
    nowIso: new Date(nowMs).toISOString(),
    usageCutoff: raw.usageCutoff || new Date(nowMs - retainDays * 86400_000).toISOString(),
    debugCutoff: raw.debugCutoff || new Date(nowMs - debugDays * 86400_000).toISOString(),
    maxBytes: Math.max(0, Number(raw.maxBytes) || 0),
    batchSize: clampPositiveInt(raw.batchSize, DEFAULT_CLEANUP_BATCH_SIZE, 1, 50_000),
    maxBatches: clampPositiveInt(raw.maxBatches, DEFAULT_CLEANUP_MAX_BATCHES, 1, 10_000),
    advisoryLock: raw.advisoryLock !== false,
  }
}

const CTID_ARCHIVE_AND_DELETE_USAGE_SQL = `
WITH doomed AS (
  SELECT ctid
  FROM usage_logs
  WHERE created_at < $1
  LIMIT $2
),
deleted AS (
  DELETE FROM usage_logs
  WHERE ctid IN (SELECT ctid FROM doomed)
  RETURNING
    usage_account_id,
    final_account_id,
    account_id,
    vm_id,
    total_cost,
    input_tokens,
    output_tokens,
    cache_read_tokens,
    cache_creation_tokens
),
archived AS (
  INSERT INTO account_lifetime_usage_archive (account_id, total_cost, total_tokens)
  SELECT
    ${PG_LIFETIME_ACCOUNT_SQL} AS acc_id,
    COALESCE(SUM(total_cost), 0)::double precision AS total_cost,
    COALESCE(SUM(${PG_TOTAL_TOKENS_SQL}), 0)::bigint AS total_tokens
  FROM deleted
  WHERE (${PG_LIFETIME_ACCOUNT_SQL}) IS NOT NULL
  GROUP BY 1
  ON CONFLICT (account_id) DO UPDATE SET
    total_cost = account_lifetime_usage_archive.total_cost + EXCLUDED.total_cost,
    total_tokens = account_lifetime_usage_archive.total_tokens + EXCLUDED.total_tokens
  RETURNING 1
)
SELECT
  (SELECT COUNT(*)::bigint FROM deleted) AS deleted_count,
  (SELECT COUNT(*)::bigint FROM archived) AS archived_accounts
`

const CTID_DELETE_OLD_DEBUG_SQL = `
WITH doomed AS (
  DELETE FROM request_log_debug
  WHERE ctid IN (
    SELECT ctid FROM request_log_debug WHERE ts < $1 LIMIT $2
  )
  RETURNING request_id, record_json
),
active_ids AS (
  SELECT source_request_id AS request_id FROM refusal_guards
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
  UNION
  SELECT source_request_id AS request_id FROM refusal_device_blocks
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
  UNION
  SELECT source_request_id AS request_id FROM refusal_session_blocks
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
),
archived AS (
  INSERT INTO refusal_evidence_logs (request_id, debug_json, created_at, updated_at)
  SELECT d.request_id, d.record_json, $3, $3
  FROM doomed d
  JOIN active_ids a ON a.request_id = d.request_id
  ON CONFLICT (request_id) DO UPDATE SET
    debug_json = COALESCE(EXCLUDED.debug_json, refusal_evidence_logs.debug_json),
    updated_at = EXCLUDED.updated_at
  RETURNING 1
)
SELECT (SELECT COUNT(*)::bigint FROM doomed) AS deleted_count
`

const DEBUG_SIZE_CUTOFF_SQL = `
SELECT ts AS cutoff_ts, request_id AS cutoff_request_id
FROM (
  SELECT
    ts,
    request_id,
    SUM(OCTET_LENGTH(record_json)) OVER (
      ORDER BY ts DESC, request_id DESC
      ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW
    ) AS cum_bytes
  FROM request_log_debug
) ranked
WHERE cum_bytes > $1
ORDER BY ts DESC, request_id DESC
LIMIT 1
`

const CTID_DELETE_DEBUG_UP_TO_CUTOFF_SQL = `
WITH doomed AS (
  DELETE FROM request_log_debug
  WHERE ctid IN (
    SELECT ctid
    FROM request_log_debug
    WHERE ts < $1 OR (ts = $1 AND request_id <= $2)
    LIMIT $3
  )
  RETURNING request_id, record_json
),
active_ids AS (
  SELECT source_request_id AS request_id FROM refusal_guards
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
  UNION
  SELECT source_request_id AS request_id FROM refusal_device_blocks
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
  UNION
  SELECT source_request_id AS request_id FROM refusal_session_blocks
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
),
archived AS (
  INSERT INTO refusal_evidence_logs (request_id, debug_json, created_at, updated_at)
  SELECT d.request_id, d.record_json, $4, $4
  FROM doomed d
  JOIN active_ids a ON a.request_id = d.request_id
  ON CONFLICT (request_id) DO UPDATE SET
    debug_json = COALESCE(EXCLUDED.debug_json, refusal_evidence_logs.debug_json),
    updated_at = EXCLUDED.updated_at
  RETURNING 1
)
SELECT (SELECT COUNT(*)::bigint FROM doomed) AS deleted_count
`

const CTID_DELETE_OLD_ATTEMPTS_SQL = `
DELETE FROM request_attempts
WHERE ctid IN (
  SELECT ctid FROM request_attempts WHERE started_at < $1 LIMIT $2
)
`

/**
 * Async batched PostgreSQL retention cleanup for `usage_logs`, `request_log_debug`,
 * and `request_attempts`.
 *
 * Behaviorally equivalent to `UsageLogsRepo.cleanup()`, without blocking the Node.js
 * event loop or holding a long table-wide delete transaction:
 * 1. Deletes expired `usage_logs` in `ctid` batches (`LIMIT 5000`), atomically
 *    archiving each deleted batch into `account_lifetime_usage_archive`.
 * 2. Monotonically advances `settings.usage_logs_pruned_through` when rows were pruned.
 * 3. Deletes expired `request_log_debug` in `ctid` batches (`LIMIT 5000`).
 * 4. Trims oldest `request_log_debug` rows exceeding `maxBytes` via a single window scan
 *    (`SUM(OCTET_LENGTH(record_json)) OVER (ORDER BY ts DESC)`) + `ctid`-batched deletes.
 * 5. Deletes expired `request_attempts` in `ctid` batches (`WHERE started_at < $1 LIMIT $2`).
 */
export async function runRetentionCleanupAsync(pool, opts = {}) {
  const empty = {
    skipped: false,
    usage_logs: 0,
    request_log_debug: 0,
    request_attempts: 0,
    debug_by_age: 0,
    debug_by_size: 0,
    usage_batches: 0,
    debug_batches: 0,
    attempts_batches: 0,
    refusal_evidence_archived: 0,
    refusal_evidence_pruned: 0,
  }
  if (!pool || typeof pool.query !== 'function') {
    return { ...empty, skipped: true, reason: 'no_pool' }
  }

  const cfg = resolveCleanupOptions(opts)
  const useClient = cfg.advisoryLock && typeof pool.connect === 'function'
  const runner = useClient ? await pool.connect() : pool
  let locked = false

  try {
    if (useClient) {
      const lockRes = await runner.query('SELECT pg_try_advisory_lock(hashtext($1)) AS locked', [RETENTION_LOCK_KEY])
      locked = Boolean(lockRes.rows?.[0]?.locked)
      if (!locked) {
        return { ...empty, skipped: true, reason: 'lock_busy' }
      }
    }

    // 0. Snapshot logs still referenced by active ban/refusal records before pruning.
    const refusalEvidenceArchived = await archiveReferencedRefusalEvidencePgAsync(runner, {
      nowIso: cfg.nowIso,
    })

    // 0b. Read dashboard aggregation watermark (including v2 rollup watermark) before pruning
    //     `usage_logs` so unaggregated明细 rows are never permanently deleted.
    let wmRow = null
    try {
      const wmRes = await runner.query(PG_AGGREGATION_WATERMARK_SQL, [V2_WATERMARK_KEY])
      wmRow = wmRes.rows?.[0] || null
    } catch (err) {
      if (err?.code !== '42P01' && err?.code !== '42703') throw err
    }
    const cutoffGuard = resolveRetentionUsageCutoff(cfg.usageCutoff, {
      lastAggregatedAt: wmRow?.last_aggregated_at ?? null,
      v2Watermark: wmRow?.v2_watermark ?? null,
    })
    const effectiveUsageCutoff = cutoffGuard.ok ? cutoffGuard.cutoff : null
    if (!cutoffGuard.ok) {
      console.warn(`[request-log] skipping usage_logs retention prune: ${cutoffGuard.reason}`)
    } else if (cutoffGuard.clamped) {
      console.warn(
        `[request-log] clamped usage_logs retention cutoff from ${cfg.usageCutoff} to aggregation watermark ${effectiveUsageCutoff}`,
      )
    }

    // 1. Archive & delete expired usage_logs in ctid-bounded atomic batches.
    let usageDeleted = 0
    let usageBatches = 0
    if (effectiveUsageCutoff) {
      for (let i = 0; i < cfg.maxBatches; i += 1) {
        const res = await runner.query(CTID_ARCHIVE_AND_DELETE_USAGE_SQL, [effectiveUsageCutoff, cfg.batchSize])
        const n = Number(res.rows?.[0]?.deleted_count ?? res.rowCount ?? 0)
        if (n <= 0) break
        usageDeleted += n
        usageBatches += 1
        if (n < cfg.batchSize) break
      }
    }

    // 2. Monotonically advance `settings.usage_logs_pruned_through` when rows were pruned.
    if (usageDeleted > 0 && effectiveUsageCutoff) {
      const prevRes = await runner.query('SELECT value FROM settings WHERE key = $1', [PRUNED_THROUGH_KEY])
      let prev = null
      const rawPrev = prevRes.rows?.[0]?.value
      if (rawPrev != null) {
        try {
          prev = JSON.parse(rawPrev)
        } catch {
          prev = null
        }
      }
      if (!prev || prev < effectiveUsageCutoff) {
        await runner.query(
          `INSERT INTO settings (key, value, updated_at) VALUES ($1, $2, $3)
           ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at`,
          [PRUNED_THROUGH_KEY, JSON.stringify(effectiveUsageCutoff), new Date().toISOString()],
        )
      }
    }

    // 3. Delete expired request_log_debug rows in ctid-bounded batches.
    let debugByAge = 0
    let debugBatches = 0
    for (let i = 0; i < cfg.maxBatches; i += 1) {
      const res = await runner.query(CTID_DELETE_OLD_DEBUG_SQL, [cfg.debugCutoff, cfg.batchSize, cfg.nowIso])
      const n = Number(res.rows?.[0]?.deleted_count ?? res.rowCount ?? 0)
      if (n <= 0) break
      debugByAge += n
      debugBatches += 1
      if (n < cfg.batchSize) break
    }

    // 4. Trim oldest request_log_debug rows exceeding maxBytes via single window cutoff + ctid batches.
    let debugBySize = 0
    if (cfg.maxBytes > 0) {
      const cutoffRes = await runner.query(DEBUG_SIZE_CUTOFF_SQL, [cfg.maxBytes])
      const cutoffRow = cutoffRes.rows?.[0] || null
      const cutoffTs = cutoffRow?.cutoff_ts ?? null
      const cutoffReqId = cutoffRow?.cutoff_request_id ?? null
      if (cutoffTs != null && cutoffTs !== '' && cutoffReqId != null && cutoffReqId !== '') {
        for (let i = 0; i < cfg.maxBatches; i += 1) {
          const delRes = await runner.query(CTID_DELETE_DEBUG_UP_TO_CUTOFF_SQL, [
            cutoffTs,
            cutoffReqId,
            cfg.batchSize,
            cfg.nowIso,
          ])
          const n = Number(delRes.rows?.[0]?.deleted_count ?? delRes.rowCount ?? 0)
          if (n <= 0) break
          debugBySize += n
          debugBatches += 1
          if (n < cfg.batchSize) break
        }
      }
    }

    // 5. Delete expired request_attempts rows in ctid-bounded batches (aligned with effectiveUsageCutoff).
    let attemptsDeleted = 0
    let attemptsBatches = 0
    if (effectiveUsageCutoff) {
      for (let i = 0; i < cfg.maxBatches; i += 1) {
        const res = await runner.query(CTID_DELETE_OLD_ATTEMPTS_SQL, [effectiveUsageCutoff, cfg.batchSize])
        const n = Number(res.rowCount ?? 0)
        if (n <= 0) break
        attemptsDeleted += n
        attemptsBatches += 1
        if (n < cfg.batchSize) break
      }
    }

    // 6. Garbage-collect orphaned refusal evidence snapshots.
    const refusalEvidencePruned = await pruneOrphanedRefusalEvidencePgAsync(runner, { nowIso: cfg.nowIso })

    return {
      skipped: false,
      usage_logs: usageDeleted,
      request_log_debug: debugByAge + debugBySize,
      request_attempts: attemptsDeleted,
      debug_by_age: debugByAge,
      debug_by_size: debugBySize,
      usage_batches: usageBatches,
      debug_batches: debugBatches,
      attempts_batches: attemptsBatches,
      refusal_evidence_archived: refusalEvidenceArchived,
      refusal_evidence_pruned: refusalEvidencePruned,
      usage_prune_skipped: !cutoffGuard.ok,
      usage_prune_skip_reason: cutoffGuard.ok ? null : cutoffGuard.reason,
      effective_usage_cutoff: effectiveUsageCutoff,
      usage_cutoff_clamped: cutoffGuard.clamped,
    }
  } finally {
    if (useClient) {
      if (locked) {
        try {
          await runner.query('SELECT pg_advisory_unlock(hashtext($1))', [RETENTION_LOCK_KEY])
        } catch {}
      }
      runner.release()
    }
  }
}
