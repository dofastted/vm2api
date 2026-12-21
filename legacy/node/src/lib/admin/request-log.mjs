/**
 * Database-backed request logs (PostgreSQL / SQLite) for access, usage, and billing.
 *
 * Modes:
 *   off    — no writes
 *   normal — summary row (tokens, status, duration, key/vm ids; no bodies)
 *   debug  — normal + full redacted request record (headers/body/hop_meta)
 *
 * Storage: `request_logs` (summaries) + `request_log_debug` (full records).
 * Optional JSONL mirror for external log shippers: KIN_REQUEST_LOG_JSONL=1
 * (writes the previous data/request-logs/YYYY-MM-DD.jsonl format alongside).
 *
 * Env: KIN_REQUEST_LOG_MODE=off|normal|debug (default normal)
 * Per-request override: X-Kin-Debug: 1 or X-Kin-Log: debug|normal|off
 */

import fs from 'node:fs'
import path from 'node:path'
import crypto from 'node:crypto'
import { redactSecrets } from '../core/security.mjs'
import { sanitizeErrorDetailsForLog, sanitizeErrorToken } from '../core/errors.mjs'
import { DB_INSTANCE_ID, getDb, getPgPool, isDbOpen, resolveStoreDb, withSavepoint } from '../db/database.mjs'
import { usagePoolEnabled, usageRead } from '../db/sqlite-pool.mjs'
import { enqueueWrite, writeBehindArmed } from '../db/write-behind.mjs'
import { readDashboardRollupStateAsync } from '../db/pg/dashboard-aggregator.mjs'
import { getPgLogWriter, runRetentionCleanupAsync } from '../db/pg/pg-log-writer.mjs'
import { getCacheRuntime } from '../cache/index.mjs'
import { UsageLogsRepo } from '../db/repos/usage-logs-repo.mjs'
import { enrichExportRows } from '../db/repos/usage-logs-view.mjs'
import { listSlotIdentitiesByIdsPgAsync } from '../db/repos/slot-identities-repo.mjs'
import {
  ERROR_PRED,
  ownerPredPg,
  PROMPT_TOKENS_SQL,
  SLA_ERROR_PRED,
  SLA_SUCCESS_PRED,
  TOTAL_TOKENS_SQL,
} from '../db/repos/usage-log-preds.mjs'
import { cacheHitStats } from './cache-metrics.mjs'
import { classifyRequestError, collectErrors, ingressAuthSql, resolveMutedErrorClasses } from './error-class.mjs'
import { advisorUsageFromIterations, costColumnsFromUsage, normalizeUsage } from './pricing.mjs'
import { disjointOpenaiUsage } from '../protocol/openai-usage.mjs'
import { REASONING_EFFORTS, isStickySelectionReason, modelMismatch, sessionIdForLog } from '../protocol/log-fields.mjs'

/** Persist the token a client actually sent — only for failed ingress auth. */
export function presentedApiKeyForLog(token) {
  const t = String(token || '').trim()
  if (!t || t.startsWith('kin-panel-')) return ''
  return t.slice(0, 240)
}

const MODES = new Set(['off', 'normal', 'debug'])

export const LOGGING_RETAIN_DAYS_MIN = 1
export const LOGGING_RETAIN_DAYS_MAX = 90
export const LOGGING_MAX_MB_MIN = 0
export const LOGGING_MAX_MB_MAX = 102400

const DEFAULT_RETAIN_DAYS = 7
const DEFAULT_DEBUG_RETAIN_DAYS = 3
const DEFAULT_MAX_MB = 2048
const DEFAULT_JSONL_MAX_PENDING = 10_000
const JSONL_BATCH_LINES = 256
const CLEANUP_INTERVAL_MS = 10 * 60 * 1000
const PG_TOTAL_ROWS_CACHE_TTL_MS = 30_000
const SQLITE_TOTAL_ROWS_CACHE_TTL_MS = 5_000
const INFLIGHT_COUNT_CACHE_TTL_MS = 2_000
const MAX_LIVE_HEARTBEAT_MS = 24 * 60 * 60 * 1000
const TOTALS_SWR_FRESH_TTL_MS = 15_000
const TOTALS_SWR_HARD_TTL_MS = 60_000
const ROLLUP_HOUR_MS = 3_600_000
const ROLLUP_DAY_MS = 86_400_000
const WINDOW_STATS_SWR_FRESH_TTL_MS = 5_000
const WINDOW_STATS_SWR_HARD_TTL_MS = 15_000
const WINDOW_STATS_BUCKET_MS = 10_000
const SUMMARIZE_MAX_ROLES = 256
const SUMMARIZE_TOOLS_MAX_NODES = 4096
const SUMMARIZE_TOOLS_EXACT_BYTES_MAX_NODES = 256
const SUMMARIZE_TOOLS_EXACT_BYTES_MAX_TOP = 128
const PG_PROMPT_TOKENS_SQL = PROMPT_TOKENS_SQL.replaceAll('IFNULL(', 'COALESCE(')
const PG_TOTAL_TOKENS_SQL = TOTAL_TOKENS_SQL.replaceAll('IFNULL(', 'COALESCE(')
const PG_INGRESS_AUTH_SQL = ingressAuthSql().replaceAll('IFNULL(', 'COALESCE(')
const CLEANUP_INVALIDATE_NAMESPACES = [
  'stats',
  'overview',
  'panel',
  'panel-totals',
  'ops-window',
  'filter-options',
  'active-sessions',
]

function loggingValidationError(message) {
  const error = new TypeError(message)
  error.code = 'invalid_logging_config'
  return error
}

function parseStrictBoundedInt(raw, min, max, field) {
  if (typeof raw !== 'number' || !Number.isInteger(raw) || raw < min || raw > max) {
    throw loggingValidationError(`${field} 必须是 ${min}–${max} 的整数`)
  }
  return raw
}

/** PUT /api/panel/routing strict check for logging retention and debug payload bounds. */
export function validateLoggingRoutingPatch(body = {}, currentLogging = {}) {
  if (!body || typeof body !== 'object' || Array.isArray(body)) return
  if (!Object.prototype.hasOwnProperty.call(body, 'logging')) return
  const logging = body.logging
  if (!logging || typeof logging !== 'object' || Array.isArray(logging)) {
    throw loggingValidationError('logging 必须是对象')
  }
  if (Object.prototype.hasOwnProperty.call(logging, 'mode')) {
    if (typeof logging.mode !== 'string' || !MODES.has(logging.mode.trim().toLowerCase())) {
      throw loggingValidationError('logging.mode 必须是 off / normal / debug')
    }
  }
  const hasRetain = Object.prototype.hasOwnProperty.call(logging, 'retain_days')
  const hasDebugRetain = Object.prototype.hasOwnProperty.call(logging, 'debug_retain_days')
  const current = normalizeLoggingConfig(currentLogging || {})
  const retainDays = hasRetain
    ? parseStrictBoundedInt(
        logging.retain_days,
        LOGGING_RETAIN_DAYS_MIN,
        LOGGING_RETAIN_DAYS_MAX,
        'logging.retain_days',
      )
    : current.retain_days
  const debugRetainDays = hasDebugRetain
    ? parseStrictBoundedInt(
        logging.debug_retain_days,
        LOGGING_RETAIN_DAYS_MIN,
        LOGGING_RETAIN_DAYS_MAX,
        'logging.debug_retain_days',
      )
    : current.debug_retain_days
  if ((hasRetain || hasDebugRetain) && debugRetainDays > retainDays) {
    throw loggingValidationError('logging.debug_retain_days 不能大于 logging.retain_days')
  }
  if (Object.prototype.hasOwnProperty.call(logging, 'max_mb')) {
    parseStrictBoundedInt(logging.max_mb, LOGGING_MAX_MB_MIN, LOGGING_MAX_MB_MAX, 'logging.max_mb')
  }
}

function clampInt(value, min, max, fallback) {
  if (value == null || value === '') return fallback
  const n = Number(value)
  if (!Number.isFinite(n)) return fallback
  return Math.min(max, Math.max(min, Math.trunc(n)))
}

/** Keep summary retain_days, a shorter debug window, and a hard size cap. */
export function normalizeLoggingConfig(raw = {}) {
  const modeRaw = String(raw.mode || 'normal')
    .trim()
    .toLowerCase()
  const mode = MODES.has(modeRaw) ? modeRaw : 'normal'
  const retainDays = clampInt(raw.retain_days ?? raw.retainDays, 1, 90, DEFAULT_RETAIN_DAYS)
  let debugRetainDays = clampInt(
    raw.debug_retain_days ?? raw.debugRetainDays,
    1,
    90,
    Math.min(DEFAULT_DEBUG_RETAIN_DAYS, retainDays),
  )
  if (debugRetainDays > retainDays) debugRetainDays = retainDays
  return {
    ...raw,
    mode,
    retain_days: retainDays,
    debug_retain_days: debugRetainDays,
    max_mb: clampInt(raw.max_mb ?? raw.maxMb, 0, 102400, DEFAULT_MAX_MB),
  }
}

function dayKey(d = new Date()) {
  return d.toISOString().slice(0, 10)
}

function safeIp(req) {
  const xf = String(req.headers?.['x-forwarded-for'] || '')
    .split(',')[0]
    .trim()
  const raw = xf || req.socket?.remoteAddress || ''
  return String(raw).slice(0, 45)
}

function estimateToolJsonBytes(value, depth = 0) {
  if (value == null || depth > 5) return 4
  if (typeof value === 'string') return value.length + 2
  if (typeof value === 'number' || typeof value === 'boolean') return 6
  if (Array.isArray(value)) {
    let n = 2
    const limit = Math.min(value.length, 64)
    for (let i = 0; i < limit; i += 1) n += estimateToolJsonBytes(value[i], depth + 1) + 1
    if (value.length > limit) n = Math.round((n / limit) * value.length)
    return n
  }
  if (typeof value === 'object') {
    let n = 2
    let keys = 0
    for (const k in value) {
      if (!Object.hasOwn(value, k)) continue
      keys += 1
      if (keys > 32) break
      n += k.length + 4 + estimateToolJsonBytes(value[k], depth + 1)
    }
    return n
  }
  return 0
}

/**
 * Catalog size as the model sees it. `tools.length` alone cannot tell four
 * top-level entries from the ~1400 callable functions a namespaced plugin
 * catalog expands to, which is the shape that reaches an output-token limit
 * (#1310). Also records whether the caller already asked for deferred loading,
 * so a request that handles its own catalog is distinguishable from one that
 * does not.
 */
function summarizeTools(tools) {
  const empty = { count: 0, functions: 0, bytes: 0, deferred: 0, search: false }
  if (!Array.isArray(tools) || !tools.length) return empty
  let functions = 0
  let deferred = 0
  let search = false
  let visited = 0
  const visit = (tool) => {
    if (!tool || typeof tool !== 'object' || visited >= SUMMARIZE_TOOLS_MAX_NODES) return
    visited += 1
    const type = typeof tool.type === 'string' ? tool.type.trim() : ''
    if (type.startsWith('tool_search')) search = true
    if (tool.defer_loading === true || tool.custom?.defer_loading === true) deferred += 1
    const members = Array.isArray(tool.tools) ? tool.tools : null
    if (members) {
      // A namespace is a container; only its members are callable.
      for (let i = 0; i < members.length && visited < SUMMARIZE_TOOLS_MAX_NODES; i += 1) {
        visit(members[i])
      }
      return
    }
    const geminiDecls = Array.isArray(tool.functionDeclarations)
      ? tool.functionDeclarations
      : Array.isArray(tool.function_declarations)
        ? tool.function_declarations
        : null
    if (geminiDecls) {
      functions += geminiDecls.length
      return
    }
    if (type === 'function' || type === 'custom' || (!type && typeof tool.name === 'string')) functions += 1
  }
  for (let i = 0; i < tools.length && visited < SUMMARIZE_TOOLS_MAX_NODES; i += 1) {
    visit(tools[i])
  }
  let bytes = 0
  if (tools.length <= SUMMARIZE_TOOLS_EXACT_BYTES_MAX_TOP && visited <= SUMMARIZE_TOOLS_EXACT_BYTES_MAX_NODES) {
    try {
      bytes = Buffer.byteLength(JSON.stringify(tools))
    } catch {
      // An unserializable catalog still reports its counts.
    }
  } else {
    // Bounded byte estimate for massive tool catalogs so main-thread JSON.stringify never stalls.
    bytes = estimateToolJsonBytes(tools)
  }
  return { count: tools.length, functions, bytes, deferred, search }
}

function systemInstructionLen(value) {
  if (typeof value === 'string') return value.length
  if (Array.isArray(value)) {
    let n = 0
    for (let i = 0; i < value.length; i += 1) {
      const b = value[i]
      n += typeof b === 'string' ? b.length : (b?.text || '').length
    }
    return n
  }
  if (value && typeof value === 'object' && Array.isArray(value.parts)) {
    let n = 0
    for (let i = 0; i < value.parts.length; i += 1) {
      const p = value.parts[i]
      if (typeof p?.text === 'string') n += p.text.length
    }
    return n
  }
  return 0
}

function summarizeRolesBounded(messages) {
  if (!Array.isArray(messages) || !messages.length) return []
  const roles = []
  if (messages.length <= SUMMARIZE_MAX_ROLES) {
    for (let i = 0; i < messages.length; i += 1) {
      const r = messages[i]?.role
      if (r) roles.push(r)
    }
    return roles
  }
  const half = SUMMARIZE_MAX_ROLES >> 1
  for (let i = 0; i < half; i += 1) {
    const r = messages[i]?.role
    if (r) roles.push(r)
  }
  for (let i = messages.length - half; i < messages.length; i += 1) {
    const r = messages[i]?.role
    if (r) roles.push(r)
  }
  return roles
}

function summarizeBody(body) {
  if (!body || typeof body !== 'object') return { empty: true }
  const messages = Array.isArray(body.messages) ? body.messages : Array.isArray(body.contents) ? body.contents : null
  const roles = summarizeRolesBounded(messages)
  const toolStats = summarizeTools(body.tools)
  const gc = body.generationConfig ?? body.generation_config
  const systemLen =
    systemInstructionLen(body.system) ||
    systemInstructionLen(body.systemInstruction ?? body.system_instruction) ||
    systemInstructionLen(body.instructions)
  const hasThinking =
    body.thinking != null ||
    body.reasoning != null ||
    body.reasoning_effort != null ||
    gc?.thinkingConfig != null ||
    gc?.thinking_config != null
  return {
    model: body.model || null,
    stream: !!body.stream,
    max_tokens:
      body.max_tokens ??
      body.max_output_tokens ??
      body.max_completion_tokens ??
      gc?.maxOutputTokens ??
      gc?.max_output_tokens ??
      null,
    messages_count: messages
      ? messages.length
      : Array.isArray(body.input)
        ? body.input.length
        : body.input != null
          ? 1
          : 0,
    roles,
    tools_count: Array.isArray(body.tools) ? body.tools.length : 0,
    tool_functions_count: toolStats.functions,
    tools_bytes: toolStats.bytes,
    tools_deferred_count: toolStats.deferred,
    tools_search_declared: toolStats.search,
    has_thinking: hasThinking,
    system_len: systemLen,
    top_level_keys: Object.keys(body).sort(),
  }
}

/**
 * Cache-creation TTL breakdown.
 * Prefer usage.cache_creation.ephemeral_5m/1h; cache_creation_input_tokens beyond
 * that split (absent, or stale after message_delta) bills 1h only on an explicit cache_ttl === '1h',
 * else 5m. DEFAULT_CACHE_TTL is not a billing fallback.
 */
function cacheCreationBreakdown(usage) {
  if (!usage || typeof usage !== 'object') {
    return { cache_creation_5m_tokens: null, cache_creation_1h_tokens: null }
  }
  const nested = usage.cache_creation
  let five = Number(nested?.ephemeral_5m_input_tokens) || 0
  let hour = Number(nested?.ephemeral_1h_input_tokens) || 0
  const total = Number(usage.cache_creation_input_tokens ?? usage.cache_creation_tokens) || 0
  const unsplit = total - five - hour
  if (unsplit > 0) {
    if (usage.cache_ttl === '1h') hour += unsplit
    else five += unsplit
  }
  if (five === 0 && hour === 0) {
    return { cache_creation_5m_tokens: null, cache_creation_1h_tokens: null }
  }
  return { cache_creation_5m_tokens: five, cache_creation_1h_tokens: hour }
}

function imageTokenCount(v) {
  return Number.isSafeInteger(v) && v > 0 ? v : 0
}

function webSearchRequestsOf(usage) {
  const n = Number(usage?.server_tool_use?.web_search_requests ?? usage?.web_search_requests)
  return Number.isFinite(n) && n > 0 ? Math.trunc(n) : 0
}

const PRICED_COLUMN_KEYS = [
  'input_cost',
  'output_cost',
  'cache_read_cost',
  'cache_creation_cost',
  'web_search_cost',
  'image_cost',
  'advisor_cost',
  'total_cost',
  'pricing_model',
  'price_source',
  'price_version',
  'service_tier',
  'speed',
  'long_context',
]

/** Image generation usage on this row; an Images endpoint row (`openai.images`) bills it alone. */
function imageForLog(extra) {
  const only = extra.protocol === 'openai.images' && (Boolean(extra.image_usage) || extra.via !== 'gemini-images')
  if (!extra.image_usage && !only) return null
  return { usage: extra.image_usage || null, model: extra.image_model || null, only }
}

export function costColumnsForLog(usage, model, extra = {}) {
  if (extra.pricing_model != null) {
    const out = {}
    for (const key of PRICED_COLUMN_KEYS) out[key] = extra[key] ?? null
    return out
  }
  const via = extra.via || extra.hop_meta?.via || null
  const priced = costColumnsFromUsage(usage, model, imageForLog(extra), undefined, { via })
  return {
    input_cost: priced.input_cost ?? null,
    output_cost: priced.output_cost ?? null,
    cache_read_cost: priced.cache_read_cost ?? null,
    cache_creation_cost: priced.cache_creation_cost ?? null,
    web_search_cost: priced.web_search_cost ?? null,
    image_cost: priced.image_cost ?? null,
    advisor_cost: priced.advisor_cost ?? null,
    total_cost: priced.total_cost ?? null,
    pricing_model: priced.pricing_model ?? null,
    price_source: priced.price_source ?? null,
    price_version: priced.price_version ?? null,
    service_tier: priced.service_tier ?? null,
    speed: priced.speed ?? null,
    long_context: priced.long_context ?? null,
  }
}

function appendCapturedHeader(target, rawKey, value) {
  if (rawKey == null || value === undefined) return
  const key = String(rawKey).trim().toLowerCase()
  if (!key) return
  if (Object.hasOwn(target, key)) {
    const prev = target[key]
    target[key] = Array.isArray(prev) ? [...prev, value] : [prev, value]
  } else {
    target[key] = value
  }
}

function normalizeWriteHeadHeaders(raw) {
  if (!raw || typeof raw !== 'object') return null
  const out = {}
  if (Array.isArray(raw)) {
    if (raw.length > 0 && Array.isArray(raw[0])) {
      for (const pair of raw) {
        if (Array.isArray(pair) && pair.length >= 2) appendCapturedHeader(out, pair[0], pair[1])
      }
    } else {
      for (let i = 0; i + 1 < raw.length; i += 2) {
        appendCapturedHeader(out, raw[i], raw[i + 1])
      }
    }
  } else {
    for (const [k, v] of Object.entries(raw)) {
      if (v === undefined) continue
      const key = String(k).trim().toLowerCase()
      if (key) out[key] = v
    }
  }
  return Object.keys(out).length ? out : null
}

function redactHeaders(headers = {}) {
  const out = {}
  for (const [k, v] of Object.entries(headers)) {
    const key = String(k).toLowerCase()
    if (
      key === 'authorization' ||
      key === 'x-api-key' ||
      key === 'x-goog-api-key' ||
      key === 'cookie' ||
      key === 'set-cookie'
    ) {
      out[key] = '***REDACTED***'
    } else if (key === 'x-panel-token') {
      out[key] = '***REDACTED***'
    } else {
      out[key] = typeof v === 'string' ? v.slice(0, 512) : v
    }
  }
  return out
}

const SENSITIVE_KEY = /authorization|token|password|secret|cookie|api[_-]?key/i
const SNAP_MAX_STRING = 80
const SNAP_MAX_ARRAY = 24
const SNAP_MAX_DEPTH = 6
const SNAP_MAX_TOTAL = 12000
const IMAGE_DATA_KEYS = new Set(['data', 'base64', 'b64_json'])

function imagePayloadSummary(value) {
  if (typeof value === 'string') return `…[${value.length} bytes]`
  return '[omitted-image]'
}

export function redactImagePayloads(value, seen = new WeakSet()) {
  if (!value || typeof value !== 'object') return value
  if (seen.has(value)) return '[Circular]'
  seen.add(value)
  if (Array.isArray(value)) return value.map((item) => redactImagePayloads(item, seen))
  const type = value.type
  const isImage = type === 'image' || type === 'input_image' || type === 'image_url' || value.source || value.image_url
  const out = {}
  for (const [key, nested] of Object.entries(value)) {
    if (IMAGE_DATA_KEYS.has(key) && typeof nested === 'string' && nested.length > 32) {
      out[key] = imagePayloadSummary(nested)
      continue
    }
    if (isImage && key === 'source' && nested && typeof nested === 'object') {
      out[key] = {
        type: nested.type || 'base64',
        media_type: nested.media_type || null,
        url: Boolean(nested.url),
        bytes: typeof nested.data === 'string' ? nested.data.length : 0,
      }
      continue
    }
    if (isImage && key === 'image_url' && nested && typeof nested === 'object') {
      out[key] = { url: Boolean(nested.url), detail: nested.detail || null }
      continue
    }
    out[key] = redactImagePayloads(nested, seen)
  }
  return out
}

export function sanitizeRequestBodySnapshot(value, opts = {}, seen = new WeakSet(), depth = 0) {
  const maxString = opts.maxStringChars ?? SNAP_MAX_STRING
  const maxArray = opts.maxArrayItems ?? SNAP_MAX_ARRAY
  const maxDepth = opts.maxDepth ?? SNAP_MAX_DEPTH
  if (value == null) return value
  if (typeof value === 'string') {
    return value.length > maxString ? value.slice(0, maxString) + `…[${value.length}]` : value
  }
  if (typeof value !== 'object') return value
  if (seen.has(value)) return '[Circular]'
  if (depth >= maxDepth) return '[MaxDepth]'
  seen.add(value)
  if (Array.isArray(value)) {
    const items = value.slice(0, maxArray).map((v) => sanitizeRequestBodySnapshot(v, opts, seen, depth + 1))
    if (value.length > maxArray) items.push(`…[${value.length - maxArray} more]`)
    return items
  }
  const out = {}
  const isImage =
    value.type === 'image' ||
    value.type === 'input_image' ||
    value.type === 'image_url' ||
    value.source ||
    value.image_url
  for (const [k, v] of Object.entries(value)) {
    if (SENSITIVE_KEY.test(k)) {
      out[k] = '[REDACTED]'
      continue
    }
    if (k === 'encrypted_content') {
      out[k] = `…[${String(v || '').length} chars]`
      continue
    }
    if (k === 'tools' && Array.isArray(v)) {
      out[k] = v
        .slice(0, maxArray)
        .map((t) => ({ type: t?.type || 'function', name: t?.name || t?.function?.name || null }))
      continue
    }
    if (IMAGE_DATA_KEYS.has(k) && typeof v === 'string' && v.length > 32) {
      out[k] = imagePayloadSummary(v)
      continue
    }
    if (isImage && k === 'source' && v && typeof v === 'object') {
      out[k] = {
        type: v.type || 'base64',
        media_type: v.media_type || null,
        url: Boolean(v.url),
        bytes: typeof v.data === 'string' ? v.data.length : 0,
      }
      continue
    }
    out[k] = sanitizeRequestBodySnapshot(v, opts, seen, depth + 1)
  }
  let raw = ''
  try {
    raw = JSON.stringify(out)
  } catch {
    return out
  }
  if (raw.length > (opts.maxTotalChars ?? SNAP_MAX_TOTAL)) {
    return { _truncated: true, _chars: raw.length, preview: raw.slice(0, opts.maxTotalChars ?? SNAP_MAX_TOTAL) }
  }
  return out
}

function clampBody(obj, maxChars = 200_000) {
  let raw
  try {
    raw = redactSecrets(redactImagePayloads(obj))
  } catch {
    raw = '{"error":"redact_failed"}'
  }
  if (raw.length <= maxChars) {
    try {
      return JSON.parse(raw)
    } catch {
      return { _raw: raw.slice(0, maxChars) }
    }
  }
  return { _truncated: true, _chars: raw.length, preview: raw.slice(0, maxChars) }
}

/**
 * Client-facing response as stored in a debug record. The body stays raw text
 * (SSE frames or JSON) so the panel can show exactly what went out; only
 * credential-shaped substrings are masked.
 */
function debugResponse(captured) {
  let body = captured.body || ''
  try {
    body = JSON.parse(redactSecrets(body))
  } catch {}
  return {
    status: captured.status ?? null,
    headers: captured.headers || null,
    body,
    bytes: captured.bytes || 0,
    truncated: !!captured.truncated,
  }
}

export function resolveLogMode(envMode, req) {
  const hdr = String(req?.headers?.['x-kin-log'] || '')
    .trim()
    .toLowerCase()
  if (MODES.has(hdr)) return hdr
  if (String(req?.headers?.['x-kin-debug'] || '') === '1') return 'debug'
  const base = String(envMode || 'normal')
    .trim()
    .toLowerCase()
  return MODES.has(base) ? base : 'normal'
}

export function newRequestId(req) {
  const incoming = String(req?.headers?.['x-request-id'] || '').trim()
  if (incoming && incoming.length <= 128) return incoming
  return crypto.randomUUID()
}

export class RequestLogStore {
  constructor({
    dataDir,
    db,
    mode = process.env.KIN_REQUEST_LOG_MODE || 'normal',
    maxDebugBodyChars = Number(process.env.KIN_REQUEST_LOG_DEBUG_CHARS || 200000),
    retainDays = Number(process.env.KIN_REQUEST_LOG_RETAIN_DAYS || DEFAULT_RETAIN_DAYS),
    debugRetainDays = Number(process.env.KIN_REQUEST_LOG_DEBUG_RETAIN_DAYS || DEFAULT_DEBUG_RETAIN_DAYS),
    maxMb = Number(process.env.KIN_REQUEST_LOG_MAX_MB || DEFAULT_MAX_MB),
    jsonlMirror = process.env.KIN_REQUEST_LOG_JSONL === '1',
    jsonlMaxPending = DEFAULT_JSONL_MAX_PENDING,
    cache = null,
    pgLogWriter = null,
    pgPool = null,
    forceSyncWrite = false,
    lifecycleTracker = null,
    slotRegistry = null,
    evidenceStore = null,
  } = {}) {
    this.dataDir = dataDir || path.join(process.cwd(), 'data')
    this.db = resolveStoreDb({ db, dataDir: this.dataDir })
    this.repo = new UsageLogsRepo(this.db)
    this.root = path.join(this.dataDir, 'request-logs')
    this.mode = MODES.has(String(mode).toLowerCase()) ? String(mode).toLowerCase() : 'normal'
    this.maxDebugBodyChars = Number.isFinite(maxDebugBodyChars) ? maxDebugBodyChars : 200000
    this.retainDays = Number.isFinite(retainDays) && retainDays > 0 ? retainDays : DEFAULT_RETAIN_DAYS
    this.debugRetainDays =
      Number.isFinite(debugRetainDays) && debugRetainDays > 0 ? debugRetainDays : DEFAULT_DEBUG_RETAIN_DAYS
    if (this.debugRetainDays > this.retainDays) this.debugRetainDays = this.retainDays
    this.maxMb = Number.isFinite(maxMb) && maxMb >= 0 ? maxMb : DEFAULT_MAX_MB
    this.jsonlMirror = !!jsonlMirror
    this.mutedErrorClasses = resolveMutedErrorClasses(null)
    this._cache = cache
    this._hasExplicitCache = cache != null
    this._pgLogWriter = pgLogWriter
    this._pgPool = pgPool
    this._forceSyncWrite = !!forceSyncWrite
    this._lifecycleTracker = lifecycleTracker || null
    this._slotRegistry = slotRegistry || null
    this._evidenceStore = evidenceStore || null
    this._recentNormalCount = 0
    this._memMax = 200
    this._totalRowsCache = { value: null, at: 0 }
    this._totalRowsRefreshPromise = null
    this._inflightCache = { value: null, at: 0 }
    this._inflightRefreshPromise = null
    this._cleanupTimer = null
    this._cleanupInFlight = null
    this._jsonlDirReady = false
    this._jsonlMaxPending = Math.max(1, Math.trunc(Number(jsonlMaxPending) || DEFAULT_JSONL_MAX_PENDING))
    this._jsonlQueue = []
    this._jsonlDrainPromise = null
    this._jsonlDropped = 0
  }

  get _jsonlWriteChain() {
    return this._jsonlDrainPromise || Promise.resolve()
  }

  setLifecycleTracker(tracker) {
    this._lifecycleTracker = tracker || null
  }

  setSlotRegistry(registry) {
    this._slotRegistry = registry || null
  }

  get evidenceStore() {
    return this._evidenceStore
  }

  /** Optional `EvidenceStore`: keeps full bodies of problem requests in every log mode. */
  setEvidenceStore(store) {
    this._evidenceStore = store || null
  }

  _getCache() {
    if (this._cache) return this._cache
    try {
      return getCacheRuntime()
    } catch {
      return null
    }
  }

  _activePgLogWriter() {
    if (this._forceSyncWrite) return null
    if (this._pgLogWriter) {
      return this._pgLogWriter.stats?.().closed ? null : this._pgLogWriter
    }
    if (this.db?.engine !== 'postgres') return null
    const writer = getPgLogWriter()
    return writer && !writer.stats?.().closed ? writer : null
  }

  _resolvePgPool() {
    if (this._pgPool) return this._pgPool
    if (this.db?.engine !== 'postgres') return null
    return getPgPool()
  }

  _resolveVmOwner(vmId) {
    if (!vmId) return null
    const id = String(vmId)
    const cache = this._getCache()
    const entity = cache?.entity
    const useCache =
      entity &&
      typeof entity.getVmOwnerSync === 'function' &&
      (this.db?.engine === 'postgres' || this._hasExplicitCache || Boolean(cache?.client?.hasRedis))
    if (useCache) {
      return entity.getVmOwnerSync(id, () => this.repo.vmOwnerOf(id)) ?? null
    }
    return this.repo.vmOwnerOf(id) ?? null
  }

  _finishLive(requestId, completedSummary = null) {
    if (!requestId) return
    try {
      const liveLogs = this._getCache()?.liveLogs
      if (liveLogs && typeof liveLogs.finishRequest === 'function') {
        Promise.resolve(liveLogs.finishRequest(requestId, completedSummary)).catch(() => {})
      }
    } catch {}
  }

  _isHighConcurrency() {
    const liveLogs = this._getCache()?.liveLogs
    if (!liveLogs) return false
    if (typeof liveLogs.isHighConcurrencyMode === 'function') return Boolean(liveLogs.isHighConcurrencyMode())
    return liveLogs.highConcurrencyMode === true
  }

  _buildDebugRecord(ctx, summary, extra) {
    const highConc = this._isHighConcurrency()
    const inboundSummary =
      extra.inbound_summary || (extra.inbound_body != null ? summarizeBody(extra.inbound_body) : null)
    if (highConc) {
      return {
        ...summary,
        headers: ctx.headers,
        inbound_summary: inboundSummary,
        request_body_snapshot:
          !extra.classifier && extra.inbound_body != null
            ? sanitizeRequestBodySnapshot(extra.inbound_body, {
                maxStringChars: 48,
                maxArrayItems: 6,
                maxDepth: 3,
                maxTotalChars: 2048,
              })
            : null,
        inbound_body: !extra.classifier && extra.inbound_body != null ? { _omitted: 'high_concurrency' } : null,
        hop_meta: extra.hop_meta || null,
        batch_member: extra.batch_member || null,
        via: extra.via || extra.hop_meta?.via || null,
        outbound_summary: extra.outbound_summary || null,
        cache_prefix: extra.cache_prefix || null,
        cache_continuity: extra.cache_continuity || null,
        classifier: extra.classifier || null,
        outbound_headers:
          ctx.capture_outbound && extra.outbound_headers != null ? redactHeaders(extra.outbound_headers) : null,
        outbound_headers_source: ctx.capture_outbound ? extra.outbound_headers_source || null : null,
        worker_envelope_headers:
          ctx.capture_outbound && extra.worker_envelope_headers != null
            ? redactHeaders(extra.worker_envelope_headers)
            : null,
        outbound_body:
          ctx.capture_outbound && !extra.classifier && extra.outbound_body != null
            ? { _omitted: 'high_concurrency' }
            : null,
        outbound_body_source: ctx.capture_outbound ? extra.outbound_body_source || null : null,
        outbound_body_truncated: ctx.capture_outbound ? true : false,
        response: ctx.response
          ? {
              status: ctx.response.status ?? null,
              headers: ctx.response.headers || null,
              body: null,
              bytes: ctx.response.bytes || 0,
              truncated: true,
              _omitted: 'high_concurrency',
            }
          : null,
      }
    }
    return {
      ...summary,
      headers: ctx.headers,
      inbound_summary: inboundSummary,
      request_body_snapshot:
        !extra.classifier && extra.inbound_body != null ? sanitizeRequestBodySnapshot(extra.inbound_body) : null,
      inbound_body:
        !extra.classifier && extra.inbound_body != null ? clampBody(extra.inbound_body, this.maxDebugBodyChars) : null,
      hop_meta: extra.hop_meta || null,
      batch_member: extra.batch_member || null,
      via: extra.via || extra.hop_meta?.via || null,
      outbound_summary: extra.outbound_summary || null,
      cache_prefix: extra.cache_prefix || null,
      cache_continuity: extra.cache_continuity || null,
      classifier: extra.classifier || null,
      outbound_headers:
        ctx.capture_outbound && extra.outbound_headers != null ? redactHeaders(extra.outbound_headers) : null,
      outbound_headers_source: ctx.capture_outbound ? extra.outbound_headers_source || null : null,
      worker_envelope_headers:
        ctx.capture_outbound && extra.worker_envelope_headers != null
          ? redactHeaders(extra.worker_envelope_headers)
          : null,
      outbound_body:
        ctx.capture_outbound && !extra.classifier && extra.outbound_body != null
          ? clampBody(extra.outbound_body, this.maxDebugBodyChars)
          : null,
      outbound_body_source: ctx.capture_outbound ? extra.outbound_body_source || null : null,
      outbound_body_truncated: ctx.capture_outbound ? extra.outbound_body_truncated === true : false,
      response: ctx.response ? debugResponse(ctx.response) : null,
    }
  }

  _invalidateTotalRowsCache() {
    this._totalRowsCache = { value: null, at: 0 }
  }

  _snapshotTotalRows() {
    const now = Date.now()
    if (this.db?.engine === 'postgres') {
      if (this._totalRowsCache.value != null && now - this._totalRowsCache.at < PG_TOTAL_ROWS_CACHE_TTL_MS) {
        return this._totalRowsCache.value
      }
      const pool = this._resolvePgPool()
      if (pool && typeof pool.query === 'function' && !this._totalRowsRefreshPromise) {
        this._totalRowsRefreshPromise = (async () => {
          try {
            const est = await pool.query(
              "SELECT COALESCE(reltuples, -1)::bigint AS est FROM pg_class WHERE relname = 'usage_logs' LIMIT 1",
            )
            let count = Number(est?.rows?.[0]?.est ?? -1)
            if (!Number.isFinite(count) || count < 0) {
              const exact = await pool.query('SELECT COUNT(*)::bigint AS c FROM usage_logs')
              count = Number(exact?.rows?.[0]?.c ?? 0)
            }
            this._totalRowsCache = { value: Math.max(0, Math.trunc(count)), at: Date.now() }
          } catch {
            // Preserve last known value on failure
          } finally {
            this._totalRowsRefreshPromise = null
          }
        })()
      }
      return this._totalRowsCache.value
    }

    const useSqliteCache = isDbOpen() && this.db === getDb()
    if (
      useSqliteCache &&
      this._totalRowsCache.value != null &&
      now - this._totalRowsCache.at < SQLITE_TOTAL_ROWS_CACHE_TTL_MS
    ) {
      return this._totalRowsCache.value
    }
    try {
      const count = this.repo.count()
      if (useSqliteCache) {
        this._totalRowsCache = { value: count, at: now }
      }
      return count
    } catch {
      return null
    }
  }

  _snapshotInflightCount() {
    const liveLogs = this._getCache()?.liveLogs
    if (!liveLogs) return 0
    if (liveLogs.cache?.hasRedis && typeof liveLogs.getInflightCount === 'function') {
      const now = Date.now()
      if (!this._inflightRefreshPromise && now - this._inflightCache.at >= INFLIGHT_COUNT_CACHE_TTL_MS) {
        this._inflightRefreshPromise = Promise.resolve(liveLogs.getInflightCount())
          .then((n) => {
            this._inflightCache = { value: Math.max(0, Number(n) || 0), at: Date.now() }
          })
          .catch(() => {})
          .finally(() => {
            this._inflightRefreshPromise = null
          })
      }
      return this._inflightCache.value ?? liveLogs._localInflight?.size ?? 0
    }
    return liveLogs._localInflight?.size ?? 0
  }

  setConfig({ mode, retainDays, debugRetainDays, maxMb, mutedErrorClasses } = {}) {
    if (mode != null) {
      const m = String(mode).trim().toLowerCase()
      if (MODES.has(m)) this.mode = m
    }
    if (retainDays != null) {
      const n = Number(retainDays)
      if (Number.isFinite(n) && n > 0) this.retainDays = n
    }
    if (debugRetainDays != null) {
      const n = Number(debugRetainDays)
      if (Number.isFinite(n) && n > 0) this.debugRetainDays = n
    }
    if (maxMb != null) {
      const n = Number(maxMb)
      if (Number.isFinite(n) && n >= 0) this.maxMb = n
    }
    if (this.debugRetainDays > this.retainDays) this.debugRetainDays = this.retainDays
    if (mutedErrorClasses !== undefined) {
      this.mutedErrorClasses = resolveMutedErrorClasses(mutedErrorClasses)
    }
    return this.snapshot()
  }

  /** Kept for API compat + post-restore hook (state lives in DB). */
  reload() {
    this._recentNormalCount = 0
    this._invalidateTotalRowsCache()
  }

  /** Re-bind to a fresh DB connection (after backup restore). */
  rebind(db) {
    this.db = db
    this.repo = new UsageLogsRepo(db)
    this._recentNormalCount = 0
    this._invalidateTotalRowsCache()
  }

  start(
    req,
    {
      protocol = null,
      pathName = null,
      model = null,
      user_id = null,
      owner_user_id = null,
      api_key_id = null,
      session_key = null,
      session_id = null,
      outbound_session_id = null,
      vm_id = null,
      account_id = null,
      stream = null,
      has_tools = null,
      phase = 'routing',
      res = null,
    } = {},
  ) {
    const requestId = newRequestId(req)
    try {
      req.headers = req.headers || {}
    } catch {}
    const mode = resolveLogMode(this.mode, req)
    const t0 = Date.now()
    const cleanPath = pathName || String(req?.url || '').split('?', 1)[0]
    const method = req?.method || 'POST'
    const ip = safeIp(req)
    const userAgent = String(req?.headers?.['user-agent'] || '').slice(0, 512)
    const ctx = {
      request_id: requestId,
      mode,
      t0,
      protocol,
      // 兜底剥掉查询串：调用方都传 url.pathname，但 #1637 起 /v1beta/models 允许
      // 用 ?key= 携带凭据，一旦有新调用点漏传 pathName，原始 req.url 会带着真 key
      // 被 _appendJsonl 原样写进 request-logs（redactSecrets 只作用于 body）。
      path: cleanPath,
      method,
      ip,
      user_agent: userAgent,
      headers: mode === 'debug' ? redactHeaders(req?.headers) : null,
      // Outbound bodies carry the gateway's rewrite (persona / overlay) and are
      // readable by the owning tenant; only the operator's configured mode may
      // enable them, never the caller's x-kin-debug / x-kin-log header.
      capture_outbound: this.mode === 'debug',
      // Keeps the inbound body until finish() so problem requests can be archived
      // in full even when the request-log mode is normal.
      capture_evidence: this._evidenceStore?.captureEnabled?.() === true,
      _liveSettled: false,
      _detachLifecycle: null,
    }

    if (mode !== 'off') {
      const alreadyClosed =
        Boolean(req?.aborted) ||
        (req?.destroyed === true && req?.complete === false) ||
        Boolean(res && (res.destroyed || res.closed) && !res.writableFinished)
      if (alreadyClosed) {
        ctx._liveSettled = true
      } else {
        try {
          const liveLogs = this._getCache()?.liveLogs
          if (liveLogs && typeof liveLogs.startRequest === 'function') {
            const resolvedUserId = user_id ?? req?.apiKeyRecord?.user_id ?? null
            const resolvedVmOwnerId = vm_id ? this._resolveVmOwner(vm_id) : null
            const resolvedOwnerId = owner_user_id ?? resolvedUserId ?? resolvedVmOwnerId ?? null
            const resolvedKeyId = api_key_id ?? req?.apiKeyRecord?.id ?? null
            const resolvedSessionKey = session_key || session_id || outbound_session_id || null
            Promise.resolve(
              liveLogs.startRequest(requestId, {
                request_id: requestId,
                started_at: t0,
                created_at: new Date(t0).toISOString(),
                log_mode: mode,
                method,
                path: cleanPath,
                endpoint: cleanPath,
                protocol,
                model: model || null,
                requested_model: model || null,
                stream: stream == null ? null : !!stream,
                has_tools: has_tools == null ? null : !!has_tools,
                user_id: resolvedUserId ?? null,
                owner_user_id: resolvedOwnerId ?? null,
                vm_owner_user_id: resolvedVmOwnerId ?? null,
                api_key_id: resolvedKeyId ?? null,
                session_key: resolvedSessionKey,
                session_id: session_id ?? (session_key !== outbound_session_id ? session_key : null),
                outbound_session_id: outbound_session_id ?? null,
                client_ip: ip || null,
                ip_address: ip || null,
                user_agent: userAgent || null,
                vm_id: vm_id || null,
                account_id: account_id || null,
                phase,
                attempt_count: 0,
              }),
            ).catch(() => {})
          }
        } catch {}
        this.bindLifecycle(ctx, req, res)
      }
    }

    return ctx
  }

  _detachLifecycle(ctx) {
    if (!ctx || typeof ctx._detachLifecycle !== 'function') return
    const detach = ctx._detachLifecycle
    ctx._detachLifecycle = null
    try {
      detach()
    } catch {}
  }

  /**
   * Bind idempotent abort/close listeners on `req` and `res` so client disconnects,
   * timeouts, or premature socket closes that never emit `res` `finish` still
   * clean up `live:inflight` and `live:sess:conc:*` via `liveLogs.finishRequest(id, null)`.
   */
  bindLifecycle(ctx, req = null, res = null) {
    if (!ctx || ctx.mode === 'off' || ctx._liveSettled) return () => {}
    this._detachLifecycle(ctx)
    if (
      req?.aborted ||
      (req?.destroyed === true && req?.complete === false) ||
      (res && (res.destroyed || res.closed) && !res.writableFinished)
    ) {
      this.abort(ctx)
      return () => {}
    }
    const cleanups = []
    const onAbort = () => {
      this.abort(ctx)
    }
    const onReqClose = () => {
      if (req?.aborted || req?.complete === false) {
        this.abort(ctx)
      }
    }
    const onResClose = () => {
      if (!res?.writableFinished) {
        this.abort(ctx)
      }
    }
    const bind = (emitter, event, fn) => {
      if (!emitter || typeof emitter.once !== 'function') return
      emitter.once(event, fn)
      cleanups.push(() => {
        try {
          if (typeof emitter.off === 'function') emitter.off(event, fn)
          else if (typeof emitter.removeListener === 'function') emitter.removeListener(event, fn)
        } catch {}
      })
    }
    bind(req, 'aborted', onAbort)
    bind(req, 'close', onReqClose)
    bind(res, 'close', onResClose)
    // A stream can stay in one phase for longer than the orphan TTL. Renew
    // only while the response is open and bound to this request lifecycle.
    const liveLogs = this._getCache()?.liveLogs
    if (res && liveLogs?.updatePhase && liveLogs.reqTtlMs) {
      const heartbeat = setInterval(
        () => {
          if (
            ctx._liveSettled ||
            res.destroyed ||
            res.closed ||
            res.writableEnded ||
            Date.now() - ctx.t0 >= MAX_LIVE_HEARTBEAT_MS
          ) {
            clearInterval(heartbeat)
            return
          }
          this.updatePhase(ctx.request_id, {}, true)
        },
        Math.min(60_000, Math.floor(liveLogs.reqTtlMs / 3)),
      )
      heartbeat.unref()
      cleanups.push(() => clearInterval(heartbeat))
    }
    const detach = () => {
      if (ctx._detachLifecycle === detach) ctx._detachLifecycle = null
      for (const fn of cleanups.splice(0)) fn()
    }
    ctx._detachLifecycle = detach
    return detach
  }

  /**
   * Idempotently settle an in-flight request that aborted, disconnected, or exited
   * early without reaching `finish()`, cleaning up `live:inflight` and `live:sess:conc:*`.
   */
  abort(ctx) {
    if (!ctx || ctx.mode === 'off' || ctx._liveSettled) return false
    ctx._liveSettled = true
    this._detachLifecycle(ctx)
    this._finishLive(ctx.request_id, null)
    return true
  }

  /**
   * Non-blocking phase/attempt/TTFT update for an in-flight request.
   * Forwards to `LiveLogCache.updatePhase()` (microtask coalesced, zero PG write).
   */
  updatePhase(requestId, patch = {}, heartbeat = false) {
    const id = typeof requestId === 'object' ? requestId?.request_id : requestId
    if (!id || !patch || typeof patch !== 'object') return
    try {
      const liveLogs = this._getCache()?.liveLogs
      if (liveLogs && typeof liveLogs.updatePhase === 'function') {
        const enrichedPatch =
          patch.vm_id && patch.vm_owner_user_id === undefined
            ? { ...patch, vm_owner_user_id: this._resolveVmOwner(patch.vm_id) }
            : patch
        liveLogs.updatePhase(id, enrichedPatch, heartbeat)
      }
    } catch {}
  }

  /**
   * Debug mode only: mirror what the client actually received (status,
   * headers, body bytes up to maxDebugBodyChars) onto `ctx.response` so
   * finish() can store it next to the inbound/outbound bodies. Normal mode
   * never wraps the response.
   */
  tapResponse(ctx, res) {
    if (!ctx || ctx.mode !== 'debug' || !res || ctx.response) return
    const limit = Math.max(0, this.maxDebugBodyChars)
    const captured = { status: null, headers: null, body: '', bytes: 0, truncated: false }
    ctx.response = captured
    const decoder = new TextDecoder()
    const take = (chunk, encoding) => {
      if (chunk == null || typeof chunk === 'function') return
      const buf =
        typeof chunk === 'string' ? Buffer.from(chunk, typeof encoding === 'string' ? encoding : 'utf8') : chunk
      if (!(buf instanceof Uint8Array)) return
      captured.bytes += buf.byteLength
      if (captured.truncated) return
      const room = limit - captured.body.length
      const text = decoder.decode(buf, { stream: true })
      if (text.length <= room) {
        captured.body += text
        return
      }
      captured.body += text.slice(0, Math.max(0, room))
      captured.truncated = true
    }
    let writeHeadStatus = null
    let writeHeadHeaders = null
    if (typeof res.writeHead === 'function') {
      const writeHead = res.writeHead
      res.writeHead = function tappedWriteHead(statusCode, statusMessage, headers) {
        let rawHeaders = null
        if (typeof statusMessage === 'string') rawHeaders = headers
        else if (statusMessage != null) rawHeaders = statusMessage
        else if (headers != null) rawHeaders = headers
        const out = writeHead.apply(this, arguments)
        const parsedStatus = Number(statusCode)
        if (Number.isInteger(parsedStatus) && parsedStatus > 0) writeHeadStatus = parsedStatus
        const normalized = normalizeWriteHeadHeaders(rawHeaders)
        if (normalized) writeHeadHeaders = { ...(writeHeadHeaders || {}), ...normalized }
        return out
      }
    }
    const write = res.write
    const end = res.end
    // 状态码与响应头在 end() 返回时就已定型。落盘（bindResponseLogPersistence 看到
    // res.writableFinished 即写）可能早于 'finish' 事件，只在 'finish' 里抓会让 debug 记录丢头。
    const snapshotHead = () => {
      captured.status = res.statusCode || writeHeadStatus || null
      try {
        const merged = {}
        const fromSetHeader = res.getHeaders?.() || {}
        for (const [k, v] of Object.entries(fromSetHeader)) {
          if (v === undefined) continue
          const key = String(k).trim().toLowerCase()
          if (key) merged[key] = v
        }
        if (writeHeadHeaders) Object.assign(merged, writeHeadHeaders)
        captured.headers = redactHeaders(merged)
      } catch {}
    }
    res.write = function tappedWrite(chunk, encoding, cb) {
      take(chunk, encoding)
      return write.call(this, chunk, encoding, cb)
    }
    res.end = function tappedEnd(chunk, encoding, cb) {
      take(chunk, encoding)
      const out = end.call(this, chunk, encoding, cb)
      snapshotHead()
      return out
    }
    res.once('finish', snapshotHead)
  }

  /**
   * Write normal summary always (unless off).
   * Write debug full record when mode===debug.
   */
  finish(ctx, extra = {}) {
    if (!ctx || ctx.mode === 'off') return null
    ctx._liveSettled = true
    this._detachLifecycle(ctx)
    const duration_ms = Math.max(0, Date.now() - (ctx.t0 || Date.now()))
    if (extra.merge_into_request_id) {
      this._finishLive(ctx.request_id, null)
      const parentId = String(extra.merge_into_request_id).trim()
      if (parentId) {
        const continuation = {
          request_id: ctx.request_id,
          ts: new Date().toISOString(),
          duration_ms,
          ...(extra.tool_continuation && typeof extra.tool_continuation === 'object' ? extra.tool_continuation : {}),
        }
        const persistMerge = () => {
          try {
            withSavepoint(this.repo.db, 'reqlog_merge', () => {
              this.repo.mergeToolContinuation(parentId, { durationMs: duration_ms, continuation })
            })
          } catch {}
        }
        const pgWriter = this._activePgLogWriter()
        const mergedInMemory =
          pgWriter &&
          typeof pgWriter.mergeToolContinuationInQueue === 'function' &&
          pgWriter.mergeToolContinuationInQueue(parentId, { durationMs: duration_ms, continuation })
        if (mergedInMemory) {
          // Parent row still buffered in PgLogWriter; updated in place with zero DB I/O.
        } else if (pgWriter && (pgWriter.pending() > 0 || (pgWriter.stats?.().activeChannels || 0) > 0)) {
          // Parent already left queue (in-flight or flushed): await flush barrier before DB merge.
          Promise.resolve(pgWriter.flush())
            .catch(() => {})
            .finally(() => {
              if (writeBehindArmed()) enqueueWrite(persistMerge)
              else persistMerge()
            })
        } else if (writeBehindArmed()) {
          enqueueWrite(persistMerge)
        } else {
          persistMerge()
        }
      }
      return null
    }
    if (extra.skip_log) {
      this._finishLive(ctx.request_id, null)
      return null
    }
    const usage = normalizeUsage(disjointOpenaiUsage(extra.usage || {}) || {})
    const breakdown = cacheCreationBreakdown(usage)
    const webSearch = extra.web_search_requests ?? webSearchRequestsOf(usage)
    const billedUsage = {
      ...usage,
      input_tokens: extra.input_tokens ?? usage.input_tokens,
      output_tokens: extra.output_tokens ?? usage.output_tokens,
      cache_read_tokens: extra.cache_read_tokens ?? usage.cache_read_input_tokens ?? usage.cache_read_tokens,
      cache_creation_tokens:
        extra.cache_creation_tokens ?? usage.cache_creation_input_tokens ?? usage.cache_creation_tokens,
      cache_creation_5m_tokens:
        extra.cache_creation_5m_tokens ?? usage.cache_creation_5m_tokens ?? breakdown.cache_creation_5m_tokens,
      cache_creation_1h_tokens:
        extra.cache_creation_1h_tokens ?? usage.cache_creation_1h_tokens ?? breakdown.cache_creation_1h_tokens,
      cache_creation: usage.cache_creation,
      web_search_requests: webSearch,
      cache_ttl: usage.cache_ttl,
      service_tier: extra.service_tier ?? usage.service_tier,
      speed: extra.speed ?? usage.speed,
      requested_speed: extra.requested_speed ?? usage.requested_speed,
    }
    const upstreamType = sanitizeErrorToken(extra.upstream_type ?? extra.error_details?.upstream_type, 128)
    const errorDetails = sanitizeErrorDetailsForLog(extra.error_details, {
      status: extra.status ?? null,
      upstreamType,
    })
    const summary = {
      id: 'log_' + crypto.randomBytes(6).toString('hex'),
      request_id: ctx.request_id,
      ts: new Date().toISOString(),
      log_mode: ctx.mode,
      method: ctx.method,
      path: extra.path || ctx.path,
      protocol: extra.protocol || ctx.protocol || null,
      model: extra.model || null,
      stream: !!extra.stream,
      status: extra.status ?? null,
      upstream_status: extra.audit_upstream_400
        ? 400
        : Number.isInteger(extra.audit_upstream_error_status) && extra.audit_upstream_error_status >= 400
          ? extra.audit_upstream_error_status
          : Number(extra.upstream_status) === 400
            ? null
            : (extra.upstream_status ?? null),
      upstream_400_message: extra.audit_upstream_400_message
        ? String(extra.audit_upstream_400_message).slice(0, 300)
        : null,
      duration_ms,
      api_key_kind: extra.api_key_kind || null,
      api_key_id: extra.api_key_id || null,
      vm_id: extra.vm_id || null,
      account_id: extra.account_id || null,
      workspace: extra.workspace || null,
      input_tokens: extra.input_tokens ?? usage.input_tokens ?? null,
      output_tokens: extra.output_tokens ?? usage.output_tokens ?? null,
      error_code: extra.error_code || null,
      error_message: extra.error_message ? String(extra.error_message).slice(0, 300) : null,
      upstream_type: upstreamType,
      error_details: errorDetails,
      user_agent: ctx.user_agent,
      ip: ctx.ip,
      api_key_presented: extra.api_key_presented ? presentedApiKeyForLog(extra.api_key_presented) : null,
      has_tools: extra.has_tools ?? null,
      via: extra.via || extra.hop_meta?.via || null,
      cache_read_tokens: extra.cache_read_tokens ?? usage.cache_read_tokens ?? usage.cache_read_input_tokens ?? null,
      cache_creation_tokens:
        extra.cache_creation_tokens ?? usage.cache_creation_tokens ?? usage.cache_creation_input_tokens ?? null,
      ...breakdown,
      web_search_requests: webSearch,
      requested_model: extra.requested_model || extra.model || null,
      upstream_model: extra.upstream_model || null,
      model_mismatch: modelMismatch(extra.requested_model || extra.model, extra.upstream_model),
      first_token_ms: extra.first_token_ms ?? null,
      first_byte_ms: extra.first_byte_ms ?? null,
      generation_ms: extra.generation_ms ?? null,
      stop_reason: extra.stop_reason || usage.stop_reason || null,
      attempt_count: extra.attempt_count ?? null,
      final_state: extra.final_state || null,
      final_account_id: extra.final_account_id || extra.account_id || null,
      usage_account_id: extra.usage_account_id || null,
      session_id: sessionIdForLog(extra.session_id),
      outbound_session_id: sessionIdForLog(extra.outbound_session_id),
      scheduler_session_id: sessionIdForLog(extra.scheduler_session_id),
      reasoning_effort: REASONING_EFFORTS.has(extra.reasoning_effort) ? extra.reasoning_effort : null,
      actual_reasoning_effort: REASONING_EFFORTS.has(extra.actual_reasoning_effort)
        ? extra.actual_reasoning_effort
        : null,
      inbound_device_id: sessionIdForLog(extra.inbound_device_id),
      // Gate verdict JSON from intercept-gate; the risk audit groups on it.
      intercept: extra.intercept ? String(extra.intercept).slice(0, 400) : null,
      // Exact classifyJev payload.state. Context, not a span the model named.
      jev_state: extra.jev_state ? String(extra.jev_state).slice(0, 64000) : null,
      image_model: extra.image_model || null,
      image_usage: extra.image_usage ? JSON.stringify(extra.image_usage) : null,
      image_input_tokens: imageTokenCount(extra.image_usage?.input_tokens),
      image_output_tokens: imageTokenCount(extra.image_usage?.output_tokens),
      advisor_usage: (() => {
        const detail = Array.isArray(extra.advisor_usage)
          ? extra.advisor_usage
          : advisorUsageFromIterations(billedUsage)
        return detail?.length ? JSON.stringify(detail) : null
      })(),
      // Ownership and billing columns
      user_id: extra.user_id ?? null,
      vm_owner_user_id: null,
      group_id: extra.group_id ?? 1,
      rate_multiplier: Number.isFinite(Number(extra.rate_multiplier)) ? Number(extra.rate_multiplier) : 1,
      ...costColumnsForLog(billedUsage, extra.upstream_model || extra.model || extra.requested_model, extra),
      upstream_service_tier: extra.upstream_service_tier || null,
    }
    // Unless supplied, actual_cost is the official cost × group rate (0 is valid).
    if (summary.total_cost != null) {
      summary.actual_cost = extra.actual_cost ?? summary.total_cost * summary.rate_multiplier
    }
    const classified = classifyRequestError(summary)
    if (classified?.error_class) summary.error_class = classified.error_class

    summary.vm_owner_user_id = extra.vm_owner_user_id ?? this._resolveVmOwner(extra.vm_id)

    const concurrency = getCacheRuntime()?.concurrency || null
    if (typeof concurrency?.recordRpmObservation === 'function') {
      const m = String(summary.model || summary.requested_model || '').toLowerCase()
      const v = String(summary.vm_id || '').toLowerCase()
      const p = String(summary.protocol || '').toLowerCase()
      const provider =
        v.startsWith('gemini:') || m.startsWith('gemini') || p.includes('gemini')
          ? 'google'
          : m.startsWith('gpt') || m.startsWith('codex') || /^o[134]/.test(m) || p === 'openai' || p === 'codex'
            ? 'openai'
            : 'anthropic'
      Promise.resolve(concurrency.recordRpmObservation('platform', provider, 60)).catch(() => {})
    }

    if (this._lifecycleTracker && typeof this._lifecycleTracker.recordRequest === 'function' && summary.vm_id) {
      try {
        const failedFinal = Boolean(summary.final_state && summary.final_state !== 'verified')
        const httpStatus = Number(summary.status) || 0
        const ok =
          httpStatus >= 200 && httpStatus < 300 && !summary.error_code && !classified?.error_class && !failedFinal
        this._lifecycleTracker.recordRequest({
          ...summary,
          created_at: summary.ts,
          ok,
          email: extra.email || null,
          auth_method: extra.auth_method || null,
          provider: extra.provider || null,
          credential_key: extra.credential_key || summary.usage_account_id || null,
        })
      } catch {}
    }

    let liveActualInputTokens = null
    if (extra.raw_usage && typeof extra.raw_usage === 'object') {
      const rawNormalized = normalizeUsage(disjointOpenaiUsage(extra.raw_usage) || extra.raw_usage)
      const rawTotal =
        Math.max(0, Number(rawNormalized.input_tokens) || 0) +
        Math.max(0, Number(rawNormalized.cache_read_tokens ?? rawNormalized.cache_read_input_tokens) || 0) +
        Math.max(0, Number(rawNormalized.cache_creation_tokens ?? rawNormalized.cache_creation_input_tokens) || 0)
      if (rawTotal > 0) liveActualInputTokens = rawTotal
    }

    this._finishLive(ctx.request_id, {
      ...summary,
      created_at: summary.ts,
      ip_address: summary.ip,
      completed_at: Date.now(),
      owner_user_id: summary.user_id ?? summary.vm_owner_user_id ?? null,
      session_key: summary.session_id || summary.outbound_session_id || null,
      ...(liveActualInputTokens != null ? { actual_input_tokens: liveActualInputTokens } : {}),
    })

    this._recentNormalCount = Math.min(this._memMax, this._recentNormalCount + 1)
    if (this.db?.engine === 'postgres') {
      if (this._totalRowsCache.value != null) {
        this._totalRowsCache.value += 1
      }
    } else {
      this._invalidateTotalRowsCache()
    }

    if (this._evidenceStore && ctx.capture_evidence) {
      try {
        this._evidenceStore.onRequestFinished({ summary, inboundBody: extra.classifier ? null : extra.inbound_body })
      } catch {}
    }

    const pgWriter = this._activePgLogWriter()
    const debugRec = ctx.mode === 'debug' ? this._buildDebugRecord(ctx, summary, extra) : null
    if (pgWriter) {
      pgWriter.enqueueUsageLog(summary, debugRec)
      if (this.jsonlMirror) this._appendJsonl(summary)
      return summary
    }

    // Do not close over `extra` or `ctx` inside write-behind callbacks so large
    // request/response payloads are released immediately once normal finish runs.
    const persist = () => {
      try {
        withSavepoint(this.repo.db, 'reqlog_sum', () => {
          this.repo.insertSummaryIfAbsent(summary)
        })
      } catch {}
      if (this.jsonlMirror) this._appendJsonl(summary)
      if (!debugRec) return
      try {
        withSavepoint(this.repo.db, 'reqlog_dbg', () => {
          this.repo.insertDebug(summary.request_id || summary.id, summary.ts, debugRec)
        })
      } catch {}
    }
    if (writeBehindArmed()) enqueueWrite(persist)
    else persist()
    return summary
  }

  /** Optional legacy JSONL mirror for external log collectors (bounded async queue, creates directory once). */
  _appendJsonl(summary) {
    let line
    try {
      line = JSON.stringify(summary) + '\n'
    } catch {
      return Promise.resolve()
    }
    if (this._jsonlQueue.length >= this._jsonlMaxPending) {
      this._jsonlDropped += 1
      return this._ensureJsonlDrain()
    }
    const file = path.join(this.root, `${dayKey()}.jsonl`)
    this._jsonlQueue.push({ file, line })
    return this._ensureJsonlDrain()
  }

  _ensureJsonlDrain() {
    if (this._jsonlDrainPromise) return this._jsonlDrainPromise
    if (this._jsonlQueue.length === 0) return Promise.resolve()
    const task = this._drainJsonlQueue().finally(() => {
      if (this._jsonlDrainPromise === task) this._jsonlDrainPromise = null
      if (this._jsonlQueue.length > 0) this._ensureJsonlDrain()
    })
    this._jsonlDrainPromise = task
    return task
  }

  async _drainJsonlQueue() {
    while (this._jsonlQueue.length > 0) {
      const targetFile = this._jsonlQueue[0].file
      let take = 1
      while (take < JSONL_BATCH_LINES && take < this._jsonlQueue.length && this._jsonlQueue[take].file === targetFile) {
        take += 1
      }
      const batch = this._jsonlQueue.splice(0, take)
      const payload = batch.length === 1 ? batch[0].line : batch.map((item) => item.line).join('')
      try {
        if (!this._jsonlDirReady) {
          await fs.promises.mkdir(this.root, { recursive: true })
          this._jsonlDirReady = true
        }
        await fs.promises.appendFile(targetFile, payload, { mode: 0o600 })
      } catch {
        this._jsonlDirReady = false
      }
    }
  }

  /** Wait for all queued asynchronous JSONL mirror writes to flush to disk. */
  async flushJsonl() {
    while (this._jsonlDrainPromise || this._jsonlQueue.length > 0) {
      await this._ensureJsonlDrain()
    }
    return { pending: this._jsonlQueue.length, dropped: this._jsonlDropped }
  }

  /** Graceful shutdown helper: stop retention scheduler, await in-flight cleanup, and drain pending JSONL writes. */
  async close() {
    this.stopCleanupScheduler()
    if (this._cleanupInFlight) {
      await this._cleanupInFlight.catch(() => {})
    }
    await this.flushJsonl()
  }

  _mutedExclude(opts = {}) {
    if (opts.error_class || opts.include_muted) return null
    if (opts.exclude_error_class != null && String(opts.exclude_error_class).trim() !== '') {
      return opts.exclude_error_class
    }
    return this.mutedErrorClasses.length ? this.mutedErrorClasses.join(',') : null
  }

  _dropMuted(items, exclude) {
    if (!exclude) return items
    const blocked = new Set(
      String(exclude)
        .split(',')
        .map((s) => s.trim())
        .filter(Boolean),
    )
    if (!blocked.size) return items
    return (items || []).filter((row) => !row.error_class || !blocked.has(row.error_class))
  }

  listNormal({ limit = 50, ...filters } = {}) {
    return this.queryNormal({ limit, ...filters }).items
  }

  /** Filtered + paginated query with total (panel). Default hides muted classes. */
  queryNormal(opts = {}) {
    const exclude = this._mutedExclude(opts)
    const result = this.repo.query({ ...opts, exclude_error_class: exclude })
    result.items = this._dropMuted(result.items, exclude)
    return result
  }

  exportRows(opts = {}) {
    const limit = Math.max(1, Math.min(5000, Number(opts.limit) || 2000))
    const result = this.queryNormal({ ...opts, limit, offset: 0, maxLimit: 5000 })
    if (Array.isArray(result?.items) && result.items.length) {
      result.items = enrichExportRows(this.db, result.items, { cache: this._cache })
    }
    return result
  }

  /** Aggregated stats for charts. */
  aggregate(opts = {}) {
    return this.repo.aggregate(opts)
  }

  /** Non-blocking async bucketed chart aggregation (delegates to UsageLogsRepo SSOT on PG18). */
  async aggregateAsync(opts = {}) {
    if (this.db?.engine === 'postgres' && typeof this.repo.aggregateAsync === 'function') {
      const pool = this._resolvePgPool()
      if (pool && typeof pool.query === 'function') {
        return this.repo.aggregateAsync(opts, { pgPool: pool })
      }
    }
    if (this._canUseReadPool()) {
      try {
        return await usageRead({ kind: 'repo', method: 'aggregate', args: [opts] })
      } catch {}
    }
    return this.repo.aggregate(opts)
  }

  _canUseSharedDashboardCache() {
    if (this._hasExplicitCache) return true
    if (this.db?.engine === 'postgres') return true
    return isDbOpen() && this.db === getDb()
  }

  _dashboardCacheScope() {
    if (isDbOpen() && this.db === getDb()) return 'pg'
    return String(this.db?.[DB_INSTANCE_ID] || 'pg')
  }

  _canUseReadPool() {
    return usagePoolEnabled() && isDbOpen() && this.db === getDb()
  }

  totals() {
    return this.repo.totals()
  }

  _buildTotalsRollupQuery(state) {
    if (!state?.ready || !Number.isFinite(state.sealedHourMs) || !Number.isFinite(state.sealedDayMs)) return null
    const { sealedHourMs, sealedDayMs, prunedThroughMs } = state
    const unprunedHourMs = prunedThroughMs != null ? Math.ceil(prunedThroughMs / ROLLUP_HOUR_MS) * ROLLUP_HOUR_MS : null
    if (unprunedHourMs != null && unprunedHourMs >= sealedHourMs) return null

    const params = []
    const addParam = (val) => {
      params.push(val)
      return `$${params.length}`
    }
    const rollupSelect = (table, whereSql) => `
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
             COALESCE(SUM(total_cost), 0)::double precision AS total_cost
      FROM ${table}
      WHERE ${whereSql}`
    const rawSelect = (whereSql) => `
      SELECT COUNT(*)::bigint AS requests,
             COALESCE(SUM(CASE WHEN ${ERROR_PRED} THEN 1 ELSE 0 END), 0)::bigint AS errors,
             COALESCE(SUM(input_tokens), 0)::bigint AS input_tokens,
             COALESCE(SUM(output_tokens), 0)::bigint AS output_tokens,
             COALESCE(SUM(cache_read_tokens), 0)::bigint AS cache_read_tokens,
             COALESCE(SUM(cache_creation_tokens), 0)::bigint AS cache_creation_tokens,
             COALESCE(SUM(${PG_PROMPT_TOKENS_SQL}), 0)::bigint AS prompt_tokens,
             COALESCE(SUM(input_cost), 0)::double precision AS input_cost,
             COALESCE(SUM(output_cost), 0)::double precision AS output_cost,
             COALESCE(SUM(cache_read_cost), 0)::double precision AS cache_read_cost,
             COALESCE(SUM(cache_creation_cost), 0)::double precision AS cache_creation_cost,
             COALESCE(SUM(total_cost), 0)::double precision AS total_cost
      FROM usage_logs
      WHERE ${whereSql}`

    const sealedHourIso = new Date(sealedHourMs).toISOString()
    const sealedDayIso = new Date(sealedDayMs).toISOString()
    const sealedDayDate = sealedDayIso.slice(0, 10)
    const branches = []

    if (unprunedHourMs == null) {
      branches.push(rollupSelect('usage_dashboard_daily', `bucket_date < ${addParam(sealedDayDate)}::date`))
      if (sealedHourMs > sealedDayMs) {
        branches.push(
          rollupSelect(
            'usage_dashboard_hourly',
            `bucket_start >= ${addParam(sealedDayIso)}::timestamptz AND bucket_start < ${addParam(sealedHourIso)}::timestamptz`,
          ),
        )
      }
      branches.push(rawSelect(`created_at >= ${addParam(sealedHourIso)}`))
    } else {
      const unprunedHourIso = new Date(unprunedHourMs).toISOString()
      const unprunedDayMs = Math.ceil(unprunedHourMs / ROLLUP_DAY_MS) * ROLLUP_DAY_MS
      branches.push(rawSelect(`created_at < ${addParam(unprunedHourIso)}`))
      if (unprunedDayMs < sealedDayMs) {
        const unprunedDayIso = new Date(unprunedDayMs).toISOString()
        const unprunedDayDate = unprunedDayIso.slice(0, 10)
        if (unprunedHourMs < unprunedDayMs) {
          branches.push(
            rollupSelect(
              'usage_dashboard_hourly',
              `bucket_start >= ${addParam(unprunedHourIso)}::timestamptz AND bucket_start < ${addParam(unprunedDayIso)}::timestamptz`,
            ),
          )
        }
        branches.push(
          rollupSelect(
            'usage_dashboard_daily',
            `bucket_date >= ${addParam(unprunedDayDate)}::date AND bucket_date < ${addParam(sealedDayDate)}::date`,
          ),
        )
        if (sealedDayMs < sealedHourMs) {
          branches.push(
            rollupSelect(
              'usage_dashboard_hourly',
              `bucket_start >= ${addParam(sealedDayIso)}::timestamptz AND bucket_start < ${addParam(sealedHourIso)}::timestamptz`,
            ),
          )
        }
      } else {
        branches.push(
          rollupSelect(
            'usage_dashboard_hourly',
            `bucket_start >= ${addParam(unprunedHourIso)}::timestamptz AND bucket_start < ${addParam(sealedHourIso)}::timestamptz`,
          ),
        )
      }
      branches.push(rawSelect(`created_at >= ${addParam(sealedHourIso)}`))
    }

    const sql = `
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
      FROM (${branches.join('\n      UNION ALL\n')}
      ) AS parts
    `
    return { sql, params }
  }

  /**
   * Async grand totals with short SWR cache (15s fresh / 60s hard TTL).
   * Runs directly on native async `pgPool` in PostgreSQL mode (0 `Atomics.wait`),
   * reading `usage_dashboard_daily` (+ sealed UTC hours + raw tail after watermark)
   * once v2 rollup backfill completes, falling back to raw `usage_logs` beforehand.
   */
  async totalsAsync({ bypass = false, useCache = true } = {}) {
    const load = async () => {
      const pool = this._resolvePgPool()
      if (this.db?.engine === 'postgres' && pool && typeof pool.query === 'function') {
        const rollupState = await readDashboardRollupStateAsync(pool)
        const rollupQuery = this._buildTotalsRollupQuery(rollupState)
        const res = rollupQuery
          ? await pool.query(rollupQuery.sql, rollupQuery.params)
          : await pool.query(`
          SELECT COUNT(*)::bigint AS requests,
                 COALESCE(SUM(CASE WHEN ${ERROR_PRED} THEN 1 ELSE 0 END), 0)::bigint AS errors,
                 COALESCE(SUM(input_tokens), 0)::bigint AS input_tokens,
                 COALESCE(SUM(output_tokens), 0)::bigint AS output_tokens,
                 COALESCE(SUM(cache_read_tokens), 0)::bigint AS cache_read_tokens,
                 COALESCE(SUM(cache_creation_tokens), 0)::bigint AS cache_creation_tokens,
                 COALESCE(SUM(${PG_PROMPT_TOKENS_SQL}), 0)::bigint AS prompt_tokens,
                 COALESCE(SUM(input_cost), 0)::double precision AS input_cost,
                 COALESCE(SUM(output_cost), 0)::double precision AS output_cost,
                 COALESCE(SUM(cache_read_cost), 0)::double precision AS cache_read_cost,
                 COALESCE(SUM(cache_creation_cost), 0)::double precision AS cache_creation_cost,
                 COALESCE(SUM(total_cost), 0)::double precision AS total_cost
          FROM usage_logs
        `)
        const r = res?.rows?.[0] || {}
        const row = {
          requests: Number(r.requests || 0),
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
        }
        return { ...row, ...cacheHitStats(row) }
      }
      if (this._canUseReadPool()) {
        try {
          return await usageRead({ kind: 'repo', method: 'totals' })
        } catch {}
      }
      return this.repo.totals()
    }

    const dashboard = useCache && this._canUseSharedDashboardCache() ? this._getCache()?.dashboard : null
    if (dashboard && typeof dashboard.getOrSetSWR === 'function') {
      return dashboard.getOrSetSWR('panel-totals', { scope: this._dashboardCacheScope() }, load, {
        freshTtlMs: TOTALS_SWR_FRESH_TTL_MS,
        ttlMs: TOTALS_SWR_HARD_TTL_MS,
        bypass,
      })
    }
    return load()
  }

  hasSuccessfulRequest(opts = {}) {
    return this.repo.hasSuccessfulRequest(opts)
  }

  billingStats(opts = {}) {
    return this.repo.billingStats(opts)
  }

  billingStatsAsync(opts = {}) {
    return this.repo.billingStatsAsync(opts)
  }

  healthBuckets(opts = {}) {
    return this.repo.healthBuckets(opts)
  }

  topErrors(opts) {
    return this.repo.topErrors(opts)
  }

  ownerBilling(opts = {}) {
    return this.repo.ownerBilling(opts)
  }

  costByModel(opts = {}) {
    return this.repo.costByModel(opts)
  }

  vmUsageStats(opts = {}) {
    return this.repo.vmUsageStats(opts)
  }

  costBetween(opts = {}) {
    return this.repo.costBetween(opts)
  }

  keyUsageStats(opts = {}) {
    return this.repo.keyUsageStats(opts)
  }

  /** Windowed SLA / QPS / TTFT snapshot for overview + log analysis. */
  windowStats(opts = {}) {
    return this.repo.windowStats(opts)
  }

  async _windowStatsPgAsync(pool, { since = null, until = null, owner_user_id = null } = {}) {
    const condParts = []
    const params = []
    const sinceIso = since ? new Date(since).toISOString() : null
    const untilIso = until ? new Date(until).toISOString() : null
    const ownerId = owner_user_id != null ? String(owner_user_id).trim() : ''
    if (sinceIso) {
      params.push(sinceIso)
      condParts.push(`created_at >= $${params.length}`)
    }
    if (untilIso) {
      params.push(untilIso)
      condParts.push(`created_at <= $${params.length}`)
    }
    if (ownerId) {
      const own = ownerPredPg(ownerId, params.length + 1)
      condParts.push(own.sql)
      params.push(...own.params)
    }
    const where = condParts.length ? `WHERE ${condParts.join(' AND ')}` : ''
    const errWhere = condParts.length ? `WHERE ${condParts.join(' AND ')} AND ${ERROR_PRED}` : `WHERE ${ERROR_PRED}`
    const authWhere = condParts.length
      ? `WHERE ${condParts.join(' AND ')} AND ${PG_INGRESS_AUTH_SQL}`
      : `WHERE ${PG_INGRESS_AUTH_SQL}`

    const attConds = []
    const attParams = []
    if (sinceIso) {
      attParams.push(sinceIso)
      attConds.push(`started_at >= $${attParams.length}`)
    }
    if (untilIso) {
      attParams.push(untilIso)
      attConds.push(`started_at <= $${attParams.length}`)
    }
    if (ownerId) {
      const ATTEMPT_SUBQUERY_PAD_MS = 3_600_000
      const subParts = []
      if (sinceIso) {
        const paddedSince = new Date(Date.parse(sinceIso) - ATTEMPT_SUBQUERY_PAD_MS).toISOString()
        attParams.push(paddedSince)
        subParts.push(`created_at >= $${attParams.length}`)
      }
      if (untilIso) {
        const paddedUntil = new Date(Date.parse(untilIso) + ATTEMPT_SUBQUERY_PAD_MS).toISOString()
        attParams.push(paddedUntil)
        subParts.push(`created_at <= $${attParams.length}`)
      }
      const ownAtt = ownerPredPg(ownerId, attParams.length + 1)
      subParts.push(ownAtt.sql)
      attParams.push(...ownAtt.params)
      attConds.push(`request_id IN (SELECT request_id FROM usage_logs WHERE ${subParts.join(' AND ')})`)
    }
    const attWhere = attConds.length ? `WHERE ${attConds.join(' AND ')}` : ''

    const [countsRes, minuteRes, byModelRes, stickyRes, errorRowsRes, ingressRes] = await Promise.all([
      pool.query(
        `SELECT
          COUNT(*)::bigint AS requests,
          COALESCE(SUM(CASE WHEN ${SLA_SUCCESS_PRED} THEN 1 ELSE 0 END), 0)::bigint AS success,
          COALESCE(SUM(CASE WHEN ${SLA_ERROR_PRED} THEN 1 ELSE 0 END), 0)::bigint AS errors,
          COALESCE(SUM(CASE WHEN status = 429 THEN 1 ELSE 0 END), 0)::bigint AS status_429,
          COALESCE(SUM(CASE WHEN status = 529 THEN 1 ELSE 0 END), 0)::bigint AS status_529,
          COALESCE(SUM(CASE WHEN status = 503 THEN 1 ELSE 0 END), 0)::bigint AS status_503,
          COALESCE(SUM(CASE WHEN stream = 1 THEN 1 ELSE 0 END), 0)::bigint AS stream_requests,
          COALESCE(SUM(CASE WHEN first_token_ms IS NOT NULL THEN 1 ELSE 0 END), 0)::bigint AS ttft_samples,
          COALESCE(SUM(input_tokens), 0)::bigint AS input_tokens,
          COALESCE(SUM(output_tokens), 0)::bigint AS output_tokens,
          COALESCE(SUM(cache_read_tokens), 0)::bigint AS cache_read_tokens,
          COALESCE(SUM(cache_creation_tokens), 0)::bigint AS cache_creation_tokens,
          COALESCE(SUM(${PG_PROMPT_TOKENS_SQL}), 0)::bigint AS prompt_tokens,
          COALESCE(SUM(total_cost), 0)::double precision AS total_cost,
          COUNT(duration_ms)::bigint AS dur_samples,
          AVG(duration_ms) AS dur_avg,
          MAX(duration_ms) AS dur_max,
          PERCENTILE_CONT(ARRAY[0.5, 0.9, 0.95, 0.99]) WITHIN GROUP (ORDER BY duration_ms) FILTER (WHERE duration_ms IS NOT NULL) AS dur_percentiles,
          COUNT(first_token_ms)::bigint AS ttft_count,
          AVG(first_token_ms) AS ttft_avg,
          MAX(first_token_ms) AS ttft_max,
          PERCENTILE_CONT(ARRAY[0.5, 0.9, 0.95, 0.99]) WITHIN GROUP (ORDER BY first_token_ms) FILTER (WHERE first_token_ms IS NOT NULL) AS ttft_percentiles
        FROM usage_logs ${where}`,
        params,
      ),
      pool.query(
        `SELECT SUBSTR(created_at, 1, 16) AS minute,
                COUNT(*)::bigint AS requests,
                COALESCE(SUM(${PG_TOTAL_TOKENS_SQL}), 0)::bigint AS tokens
         FROM usage_logs ${where}
         GROUP BY 1
         ORDER BY 1 ASC`,
        params,
      ),
      pool.query(
        `SELECT COALESCE(NULLIF(upstream_model, ''), NULLIF(model, ''), '—') AS model,
                COUNT(*)::bigint AS requests,
                COALESCE(SUM(CASE WHEN ${SLA_ERROR_PRED} THEN 1 ELSE 0 END), 0)::bigint AS errors,
                COALESCE(SUM(CASE WHEN first_token_ms IS NOT NULL THEN 1 ELSE 0 END), 0)::bigint AS ttft_samples,
                CAST(AVG(first_token_ms) AS INTEGER) AS avg_first_token_ms,
                CAST(AVG(duration_ms) AS INTEGER) AS avg_duration_ms
         FROM usage_logs ${where}
         GROUP BY 1
         ORDER BY requests DESC
         LIMIT 12`,
        params,
      ),
      pool
        .query(`SELECT selection_reason, COUNT(*)::bigint AS n FROM request_attempts ${attWhere} GROUP BY 1`, attParams)
        .catch(() => ({ rows: [] })),
      pool
        .query(
          `SELECT created_at AS ts, request_id, status, error_code, error_message, model, upstream_model, vm_id, ip_address AS ip, api_key_presented
           FROM usage_logs ${errWhere}
           ORDER BY created_at DESC, id DESC
           LIMIT 2000`,
          params,
        )
        .catch(() => ({ rows: [] })),
      pool
        .query(
          `SELECT COALESCE(api_key_presented, '') AS api_key_presented,
                  COALESCE(ip_address, '') AS ip,
                  COUNT(*)::bigint AS count,
                  MAX(created_at) AS last_ts,
                  MAX(error_code) AS error_code
           FROM usage_logs ${authWhere}
           GROUP BY 1, 2
           ORDER BY count DESC
           LIMIT 40`,
          params,
        )
        .catch(() => ({ rows: [] })),
    ])

    const counts = countsRes?.rows?.[0] || {}
    const requests = Number(counts.requests || 0)
    const success = Number(counts.success || 0)
    const errors = Number(counts.errors || 0)
    const inputTokens = Number(counts.input_tokens || 0)
    const outputTokens = Number(counts.output_tokens || 0)
    const cacheRead = Number(counts.cache_read_tokens || 0)
    const cacheWrite = Number(counts.cache_creation_tokens || 0)
    const cache = cacheHitStats({
      input_tokens: inputTokens,
      cache_read_tokens: cacheRead,
      cache_creation_tokens: cacheWrite,
      prompt_tokens: Number(counts.prompt_tokens || 0),
    })
    const tokens = inputTokens + outputTokens + cacheRead + cacheWrite

    const startMs = sinceIso ? Date.parse(sinceIso) : null
    const endMs = untilIso ? Date.parse(untilIso) : Date.now()
    const windowSeconds =
      Number.isFinite(startMs) && Number.isFinite(endMs) ? Math.max(1, (endMs - startMs) / 1000) : Math.max(1, requests)

    const minuteRows = minuteRes?.rows || []
    let peakReq = 0
    let peakTok = 0
    for (const r of minuteRows) {
      const rq = Number(r.requests || 0)
      const tk = Number(r.tokens || 0)
      if (rq > peakReq) peakReq = rq
      if (tk > peakTok) peakTok = tk
    }
    const lastMinute = minuteRows.length ? minuteRows[minuteRows.length - 1] : null

    const roundOrNull = (v) => (v == null || !Number.isFinite(Number(v)) ? null : Math.round(Number(v)))
    const extractPercentiles = (arr, p50, p90, p95, p99) => {
      if (Array.isArray(arr)) return [arr[0], arr[1], arr[2], arr[3]]
      if (typeof arr === 'string' && arr.startsWith('{') && arr.endsWith('}')) {
        const parts = arr
          .slice(1, -1)
          .split(',')
          .map((s) => (s === 'NULL' || s === '' ? null : Number(s)))
        return [parts[0], parts[1], parts[2], parts[3]]
      }
      return [p50, p90, p95, p99]
    }
    const buildLatency = (samples, avg, max, [p50, p90, p95, p99]) => {
      const n = Number(samples || 0)
      if (!n) return { samples: 0, p50_ms: null, p90_ms: null, p95_ms: null, p99_ms: null, avg_ms: null, max_ms: null }
      return {
        samples: n,
        p50_ms: roundOrNull(p50),
        p90_ms: roundOrNull(p90),
        p95_ms: roundOrNull(p95),
        p99_ms: roundOrNull(p99),
        avg_ms: roundOrNull(avg),
        max_ms: roundOrNull(max),
      }
    }

    let selections = 0
    let hits = 0
    for (const row of stickyRes?.rows || []) {
      const n = Number(row.n || 0)
      selections += n
      if (isStickySelectionReason(row.selection_reason)) hits += n
    }

    const ingressHits = (ingressRes?.rows || []).map((row) => ({
      api_key_presented: row.api_key_presented || '',
      ip: row.ip || '',
      count: Number(row.count || 0),
      last_ts: row.last_ts || null,
      error_code: row.error_code || null,
    }))

    const errorRows = errorRowsRes?.rows || []
    let errorSlotMap = null
    if (errorRows.length) {
      const vmIds = [...new Set(errorRows.map((r) => r?.vm_id).filter(Boolean))]
      if (vmIds.length) {
        errorSlotMap = await listSlotIdentitiesByIdsPgAsync(pool, vmIds).catch(() => null)
      }
    }

    return {
      since: sinceIso,
      until: untilIso || new Date().toISOString(),
      window_seconds: Math.round(windowSeconds),
      requests,
      success,
      errors,
      sla: requests ? success / requests : 1,
      error_rate: requests ? errors / requests : 0,
      status_429: Number(counts.status_429 || 0),
      status_529: Number(counts.status_529 || 0),
      status_503: Number(counts.status_503 || 0),
      stream_requests: Number(counts.stream_requests || 0),
      input_tokens: inputTokens,
      output_tokens: outputTokens,
      cache_read_tokens: cacheRead,
      cache_creation_tokens: cacheWrite,
      prompt_tokens: cache.prompt_tokens,
      cache_hit_rate: cache.cache_hit_rate,
      sticky: { selections, hits, rate: selections > 0 ? hits / selections : null },
      total_cost: Number(counts.total_cost || 0),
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
      duration: buildLatency(
        counts.dur_samples,
        counts.dur_avg,
        counts.dur_max,
        extractPercentiles(counts.dur_percentiles, counts.dur_p50, counts.dur_p90, counts.dur_p95, counts.dur_p99),
      ),
      ttft: buildLatency(
        counts.ttft_count,
        counts.ttft_avg,
        counts.ttft_max,
        extractPercentiles(counts.ttft_percentiles, counts.ttft_p50, counts.ttft_p90, counts.ttft_p95, counts.ttft_p99),
      ),
      by_model: (byModelRes?.rows || []).map((r) => ({
        model: r.model,
        requests: Number(r.requests || 0),
        errors: Number(r.errors || 0),
        ttft_samples: Number(r.ttft_samples || 0),
        avg_first_token_ms: r.avg_first_token_ms == null ? null : Number(r.avg_first_token_ms),
        avg_duration_ms: r.avg_duration_ms == null ? null : Number(r.avg_duration_ms),
      })),
      error_collection: {
        ...collectErrors(errorRows, { slotMap: errorSlotMap }),
        ingress_hits: ingressHits,
      },
    }
  }

  /**
   * Async windowed operational stats backed by short SWR (5s fresh / 15s hard TTL,
   * 10s aligned time buckets). Runs natively async via `pgPool` (in-DB percentiles)
   * on PostgreSQL or via off-main-thread `usageRead` on SQLite.
   */
  async windowStatsAsync({ since = null, until = null, owner_user_id = null, bypass = false, useCache = true } = {}) {
    const queryOpts = { since, until, owner_user_id }
    const load = async () => {
      const pool = this._resolvePgPool()
      if (this.db?.engine === 'postgres' && pool && typeof pool.query === 'function') {
        return this._windowStatsPgAsync(pool, { since, until, owner_user_id })
      }
      if (this._canUseReadPool()) {
        try {
          return await usageRead({ kind: 'repo', method: 'windowStats', args: [queryOpts] })
        } catch {}
      }
      return this.repo.windowStats(queryOpts)
    }

    const dashboard = useCache && this._canUseSharedDashboardCache() ? this._getCache()?.dashboard : null
    if (dashboard && typeof dashboard.getOrSetSWR === 'function') {
      const bucketOf = (iso) => {
        if (!iso) return 'none'
        const ms = Date.parse(iso)
        return Number.isFinite(ms) ? String(Math.floor(ms / WINDOW_STATS_BUCKET_MS)) : String(iso)
      }
      return dashboard.getOrSetSWR(
        'ops-window',
        {
          scope: this._dashboardCacheScope(),
          owner: owner_user_id ? String(owner_user_id).trim() : '__all__',
          since: bucketOf(since),
          until: bucketOf(until),
          muted: this.mutedErrorClasses,
        },
        load,
        {
          freshTtlMs: WINDOW_STATS_SWR_FRESH_TTL_MS,
          ttlMs: WINDOW_STATS_SWR_HARD_TTL_MS,
          bypass,
        },
      )
    }
    return load()
  }

  protocolEntryStats(opts = {}) {
    return this.repo.protocolEntryStats(opts)
  }

  async protocolEntryStatsAsync(opts = {}) {
    return this.repo.protocolEntryStatsAsync(opts)
  }

  listDebug({
    limit = 20,
    exclude_error_class = null,
    include_muted = false,
    error_class = null,
    owner_user_id = null,
  } = {}) {
    const exclude = this._mutedExclude({ exclude_error_class, include_muted, error_class })
    const n = Math.max(1, Math.min(100, Number(limit) || 20))
    const pool = this.repo.listDebug({ limit: exclude ? Math.min(200, n * 15) : n, owner_user_id })
    const items = error_class ? pool.filter((row) => row.error_class === error_class) : this._dropMuted(pool, exclude)
    return items.slice(0, n)
  }

  getDebug(requestId, { owner_user_id = null } = {}) {
    if (!requestId) return null
    const rec = this.repo.getDebug(requestId) || this.repo.getByRequestId(requestId)
    if (!rec) return null
    if (owner_user_id && !this.repo.belongsToOwner(requestId, owner_user_id)) return null
    return rec
  }

  snapshot() {
    const pgWriter = this._activePgLogWriter()
    return {
      mode: this.mode,
      retain_days: this.retainDays,
      debug_retain_days: this.debugRetainDays,
      max_mb: this.maxMb,
      muted_error_classes: this.mutedErrorClasses.slice(),
      recent_normal: this._recentNormalCount,
      backend: 'postgres',
      jsonl_mirror: this.jsonlMirror,
      total_rows: this._snapshotTotalRows(),
      inflight_count: this._snapshotInflightCount(),
      pg_log_writer: pgWriter ? pgWriter.stats() : null,
    }
  }

  _runAsyncCleanup(runner) {
    if (this._cleanupInFlight) return this._cleanupInFlight
    const task = (async () => {
      try {
        const result = await runner()
        this._invalidateTotalRowsCache()
        if (result && !result.skipped) {
          if (result.usage_logs > 0) this.repo.invalidateBillingCache?.()
          if (result.usage_logs > 0 || result.request_log_debug > 0 || result.request_attempts > 0) {
            await this._getCache()
              ?.dashboard?.invalidateNamespaces?.(CLEANUP_INVALIDATE_NAMESPACES)
              .catch(() => {})
          }
        }
        this._cleanupLegacyFiles(this.retainDays, this.root)
        this._cleanupLegacyFiles(this.debugRetainDays, path.join(this.root, 'debug'))
        await this._cleanupEvidenceAsync()
        return result
      } catch (err) {
        console.warn('[request-log] async retention cleanup failed:', err?.message || err)
        return null
      } finally {
        this._cleanupInFlight = null
      }
    })()
    this._cleanupInFlight = task
    return task
  }

  /**
   * Retention: delete rows older than retain windows, then enforce max_mb.
   * Runs non-blocking ctid-batched cleanup on PostgreSQL when an async pool is available.
   */
  cleanup() {
    const opts = {
      retainDays: this.retainDays,
      debugRetainDays: this.debugRetainDays,
      maxBytes: this.maxMb > 0 ? this.maxMb * 1024 * 1024 : 0,
    }
    this._invalidateTotalRowsCache()

    const pool = this._resolvePgPool()
    if (pool && typeof pool.query === 'function') {
      return this._runAsyncCleanup(() => runRetentionCleanupAsync(pool, opts))
    }

    const attemptsCutoff = new Date(Date.now() - Math.max(1, Number(this.retainDays) || 7) * 86400_000).toISOString()

    let result = null
    try {
      result = this.repo.cleanup(opts)
    } catch {}
    let attemptsDeleted = 0
    try {
      attemptsDeleted = Number(
        this.db.prepare('DELETE FROM request_attempts WHERE started_at < ?').run(attemptsCutoff).changes || 0,
      )
    } catch {}
    if (result && typeof result === 'object') {
      result = { ...result, request_attempts: attemptsDeleted }
    }
    if (result && (result.usage_logs > 0 || result.request_log_debug > 0 || attemptsDeleted > 0)) {
      this._getCache()
        ?.dashboard?.invalidateNamespaces?.(CLEANUP_INVALIDATE_NAMESPACES)
        .catch(() => {})
    }
    this._cleanupLegacyFiles(this.retainDays, this.root)
    this._cleanupLegacyFiles(this.debugRetainDays, path.join(this.root, 'debug'))
    this._cleanupEvidence()
    return result
  }

  _cleanupEvidence() {
    try {
      this._evidenceStore?.cleanup?.()
    } catch {}
  }

  async _cleanupEvidenceAsync() {
    try {
      if (typeof this._evidenceStore?.cleanupAsync === 'function') {
        await this._evidenceStore.cleanupAsync()
      } else {
        this._evidenceStore?.cleanup?.()
      }
    } catch {}
  }

  startCleanupScheduler({ intervalMs = CLEANUP_INTERVAL_MS } = {}) {
    this.stopCleanupScheduler()
    const ms = Math.max(60_000, Number(intervalMs) || CLEANUP_INTERVAL_MS)
    const run = () => {
      try {
        Promise.resolve(this.cleanup()).catch(() => {})
      } catch {}
    }
    this._cleanupTimer = setInterval(run, ms)
    if (typeof this._cleanupTimer.unref === 'function') this._cleanupTimer.unref()
  }

  stopCleanupScheduler() {
    clearInterval(this._cleanupTimer)
    this._cleanupTimer = null
  }

  _cleanupLegacyFiles(days, dir) {
    const cutoff = Date.now() - days * 86400_000
    try {
      if (!fs.existsSync(dir)) return
      for (const name of fs.readdirSync(dir)) {
        if (!/^\d{4}-\d{2}-\d{2}/.test(name)) continue
        const dayMs = Date.parse(name.slice(0, 10) + 'T00:00:00Z')
        if (!Number.isFinite(dayMs) || dayMs >= cutoff) continue
        fs.rmSync(path.join(dir, name), { recursive: true, force: true })
      }
    } catch {}
  }
}

const EXPORT_COLUMNS = [
  'ts',
  'request_id',
  'method',
  'path',
  'protocol',
  'status',
  'final_state',
  'via',
  'attempt_count',
  'error_class',
  'error_code',
  'error_message',
  'error_label',
  'upstream_type',
  'error_details',
  'model',
  'vm_id',
  'vm_code',
  'account_email',
  'ip',
  'api_key_presented',
  'duration_ms',
  'first_token_ms',
  'first_byte_ms',
  'generation_ms',
  'input_tokens',
  'output_tokens',
  'cache_read_tokens',
  'cache_creation_tokens',
  'total_cost',
  'actual_cost',
  'api_key_id',
  'api_key_kind',
]

function csvCell(v) {
  if (v == null || v === '') return ''
  const s = typeof v === 'object' ? JSON.stringify(v) : String(v)
  return /[",\n\r]/.test(s) ? `"${s.replace(/"/g, '""')}"` : s
}

export function logsToCsv(items = []) {
  const header = EXPORT_COLUMNS.join(',')
  const rows = items.map((row) => EXPORT_COLUMNS.map((k) => csvCell(row[k])).join(','))
  return [header, ...rows].join('\n') + (items.length ? '\n' : '')
}

export function logsToJsonl(items = []) {
  return (
    items
      .map((row) => {
        const out = {}
        for (const k of EXPORT_COLUMNS) out[k] = row[k] ?? null
        return JSON.stringify(out)
      })
      .join('\n') + (items.length ? '\n' : '')
  )
}

/**
 * Single-fire response log persister shared across HTTP handlers.
 *
 * Persists via `fn` on `res` `'finish'`, and on normal handler exit (`!threw`)
 * closes the post-`res.end()` close-before-`finish` race (e.g. a relay tearing
 * down the socket right after reading the terminal SSE frame):
 * - if `res` is already destroyed/closed/finished (or lacks event hooks after
 *   `res.end()`), persists immediately;
 * - if `res.writableEnded` is true while flushing, detaches `requestLog`'s
 *   close-abort lifecycle hook and prepends a once `'close'` fallback so
 *   `requestLog.finish()` wins over `abort()` without transiently wiping live state;
 * - otherwise (handler threw or exited without ending an open response), aborts
 *   live tracking via `requestLog.abort(logCtx)`.
 */
export function bindResponseLogPersistence(res, fn, { requestLog = null, logCtx = null } = {}) {
  let settled = false
  let finishBound = false
  let closeBound = false
  const hasFinishHook = typeof res?.once === 'function' || typeof res?.on === 'function'

  const detachListener = (event, listener) => {
    try {
      if (typeof res?.off === 'function') res.off(event, listener)
      else if (typeof res?.removeListener === 'function') res.removeListener(event, listener)
    } catch {}
  }

  const onFinish = () => {
    persist()
  }

  const onClose = () => {
    persist()
  }

  const detachListeners = () => {
    if (finishBound) {
      finishBound = false
      detachListener('finish', onFinish)
    }
    if (closeBound) {
      closeBound = false
      detachListener('close', onClose)
    }
  }

  const persist = (...args) => {
    if (settled) return false
    settled = true
    detachListeners()
    fn(...args)
    return true
  }

  if (typeof res?.on === 'function') {
    finishBound = true
    res.on('finish', onFinish)
  } else if (typeof res?.once === 'function') {
    finishBound = true
    res.once('finish', onFinish)
  }

  const armCloseFallback = () => {
    if (settled || closeBound) return
    requestLog?._detachLifecycle?.(logCtx)
    if (typeof res?.prependOnceListener === 'function') {
      closeBound = true
      res.prependOnceListener('close', onClose)
    } else if (typeof res?.once === 'function') {
      closeBound = true
      res.once('close', onClose)
    } else if (typeof res?.on === 'function') {
      closeBound = true
      res.on('close', onClose)
    }
  }

  const settleOnExit = ({ threw = false } = {}) => {
    if (settled) return 'settled'
    if (threw) {
      detachListeners()
      if (logCtx && !logCtx._liveSettled) requestLog?.abort?.(logCtx)
      return 'aborted'
    }
    if (res?.destroyed || res?.closed || res?.writableFinished) {
      persist()
      return 'persisted'
    }
    if (res?.writableEnded) {
      if (!hasFinishHook) {
        persist()
        return 'persisted'
      }
      armCloseFallback()
      return 'armed'
    }
    if (logCtx && !logCtx._liveSettled) requestLog?.abort?.(logCtx)
    return 'aborted'
  }

  return {
    persist,
    settleOnExit,
    hasFinishHook,
    get settled() {
      return settled
    },
  }
}

export { summarizeBody, redactHeaders, clampBody, DEFAULT_RETAIN_DAYS, DEFAULT_DEBUG_RETAIN_DAYS, DEFAULT_MAX_MB }
