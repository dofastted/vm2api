/**
 * Structured error taxonomy for KIN gateway.
 * Every error response:
 * {
 *   error: {
 *     type: string,      // high-level category
 *     code: string,      // machine-readable code
 *     message: string,   // human-readable
 *     param?: string,    // which field failed
 *     details?: object,  // optional context
 *     request_id?: string
 *   }
 * }
 */

export const ErrorType = {
  AUTH: 'authentication_error',
  PERMISSION: 'permission_error',
  POLICY: 'policy_blocked',
  INVALID_REQUEST: 'invalid_request_error',
  NOT_FOUND: 'not_found_error',
  RATE_LIMIT: 'rate_limit_error',
  QUOTA: 'quota_error',
  UPSTREAM: 'upstream_error',
  API: 'api_error',
  OVERLOADED: 'overloaded_error',
  TIMEOUT: 'timeout_error',
  PROTOCOL: 'protocol_error',
}

export const ErrorCode = {
  // auth
  INVALID_API_KEY: 'invalid_api_key',
  MISSING_API_KEY: 'missing_api_key',
  // body
  INVALID_JSON: 'invalid_json',
  BODY_TOO_LARGE: 'body_too_large',
  IMAGE_TOO_LARGE: 'image_too_large',
  EMPTY_BODY: 'empty_body',
  MISSING_FIELD: 'missing_field',
  INVALID_FIELD: 'invalid_field',
  INVALID_MESSAGES: 'invalid_messages',
  INVALID_CONTENT: 'invalid_content',
  // model
  MODEL_REQUIRED: 'model_required',
  MODEL_NOT_SUPPORTED: 'model_not_supported',
  // quota / rate
  GATEWAY_RATE_LIMIT: 'gateway_rate_limit',
  QUOTA_5H_SAFETY: 'quota_5h_safety',
  QUOTA_7D_SAFETY: 'quota_7d_safety',
  QUOTA_GUARD_REQUEST_TOO_LARGE: 'quota_guard_request_too_large',
  CONCURRENCY_LIMIT: 'concurrency_limit',
  API_KEY_DISABLED: 'api_key_disabled',
  API_KEY_EXPIRED: 'api_key_expired',
  API_KEY_QUOTA_EXHAUSTED: 'api_key_quota_exhausted',
  API_KEY_RATE_LIMIT: 'api_key_rate_limit',
  API_KEY_CONCURRENCY_LIMIT: 'api_key_concurrency_limit',
  API_KEY_MODEL_NOT_ALLOWED: 'api_key_model_not_allowed',
  KEY_GROUP_MISMATCH: 'key_group_mismatch',
  VM_POOL_UNAVAILABLE: 'vm_pool_unavailable',
  API_BACKEND_FORBIDDEN: 'api_backend_forbidden',
  CLAUDE_CODE_ONLY: 'claude_code_only',
  CLIENT_BLOCKED: 'client_blocked',
  // upstream
  UPSTREAM_AUTH: 'upstream_auth_error',
  UPSTREAM_RATE_LIMIT: 'upstream_rate_limit',
  UPSTREAM_INVALID: 'upstream_invalid_request',
  UPSTREAM_OVERLOADED: 'upstream_overloaded',
  UPSTREAM_TIMEOUT: 'upstream_timeout',
  REQUEST_QUARANTINED: 'request_quarantined',
  REQUEST_TOO_LARGE_FOR_SLOT: 'request_too_large_for_slot',
  UPSTREAM_ERROR: 'upstream_error',
  UPSTREAM_NETWORK: 'upstream_network_error',
  UPSTREAM_STREAM_INTERRUPTED: 'upstream_stream_interrupted',
  UPSTREAM_EMPTY_STREAM: 'upstream_empty_stream',
  CLI_ERROR: 'cli_error',
  KERNEL_UNAVAILABLE: 'kernel_unavailable',
  WRAP_CONNECTION_ERROR: 'wrap_connection_error',
  SLOT_OAUTH_UNAVAILABLE: 'slot_oauth_unavailable',
  CLUSTER_SLOT_RECONNECTING: 'cluster_slot_reconnecting',
  CLUSTER_DELIVERY_UNCONFIRMED: 'cluster_delivery_unconfirmed',
  KERNEL_ERROR: 'kernel_error',
  CONTINUATION_STORAGE_ERROR: 'continuation_storage_error',
  TOOL_GRANT_STORAGE_ERROR: 'tool_grant_storage_error',
  STORAGE_UNAVAILABLE: 'storage_unavailable',
  RUNTIME_QUEUE_FULL: 'runtime_queue_full',
  RUNTIME_QUEUE_TIMEOUT: 'runtime_queue_timeout',
  SLOT_BUSY: 'slot_busy',
  WORKER_PROCESS_EXIT: 'worker_process_exit',
  PROVIDER_OVERLOADED: 'provider_overloaded',
  UPSTREAM_SERVER_ERROR: 'upstream_server_error',
  NO_AVAILABLE_ACCOUNT: 'no_available_account',
  SCHEDULER_UNAVAILABLE: 'scheduler_unavailable',
  FABLE_REQUIRES_MAX: 'fable_requires_max',
  DAILY_SESSION_LIMIT: 'daily_session_limit',
  NATIVE_HANDOFF_MISSING: 'native_handoff_missing',
  NATIVE_HANDOFF_INVALID: 'native_handoff_invalid',
  NATIVE_HANDOFF_CONFLICT: 'native_handoff_conflict',
  NATIVE_HANDOFF_INCOMPLETE: 'native_handoff_incomplete',

  INCOMPLETE_RESPONSE: 'incomplete_response',
  CLIENT_CANCELLED: 'client_cancelled',
  // protocol
  PROTOCOL_UNSUPPORTED: 'protocol_unsupported',
  CONVERT_FAILED: 'convert_failed',
  HEALTH_UNAVAILABLE: 'health_unavailable',
  // policy
  DISTILL_BLOCKED: 'distill_blocked',
  REFUSAL_GUARD: 'refusal_guard',
  CONTENT_FILTER_REFUSAL: 'content_filter_refusal',
  THIRD_PARTY_CLIENT: 'third_party_client',
  POLICY_BLOCKED: 'policy_blocked',
  // resource
  VM_NOT_FOUND: 'vm_not_found',
  NOT_FOUND: 'not_found',
  OAUTH_NEED_REIMPORT: 'oauth_need_reimport',
  OAUTH_REFRESH_FAILED: 'oauth_refresh_failed',
  COUNT_TOKENS_UNSUPPORTED: 'count_tokens_unsupported',
  USAGE_UNSUPPORTED: 'usage_unsupported',
  // pool — client-facing only; internal codes stay on the log bag
  POOL_OVERLOADED: 'pool_overloaded',
  POOL_UNAVAILABLE: 'pool_unavailable',
}

/**
 * Real causes the slot kernel / cli-node report for a failed hop, with the
 * client status. A hop that ends on one of these is that error, never a
 * generic `incomplete_response`.
 */
export const KERNEL_FAILURE_STATUS = Object.freeze({
  [ErrorCode.UPSTREAM_NETWORK]: 502,
  [ErrorCode.UPSTREAM_ERROR]: 502,
  [ErrorCode.UPSTREAM_STREAM_INTERRUPTED]: 502,
  [ErrorCode.UPSTREAM_EMPTY_STREAM]: 502,
  [ErrorCode.CLI_ERROR]: 502,
  [ErrorCode.KERNEL_ERROR]: 502,
  [ErrorCode.KERNEL_UNAVAILABLE]: 503,
  [ErrorCode.CLUSTER_SLOT_RECONNECTING]: 503,
  [ErrorCode.CLUSTER_DELIVERY_UNCONFIRMED]: 502,
  [ErrorCode.NATIVE_HANDOFF_MISSING]: 502,
  [ErrorCode.NATIVE_HANDOFF_INVALID]: 502,
  [ErrorCode.NATIVE_HANDOFF_CONFLICT]: 502,
  [ErrorCode.NATIVE_HANDOFF_INCOMPLETE]: 502,
})

export const CLIENT_POOL_BUSY_MESSAGE = '号池负载过高，稍后再试'
export const CLIENT_POOL_UNAVAILABLE_MESSAGE = '号池当前没有可用账号'
export const CLIENT_POOL_RATE_LIMITED_MESSAGE = '号池账号均被上游限流，稍后再试'
export const CLIENT_POOL_FABLE_RATE_LIMITED_MESSAGE = '号池中暂无可用 Fable 额度，请等待额度重置'
export const CLIENT_OVERLOAD_429_MESSAGE = '负载过高稍后重试'
export const CRAG_LICENSE_INVALID_RETRY_DELAY_MS = 5_000

const CRAG_LICENSE_CODE_RE =
  /^license_(required|expired|not_yet_valid|invalid|binding_mismatch|unconfigured|crag_host_over_quota|crag_host_usage_unverified|crag_kvm_sync_failed|crag_slot_sync_failed)$/
const CRAG_LICENSE_INVALID_MESSAGE_RE = /the license or encrypted package is invalid/i

/**
 * Extract a CRAG license error code from either `error.code`, `error.type` (CRAG wire format),
 * or the canonical `LicenseError::Invalid` message.
 */
export function extractCragLicenseCode(body) {
  if (!body || typeof body !== 'object') return null
  const err = body.error && typeof body.error === 'object' ? body.error : null
  for (const candidate of [err?.code, err?.type, body.code]) {
    if (typeof candidate === 'string') {
      const trimmed = candidate.trim()
      if (CRAG_LICENSE_CODE_RE.test(trimmed)) return trimmed
    }
  }
  const msg =
    (typeof err?.message === 'string' && err.message) ||
    (typeof body.error === 'string' && body.error) ||
    (typeof body.message === 'string' && body.message) ||
    (typeof body.raw === 'string' && body.raw) ||
    ''
  if (CRAG_LICENSE_INVALID_MESSAGE_RE.test(msg)) return 'license_invalid'
  return null
}

/** Whether a hop result failed with CRAG `license_invalid`. */
export function isCragLicenseInvalidResult(result) {
  if (!result || result.ok === true) return false
  return extractCragLicenseCode(result.body) === 'license_invalid'
}

/** Resolve retry backoff (ms) after a `license_invalid` resync (default 5000ms, clamped to [0, 30000]). */
export function resolveLicenseInvalidRetryDelayMs({ licenseInvalidRetryDelayMs, routing } = {}) {
  const raw = licenseInvalidRetryDelayMs ?? routing?.inference?.license_invalid_retry_delay_ms
  if (raw == null || raw === '') return CRAG_LICENSE_INVALID_RETRY_DELAY_MS
  const n = Number(raw)
  if (!Number.isFinite(n) || n < 0) return CRAG_LICENSE_INVALID_RETRY_DELAY_MS
  return Math.min(30_000, Math.round(n))
}

/** Abort-aware sleep helper returning `true` if the full delay elapsed and `false` if aborted. */
export function sleepWithAbort(ms, signal = null) {
  const delay = Math.max(0, Number(ms) || 0)
  if (signal?.aborted) return Promise.resolve(false)
  if (delay <= 0) return Promise.resolve(true)
  return new Promise((resolve) => {
    const onAbort = () => {
      clearTimeout(timer)
      resolve(false)
    }
    const timer = setTimeout(() => {
      signal?.removeEventListener?.('abort', onAbort)
      resolve(true)
    }, delay)
    // Deliberately not unref()'d: this backoff is awaited inside a request, and an unref'd timer
    // lets the process drop the wait when nothing else holds the event loop open.
    signal?.addEventListener?.('abort', onAbort, { once: true })
  })
}

/**
 * Capacity: every eligible seat stayed busy until the bounded wait ran out, the
 * pool queue was full, or every account sits in an upstream-529 overload cooldown.
 */
const POOL_OVERLOADED_CODES = new Set([
  'pool_overloaded',
  'pool_wait_queue_full',
  'pool_queue_timeout',
  'pool_overload_cooldown',
])
/** Every account sits in an upstream-429 rate-limit cooldown: the caller hits the provider's limit. */
const POOL_RATE_LIMITED_CODES = new Set(['pool_rate_limited'])
/** Nothing eligible to wait for: configuration, quota, credentials, or model gates. */
const POOL_UNAVAILABLE_CODES = new Set([
  ErrorCode.POOL_UNAVAILABLE,
  ErrorCode.SLOT_OAUTH_UNAVAILABLE,
  'pool_exhausted',
  'account_pool_exhausted',
  'api_pool_exhausted',
  'no_available_accounts',
  'no_eligible_accounts',
])

export function isClaudeSlotOAuthError(body) {
  if (!body?.error && body?.type !== 'error') return false
  const error = body.error
  if (
    [body.code, error?.code, error?.upstream_code].some(
      (code) => code === 'NO_ACCOUNT' || code === ErrorCode.SLOT_OAUTH_UNAVAILABLE,
    )
  ) {
    return true
  }
  const message = typeof error === 'string' ? error : error?.message || body.message
  return typeof message === 'string' && /\bNo signed-in Claude account found\b/i.test(message)
}

const POOL_CAPACITY_MESSAGE = /no eligible|no ready api|account pool|号池没有|无可用账号|eligible claude/i
const WRAP_CONNECTION_MESSAGE = /provider error:.*connection error/i
const USAGE_POLICY_MESSAGE =
  /usage policy|legal\/aup|unable to respond to this request|violate our usage|content_filter_refusal/i
// Anthropic bills a non-Claude-Code client against extra usage and refuses it
// when the seat has none. A client/billing rejection, not a content refusal.
const THIRD_PARTY_CLIENT_MESSAGE = /third[-\s]?party apps now draw from|no third[-\s]?party apps(?:\s+are)?\s+allowed/i

export function isWrapConnectionError(message = '') {
  return WRAP_CONNECTION_MESSAGE.test(String(message || ''))
}

/** Usage Policy text the upstream will not answer for this prompt. */
export function isUsagePolicyErrorMessage(message = '') {
  return USAGE_POLICY_MESSAGE.test(String(message || ''))
}

/** "Third-party apps now draw from your extra usage": the caller is not Claude Code. */
export function isThirdPartyClientMessage(message = '') {
  const text = String(message || '')
  return THIRD_PARTY_CLIENT_MESSAGE.test(text) && !USAGE_POLICY_MESSAGE.test(text)
}

export const THIRD_PARTY_CLIENT_CLIENT_MESSAGE =
  '上游将此请求识别为第三方客户端调用，不按订阅额度计费，已拒绝。这不是内容拒答；原样重试会得到同样结果。'

export const IMAGE_TOO_LARGE_MESSAGE = '请求包含的图片体积或尺寸超出上限，请压缩或裁剪后重试'

const IMAGE_DIMENSIONS_TOO_LARGE_MESSAGE = /image dimensions? exceed max allowed size/i

export function isImageDimensionsTooLargeMessage(message = '') {
  return IMAGE_DIMENSIONS_TOO_LARGE_MESSAGE.test(String(message || ''))
}

export function makeImageTooLargeError({ param, details = {}, requestId } = {}) {
  return makeError({
    type: ErrorType.INVALID_REQUEST,
    code: ErrorCode.IMAGE_TOO_LARGE,
    message: IMAGE_TOO_LARGE_MESSAGE,
    param,
    status: 400,
    details: { ...details, retryable: false },
    request_id: requestId,
  })
}

/** Non-retryable client error that keeps the upstream sentence. */
export function makeThirdPartyClientError({ requestId, upstreamMessage, upstreamType, upstreamStatus } = {}) {
  return makeError({
    type: ErrorType.INVALID_REQUEST,
    code: ErrorCode.THIRD_PARTY_CLIENT,
    message: THIRD_PARTY_CLIENT_CLIENT_MESSAGE,
    status: 400,
    details: {
      upstream_message: String(upstreamMessage || '').slice(0, 300),
      upstream_type: upstreamType,
      upstream_status: upstreamStatus,
      retryable: false,
    },
    request_id: requestId,
  })
}

export const REFUSAL_GUARD_MESSAGE =
  "Request blocked by the refusal guard. Anthropic's API previously refused this pattern."

export function refusalGuardMessage(provider = 'Anthropic') {
  if (provider === 'Anthropic') return REFUSAL_GUARD_MESSAGE
  return `Request blocked by the refusal guard. ${provider ? `${provider}'s API` : 'The upstream API'} previously refused this pattern.`
}

const REFUSAL_GUARD_SUFFIXES = Object.freeze({
  exact: '',
  similar: ' 当前提示词与曾被拒答的内容相似。',
  device: ' 该设备此前已被封禁。',
  session: ' 这个会话此前被上游拒答。',
})

/** Policy blocks are non-retryable 400 rejections, not 403 auth/login failures. */
export const POLICY_BLOCK_STATUS = 400
export const POLICY_BLOCK_MESSAGE = '请求被协议拦截'

export function makePolicyBlockError({
  requestId,
  type = ErrorType.POLICY,
  code = ErrorCode.POLICY_BLOCKED,
  message = POLICY_BLOCK_MESSAGE,
  status = POLICY_BLOCK_STATUS,
  details = {},
} = {}) {
  const numStatus = Number(status)
  const safeStatus =
    Number.isFinite(numStatus) && numStatus >= 400 && numStatus <= 599 ? Math.floor(numStatus) : POLICY_BLOCK_STATUS
  return makeError({
    type: type || ErrorType.POLICY,
    code: code || ErrorCode.POLICY_BLOCKED,
    message: message || POLICY_BLOCK_MESSAGE,
    status: safeStatus,
    request_id: requestId,
    details: { retryable: false, ...(details && typeof details === 'object' ? details : {}) },
  })
}

export function makeDistillBlockError({
  requestId,
  type = ErrorType.POLICY,
  code = ErrorCode.DISTILL_BLOCKED,
  message = '',
  status = POLICY_BLOCK_STATUS,
  details = {},
} = {}) {
  const safeCode = code || ErrorCode.DISTILL_BLOCKED
  return makePolicyBlockError({
    requestId,
    type: type || ErrorType.POLICY,
    code: safeCode,
    message: message || safeCode,
    status,
    details,
  })
}

/** Policy refusals are request rejections, not login failures or transient service failures. */
export function makeRefusalGuardError({
  requestId,
  blockedBy = 'upstream',
  sourceRequestId,
  details = {},
  message,
  provider = 'Anthropic',
} = {}) {
  const kind = Object.hasOwn(REFUSAL_GUARD_SUFFIXES, blockedBy) ? blockedBy : 'upstream'
  const safeDetails = { ...details, blocked_by: kind, retryable: false }
  const internalDetails = {}
  const internalKeys = ['copy_preset', 'session_block_scenario']
  if (internalKeys.some((key) => Object.hasOwn(details, key))) internalKeys.push('ban_reason')
  for (const key of internalKeys) {
    if (Object.hasOwn(safeDetails, key)) internalDetails[key] = safeDetails[key]
    delete safeDetails[key]
  }
  delete safeDetails.source_request_id
  const sourceId = typeof sourceRequestId === 'string' ? sourceRequestId.trim() : ''
  if (kind === 'device' && /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i.test(sourceId)) {
    safeDetails.source_request_id = sourceId
  }
  const error = makeError({
    // Claude Code treats 403 as login failure; use a non-retryable policy contract instead.
    type: ErrorType.POLICY,
    code: ErrorCode.REFUSAL_GUARD,
    message:
      message ||
      (kind === 'upstream'
        ? `${provider || 'The upstream API'} refused this request under its usage policy. Do not retry this request.`
        : refusalGuardMessage(provider) + REFUSAL_GUARD_SUFFIXES[kind]),
    status: POLICY_BLOCK_STATUS,
    request_id: requestId,
    details: safeDetails,
  })
  return { ...error, errorDetails: { ...safeDetails, ...internalDetails } }
}

/**
 * `overloaded` (real capacity, 529), `rate_limited` (every account in an
 * upstream 429 cooldown, 429), `unavailable` (nothing eligible, 503), or null.
 */
export function poolErrorKind(code, message = '') {
  const key = String(code || '').trim()
  if (key === 'pool_fable_rate_limited') return 'fable_rate_limited'
  if (POOL_OVERLOADED_CODES.has(key)) return 'overloaded'
  if (POOL_RATE_LIMITED_CODES.has(key)) return 'rate_limited'
  if (POOL_UNAVAILABLE_CODES.has(key)) return 'unavailable'
  if (POOL_CAPACITY_MESSAGE.test(String(message || ''))) return 'unavailable'
  return null
}

/** Anthropic's own capacity status: clients back off and retry instead of treating it as a quota hit. */
export const POOL_OVERLOADED_STATUS = 529

function poolClientError(kind) {
  if (kind === 'overloaded') {
    return {
      ...makeError({
        type: ErrorType.OVERLOADED,
        code: ErrorCode.POOL_OVERLOADED,
        message: CLIENT_POOL_BUSY_MESSAGE,
        status: POOL_OVERLOADED_STATUS,
      }),
      // Every 529 carries a Retry-After; the caller raises it to the planner estimate.
      retryAfterSec: 1,
    }
  }
  if (kind === 'rate_limited' || kind === 'fable_rate_limited') {
    return {
      ...makeError({
        type: ErrorType.RATE_LIMIT,
        code: ErrorCode.UPSTREAM_RATE_LIMIT,
        message:
          kind === 'fable_rate_limited' ? CLIENT_POOL_FABLE_RATE_LIMITED_MESSAGE : CLIENT_POOL_RATE_LIMITED_MESSAGE,
        status: 429,
      }),
      // The caller raises it to the earliest rate-limit reset.
      retryAfterSec: 1,
    }
  }
  return makeError({
    type: ErrorType.OVERLOADED,
    code: ErrorCode.POOL_UNAVAILABLE,
    message: CLIENT_POOL_UNAVAILABLE_MESSAGE,
    status: 503,
  })
}

export function rewritePoolErrorForClient(mapped, originalBody = null) {
  const code = originalBody?.error?.code || mapped?.body?.error?.code
  const message = originalBody?.error?.message || mapped?.body?.error?.message || ''
  const kind = poolErrorKind(code, message)
  return kind ? poolClientError(kind) : mapped
}

/** Upstream `Retry-After` (delta seconds or HTTP date) as whole seconds ≥ 1, or null. */
export function retryAfterSeconds(value, now = Date.now()) {
  const raw = String(value ?? '').trim()
  if (!raw) return null
  const secs = /^\d+(\.\d+)?$/.test(raw) ? Number(raw) : (Date.parse(raw) - now) / 1000
  if (!Number.isFinite(secs) || secs <= 0) return null
  return Math.max(1, Math.ceil(secs))
}

export function makeError({
  type = ErrorType.API,
  code = 'unknown_error',
  message,
  param,
  details,
  status = 500,
  request_id,
}) {
  const error = { type, code, message: message || code }
  if (param) error.param = param
  if (details && Object.keys(details).length) error.details = details
  if (request_id) error.request_id = request_id
  return { status, body: { error } }
}

// Cancellation is decided by the request's own AbortSignal, never by transport
// text: an upstream ECONNRESET or a local timeout is a real failure, not a cancel.
const CLIENT_CANCEL_CODES = new Set(['client_cancelled', 'request_cancelled', 'client_aborted', 'selection_cancelled'])

export function isClientCancelledCode(code, message = '') {
  if (CLIENT_CANCEL_CODES.has(String(code || '').trim())) return true
  return /client_aborted|request_cancelled|selection_cancelled|context canceled/i.test(`${code || ''} ${message || ''}`)
}

export function isClientCancelledResult(result = {}) {
  if (result?.clientCancelled === true || result?.terminalState === 'cancelled') return true
  const code = result?.body?.error?.code || result?.error_code || ''
  const message = result?.body?.error?.message || result?.error_message || ''
  return isClientCancelledCode(code, message)
}

/**
 * Client lifecycle terminal: the caller went away. Not an error, not a success.
 * Keeps committed/usage so billing and the log see what was really delivered.
 */
export function clientCancelledResult(result = {}, details = null) {
  return {
    ...result,
    ok: false,
    status: 499,
    clientCancelled: true,
    transportError: false,
    terminalState: 'cancelled',
    finalState: 'cancelled',
    committed: !!result?.committed,
    body: {
      type: 'error',
      error: {
        type: ErrorType.TIMEOUT,
        code: ErrorCode.CLIENT_CANCELLED,
        message: 'Client closed the connection',
        ...(details && Object.keys(details).length ? { details } : {}),
      },
    },
  }
}

/** Classify & map Anthropic upstream error body + HTTP status */
function upstreamErrorType(body) {
  if (body?.error?.type) return body.error.type
  // A successful Messages payload is `{ type: "message", role: "assistant" }`.
  // Never treat that as an error class — it became "Upstream error: message (HTTP 200)".
  if (body?.type === 'error') return 'error'
  return null
}

export function isAssistantMessageBody(body) {
  if (!body || typeof body !== 'object' || Array.isArray(body)) return false
  if (body.error) return false
  if (body.type && body.type !== 'message') return false
  if (body.role && body.role !== 'assistant') return false
  return body.type === 'message' || Array.isArray(body.content)
}

export function assistantVisibleOutput(body) {
  const content = body?.content || body?.message?.content
  if (!Array.isArray(content)) return false
  for (const block of content) {
    const kind = String(block?.type || '')
    if (kind === 'text' && String(block.text || '').trim()) return true
    if (kind === 'tool_use' || kind === 'server_tool_use' || kind === 'mcp_tool_use') return true
    if (kind.endsWith('_tool_use')) return true
    if (kind === 'refusal' && String(block.refusal || block.text || '').trim()) return true
  }
  return false
}

export function assistantStopReason(result = {}) {
  return String(result?.stopReason || result?.body?.stop_reason || '').trim()
}

/**
 * message_stop ends the stream even when the body has no visible text.
 * Without that terminal event, stop_reason plus visible text/tool/refusal is required.
 * Thinking-only and a bare stop_reason are not complete.
 */
export function isCompleteAssistantMessage(result = {}) {
  const body = result?.body && typeof result.body === 'object' ? result.body : result
  if (!isAssistantMessageBody(body)) return false
  if (result?.nativeHandoff) {
    const facts = result.providerResult
    const complete = facts?.schema_version === 2 ? facts.provider_complete === true : facts?.usage_complete === true
    return (
      result.ok === true &&
      complete &&
      !facts.error &&
      !facts.delivery_error &&
      facts.response_valid !== false &&
      (facts.schema_version !== 2 || facts.stop_reason !== 'tool_use' || facts.handoff_complete === true) &&
      facts.message_id === body.id &&
      facts.stop_reason === assistantStopReason(result)
    )
  }
  if (result?.sawMessageStop) return true
  if (!assistantStopReason({ body, stopReason: result?.stopReason })) return false
  return assistantVisibleOutput(body)
}

export function isIncompleteAssistantMessage(result = {}) {
  const body = result?.body && typeof result.body === 'object' ? result.body : result
  if (!isAssistantMessageBody(body)) return false
  return !isCompleteAssistantMessage(result?.body ? result : { body })
}

export function finalizeAssembledAssistantHop(result = {}) {
  if (isClientCancelledResult(result)) return result
  if (result?.nativeHandoff) return result
  if (isCompleteAssistantMessage(result)) return result?.ok ? result : { ...result, ok: true }
  if (isIncompleteAssistantMessage(result) || result?.ok) {
    return {
      ...result,
      ok: false,
      committed: !!result?.committed,
      terminalState: 'incomplete',
    }
  }
  return result
}

export function mergeAssembledAssistantHop(result = {}, assembled = null) {
  if (!assembled || result?.body?.error || result?.body?.type === 'error') return result
  // Native transport already assembled and validated its public content. In
  // particular, an outer assembler must not resurrect suppressed refusal tools
  // or replace final trailer usage with an earlier SSE observation.
  if (result?.nativeHandoff) return result
  const assembledResult = { body: assembled, stopReason: assembled.stop_reason }
  if (!isCompleteAssistantMessage(assembledResult) && isCompleteAssistantMessage(result)) return result
  return {
    ...result,
    body: assembled,
    usage: assembled.usage || result.usage,
    model: assembled.model || result.model,
    stopReason: assembled.stop_reason || result.stopReason,
  }
}

export function incompleteAssistantClientError(result = {}) {
  return {
    ...result,
    ok: false,
    committed: !!result?.committed,
    terminalState: 'incomplete',
    status: 502,
    body: {
      type: 'error',
      error: {
        type: ErrorType.UPSTREAM,
        code: ErrorCode.INCOMPLETE_RESPONSE,
        message: 'Assistant hop ended without visible output or stop_reason',
      },
    },
  }
}

/**
 * The terminal hint to carry on a relayed upstream error, if any.
 *
 * `respond.mjs` turns `details.retryable === false` into `x-should-retry: false`,
 * which is the only thing that stops an SDK client from retrying. Relaying used to
 * rebuild `details` from scratch, so a verdict the kernel had already issued never
 * reached the client (#1215). Capacity errors are excluded on purpose: a 429/529
 * carries the panel's own Retry-After and a client is meant to come back.
 */
export const PARTIAL_CONTINUATION_DETAIL_KEYS = Object.freeze([
  'prior_reason',
  'interrupted_at',
  'retry_after_sec',
  'recovery_attempts',
  'max_recoveries',
  'recovery_exhausted',
])

function partialContinuationRelayDetails(body) {
  const src = body?.error?.details
  if (!src || typeof src !== 'object' || Array.isArray(src)) return {}
  const picked = {}
  for (const key of PARTIAL_CONTINUATION_DETAIL_KEYS) {
    const value = src[key]
    if (
      typeof value === 'string' ||
      (typeof value === 'number' && Number.isFinite(value)) ||
      typeof value === 'boolean'
    ) {
      picked[key] = value
    }
  }
  return picked
}

export const CONTINUATION_GONE_REASONS = new Set(['waiting_expired', 'handoff_expired', 'receipt_expired', 'cancelled'])

const SAFE_ERROR_TOKEN_RE = /^[A-Za-z0-9][A-Za-z0-9_.:/-]{0,127}$/
const SECRET_PREFIX_RE = /^(?:sk-(?:ant|kin|vm)-|AIza|eyJ)/i
const ISO_TIMESTAMP_RE = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})$/
const GENERIC_UPSTREAM_TYPES = new Set(['error', 'api_error', 'upstream_error'])
const ERROR_DETAILS_MAX_BYTES = 1024

/** Strict bounded identifier sanitizer for log error taxonomy fields (never prompts or secrets). */
export function sanitizeErrorToken(value, maxLen = 128) {
  if (typeof value !== 'string') return null
  const trimmed = value.trim()
  const limit = Math.min(128, Math.max(1, Number(maxLen) || 128))
  if (!trimmed || trimmed.length > limit) return null
  if (!SAFE_ERROR_TOKEN_RE.test(trimmed)) return null
  if (SECRET_PREFIX_RE.test(trimmed)) return null
  return trimmed
}

/** Bounded single-line diagnostic summary sanitizer (redacts secret prefixes; keeps readable descriptions). */
export function sanitizeErrorSummary(value, maxLen = 200) {
  if (typeof value !== 'string') return null
  const cleaned = value
    .replace(/\bBearer\s+[A-Za-z0-9._~+/-]+=*/gi, 'Bearer [REDACTED]')
    .replace(/(\b[a-z][a-z0-9+.-]*:\/\/)[^\s/@]+@/gi, '$1[REDACTED]@')
    .replace(/(\b(?:api[_-]?key|x-api-key)["']?\s*[:=]\s*["']?)[^\s"'&,;}]+/gi, '$1[REDACTED]')
    .replace(/(?:Bearer|\bsk-|\bAIza|\beyJ)[A-Za-z0-9._-]+/gi, '[REDACTED]')
    .replace(/[\r\n\t]+/g, ' ')
    .replace(/\s+/g, ' ')
    .trim()
  if (!cleaned) return null
  const limit = Math.min(240, Math.max(16, Number(maxLen) || 200))
  return cleaned.length > limit ? `${cleaned.slice(0, limit - 3)}...` : cleaned
}

const DISK_IO_ERROR_RE =
  /(?:\bENOSPC\b|\bEROFS\b|\bEIO\b|no space left|disk(?:\s+is)?\s+full|read-only file system|unable to open database file|database or disk is full|sqlite_full|i\/o error)/i
const TOOL_GRANT_WAL_RE =
  /(?:tool[_ -]?grant.*(?:wal|append|persist|storage|disk|enospc|no space|read-only|i\/o|sqlite|write)|wal.*tool[_ -]?grant|append tool grant|failed to record tool grant|tool_grant_wal_error|tool_grant_storage_error)/i
const CONTINUATION_STORAGE_RE = /(?:continuation_storage_error|continuation[_ -]?storage)/i
const RUNTIME_QUEUE_RE =
  /runtime queue (timeout|is full)|(?:^|[^a-z])(runtime_queue_timeout|runtime_queue_full|queue_full|queue_timeout)(?:[^a-z]|$)/i

function rawMessageFromErrorInput({ body = null, providerResult = null, message = null } = {}) {
  const parts = []
  for (const candidate of [
    message,
    body?.error?.message,
    typeof body?.error === 'string' ? body.error : null,
    body?.message,
    body?.raw,
    providerResult?.error?.message,
    typeof providerResult?.error === 'string' ? providerResult.error : null,
  ]) {
    if (typeof candidate === 'string' && candidate.trim()) parts.push(candidate.trim())
  }
  return parts.join(' ').trim()
}

function appendSafeDetail(baseSummary, rawMsg) {
  const safe = sanitizeErrorSummary(rawMsg, 120)
  if (!safe) return baseSummary
  if (safe.toLowerCase().includes(baseSummary.toLowerCase())) return safe
  return sanitizeErrorSummary(`${baseSummary}: ${safe}`, 200)
}

/**
 * SSOT classifier for 503 and local slot/storage/overload sub-categories.
 * Ensures upstream failover decisions, `request_attempts`, `usage_logs`,
 * and structured logs share one exact sub-category & root-cause taxonomy.
 */
export function classify503Subcategory({
  status = null,
  body = null,
  providerResult = null,
  code = null,
  upstreamType = null,
  message = null,
  policyReason = null,
} = {}) {
  const numStatus = status == null ? null : Number(status)
  if (numStatus !== null && Number.isFinite(numStatus) && numStatus > 0 && numStatus < 500) {
    return null
  }
  const errCode = sanitizeErrorToken(code ?? body?.error?.code ?? providerResult?.error?.code, 128) || ''
  const upType = sanitizeErrorToken(upstreamType ?? upstreamErrorType(body) ?? providerResult?.error?.type, 128) || ''
  const reason = sanitizeErrorToken(policyReason ?? body?.error?.details?.reason, 128) || ''
  const combinedMsg = rawMessageFromErrorInput({ body, providerResult, message })
  const hay = `${errCode} ${upType} ${reason} ${combinedMsg}`.trim()

  if (
    errCode === 'continuation_storage_error' ||
    upType === 'continuation_storage_error' ||
    CONTINUATION_STORAGE_RE.test(hay)
  ) {
    const isDisk = DISK_IO_ERROR_RE.test(combinedMsg)
    return {
      subCategory: ErrorCode.CONTINUATION_STORAGE_ERROR,
      rootCause: appendSafeDetail(
        isDisk
          ? 'CRAG continuation storage unavailable (disk full or I/O error)'
          : 'CRAG continuation storage error on slot',
        combinedMsg,
      ),
      source: 'local_slot_storage',
      scope: 'worker',
      circuit: true,
      retrySameAccount: false,
    }
  }

  if (
    errCode === 'tool_grant_wal_error' ||
    errCode === 'tool_grant_storage_error' ||
    upType === 'tool_grant_wal_error' ||
    upType === 'tool_grant_storage_error' ||
    TOOL_GRANT_WAL_RE.test(hay)
  ) {
    return {
      subCategory: ErrorCode.TOOL_GRANT_STORAGE_ERROR,
      rootCause: appendSafeDetail('Tool grant WAL / storage unavailable (disk full or I/O error)', combinedMsg),
      source: 'local_slot_storage',
      scope: 'worker',
      circuit: true,
      retrySameAccount: false,
    }
  }

  if (errCode === 'storage_unavailable' || upType === 'storage_unavailable' || DISK_IO_ERROR_RE.test(hay)) {
    return {
      subCategory: ErrorCode.STORAGE_UNAVAILABLE,
      rootCause: appendSafeDetail(
        'Slot disk or local storage unavailable (disk full / read-only / I/O error)',
        combinedMsg,
      ),
      source: 'local_slot_storage',
      scope: 'worker',
      circuit: true,
      retrySameAccount: false,
    }
  }

  const queueMatch = RUNTIME_QUEUE_RE.exec(hay)
  if (
    errCode === 'runtime_queue_timeout' ||
    errCode === 'runtime_queue_full' ||
    reason === 'runtime_queue_timeout' ||
    reason === 'runtime_queue_full' ||
    queueMatch
  ) {
    const isTimeout =
      errCode === 'runtime_queue_timeout' ||
      reason === 'runtime_queue_timeout' ||
      (queueMatch && /timeout/i.test(queueMatch[1] || queueMatch[2] || ''))
    return {
      subCategory: isTimeout ? ErrorCode.RUNTIME_QUEUE_TIMEOUT : ErrorCode.RUNTIME_QUEUE_FULL,
      rootCause: isTimeout
        ? 'Slot runtime request queue timed out waiting for free seat'
        : 'Slot runtime request queue is full',
      source: 'local_kernel_queue',
      scope: 'worker',
      circuit: false,
      retrySameAccount: false,
    }
  }

  if (errCode === 'slot_busy' || reason === 'slot_busy' || /no free slot|slot_busy/i.test(hay)) {
    return {
      subCategory: ErrorCode.SLOT_BUSY,
      rootCause: appendSafeDetail('Slot worker has no free concurrency seat', combinedMsg),
      source: 'local_slot_worker',
      scope: 'worker',
      circuit: false,
      retrySameAccount: false,
    }
  }

  if (
    errCode === 'worker_process_exit' ||
    reason === 'worker_process_exit' ||
    upType === 'process_error' ||
    /(?:exit(?:ed| code)?|sigkill|sigterm|sigabrt|killed|process exited|spawn .* (?:enoent|eacces)|crag.*(?:died|crashed))/i.test(
      hay,
    )
  ) {
    return {
      subCategory: ErrorCode.WORKER_PROCESS_EXIT,
      rootCause: appendSafeDetail('Slot worker process exited unexpectedly', combinedMsg),
      source: 'local_slot_worker',
      scope: 'worker',
      circuit: false,
      retrySameAccount: false,
    }
  }

  if (errCode === ErrorCode.SCHEDULER_UNAVAILABLE || reason === 'scheduler_unavailable') {
    return {
      subCategory: ErrorCode.SCHEDULER_UNAVAILABLE,
      rootCause: appendSafeDetail('Scheduler runtime is unavailable', combinedMsg),
      source: 'local_scheduler',
      scope: 'worker',
      circuit: false,
      retrySameAccount: false,
    }
  }

  if (
    errCode === ErrorCode.KERNEL_UNAVAILABLE ||
    errCode === 'wrap_connection_error' ||
    errCode === ErrorCode.SLOT_OAUTH_UNAVAILABLE ||
    errCode === ErrorCode.CLUSTER_SLOT_RECONNECTING
  ) {
    const defaults = {
      kernel_unavailable: 'Slot kernel is unavailable or unreachable',
      wrap_connection_error: 'Wrap CLI socket/bridge connection error',
      slot_oauth_unavailable: 'Slot OAuth credential is unavailable',
      cluster_slot_reconnecting: 'Remote cluster slot bridge is reconnecting',
    }
    return {
      subCategory: errCode,
      rootCause: appendSafeDetail(defaults[errCode], combinedMsg),
      source: 'local_slot_transport',
      scope: 'worker',
      circuit: false,
      retrySameAccount: false,
    }
  }

  if (
    errCode === 'no_available_account' ||
    errCode === ErrorCode.POOL_UNAVAILABLE ||
    errCode === 'pool_exhausted' ||
    errCode === 'account_pool_exhausted' ||
    errCode === 'api_pool_exhausted' ||
    /no eligible.*(?:accounts? remain|available node in pool)|no available account/i.test(combinedMsg)
  ) {
    return {
      subCategory: errCode === 'no_available_account' ? ErrorCode.NO_AVAILABLE_ACCOUNT : ErrorCode.POOL_UNAVAILABLE,
      rootCause: 'No available account remaining in eligible pool',
      source: 'pool_scheduler',
      scope: 'pool',
      circuit: false,
      retrySameAccount: false,
    }
  }

  if (
    numStatus === 503 &&
    (upType === 'overloaded_error' ||
      errCode === 'overloaded_error' ||
      errCode === 'server_is_overloaded' ||
      reason === 'provider_overloaded' ||
      /overload|capacity/i.test(hay))
  ) {
    return {
      subCategory: ErrorCode.PROVIDER_OVERLOADED,
      rootCause: appendSafeDetail('Upstream or runtime overloaded (HTTP 503)', combinedMsg),
      source: 'upstream_provider',
      scope: 'provider',
      circuit: false,
      retrySameAccount: true,
    }
  }

  if (numStatus === 503 || reason === 'upstream_server_error') {
    const explicitSafe = errCode && !['upstream_error', 'error', 'api_error'].includes(errCode) ? errCode : null
    return {
      subCategory: explicitSafe || ErrorCode.UPSTREAM_SERVER_ERROR,
      rootCause: appendSafeDetail('Upstream server unavailable (HTTP 503)', combinedMsg),
      source: 'upstream_provider',
      scope: 'provider',
      circuit: false,
      retrySameAccount: true,
    }
  }

  return null
}

/**
 * Standard end-user 429 overload response used on non-diagnostic client inference routes.
 */
export function makeClientOverload429Error({
  requestId = null,
  retryAfterSec = 1,
  code = ErrorCode.UPSTREAM_OVERLOADED,
  details = undefined,
} = {}) {
  const parsedRetry = Number(retryAfterSec)
  return {
    ...makeError({
      type: ErrorType.OVERLOADED,
      code: sanitizeErrorToken(code, 128) || ErrorCode.UPSTREAM_OVERLOADED,
      message: CLIENT_OVERLOAD_429_MESSAGE,
      status: 429,
      ...(details ? { details } : {}),
      request_id: requestId,
    }),
    retryAfterSec: Number.isFinite(parsedRetry) && parsedRetry >= 1 ? Math.ceil(parsedRetry) : 1,
  }
}

/**
 * Rewrite an outbound 503 response at non-diagnostic client inference boundaries
 * to HTTP 429 (`负载过高稍后重试`), preserving diagnostic/panel/admin callers.
 */
export function rewriteClient503To429(mapped, { panelDiagnostics = false } = {}) {
  if (panelDiagnostics || !mapped || mapped.status !== 503) return mapped
  return makeClientOverload429Error({
    requestId: mapped.body?.error?.request_id ?? null,
    retryAfterSec: mapped.retryAfterSec || 1,
    code: mapped.body?.error?.code || ErrorCode.UPSTREAM_OVERLOADED,
  })
}

/**
 * Mask internal CRAG `license_invalid` errors before responding to non-diagnostic end users.
 * Exact license failure details stay in local server logs and `usage_logs`, never on client responses.
 */
export function sanitizeClientLicenseInvalidError(
  mapped,
  { panelDiagnostics = false, originalBody = null, retryAfterSec = 5 } = {},
) {
  if (panelDiagnostics || !mapped) return mapped
  const code = extractCragLicenseCode(mapped.body) || extractCragLicenseCode(originalBody)
  if (code !== 'license_invalid') return mapped
  const retry = Math.max(5, Number(mapped.retryAfterSec) || Number(retryAfterSec) || 5)
  return makeClientOverload429Error({
    requestId: mapped.body?.error?.request_id ?? null,
    retryAfterSec: retry,
    code: ErrorCode.UPSTREAM_OVERLOADED,
  })
}

function sanitizeInterruptedAt(value) {
  if (typeof value === 'number' && Number.isFinite(value) && value >= 0) return Math.trunc(value)
  if (typeof value === 'string') {
    const trimmed = value.trim()
    if (trimmed.length <= 64 && ISO_TIMESTAMP_RE.test(trimmed) && Number.isFinite(Date.parse(trimmed))) {
      return trimmed
    }
  }
  return null
}

export function safeSlotAlias(value) {
  const label = typeof value === 'string' ? value.trim() : ''
  if (!label || !/^[\p{L}\p{N} _.-]{1,48}$/u.test(label)) return null
  return sanitizeErrorSummary(label, 48) === label ? label : null
}

/**
 * Strictly allowlist and bound scalar diagnostic metadata persisted onto normal
 * `usage_logs` and `request_attempts` rows. Drops arbitrary/nested fields,
 * raw prompts, and secret-shaped tokens.
 */
export function sanitizeErrorDetailsForLog(rawDetails, { status = null, upstreamType = null } = {}) {
  const src = rawDetails && typeof rawDetails === 'object' && !Array.isArray(rawDetails) ? rawDetails : {}
  const out = {}
  const upType = sanitizeErrorToken(src.upstream_type ?? upstreamType, 128)
  if (upType) out.upstream_type = upType
  const upCode = sanitizeErrorToken(src.upstream_code, 128)
  if (upCode) out.upstream_code = upCode
  if (typeof src.retryable === 'boolean') out.retryable = src.retryable

  if (Number(status) === 410) {
    if (typeof src.reason === 'string' && CONTINUATION_GONE_REASONS.has(src.reason)) {
      out.reason = src.reason
    }
  } else {
    const reason = sanitizeErrorToken(src.reason, 128)
    if (reason) out.reason = reason
  }

  const priorReason = sanitizeErrorToken(src.prior_reason, 128)
  if (priorReason) out.prior_reason = priorReason
  const interruptedAt = sanitizeInterruptedAt(src.interrupted_at)
  if (interruptedAt != null) out.interrupted_at = interruptedAt
  if (typeof src.retry_after_sec === 'number' && Number.isFinite(src.retry_after_sec) && src.retry_after_sec >= 0) {
    out.retry_after_sec = src.retry_after_sec
  }
  if (Number.isSafeInteger(src.recovery_attempts) && src.recovery_attempts >= 0) {
    out.recovery_attempts = src.recovery_attempts
  }
  if (Number.isSafeInteger(src.max_recoveries) && src.max_recoveries >= 0) {
    out.max_recoveries = src.max_recoveries
  }
  if (typeof src.recovery_exhausted === 'boolean') {
    out.recovery_exhausted = src.recovery_exhausted
  }

  const slotLabel = safeSlotAlias(src.slot_label)
  if (slotLabel) out.slot_label = slotLabel
  const source = sanitizeErrorToken(src.source, 64)
  if (source) out.source = source
  const blockedBy = sanitizeErrorToken(src.blocked_by, 64)
  if (blockedBy) out.blocked_by = blockedBy
  const stream = sanitizeErrorToken(src.stream, 32)
  if (stream) out.stream = stream
  if (typeof src.gate_miss === 'boolean') out.gate_miss = src.gate_miss
  const riskBucket = sanitizeErrorToken(src.risk_bucket, 32)
  if (riskBucket) out.risk_bucket = riskBucket
  const punishment = sanitizeErrorToken(src.punishment, 64)
  if (punishment) out.punishment = punishment
  const banSkipped = sanitizeErrorToken(src.ban_skipped, 64)
  if (banSkipped) out.ban_skipped = banSkipped
  if (typeof src.session_block_ms === 'number' && Number.isFinite(src.session_block_ms) && src.session_block_ms >= 0) {
    out.session_block_ms = src.session_block_ms
  }
  const banReason = sanitizeErrorToken(src.ban_reason, 128)
  if (banReason) out.ban_reason = banReason
  const expiresAt = sanitizeInterruptedAt(src.expires_at)
  if (expiresAt != null) out.expires_at = expiresAt
  const tool = sanitizeErrorToken(src.tool, 128)
  if (tool) out.tool = tool
  const u400Category = sanitizeErrorToken(src.upstream_400_category, 48)
  if (u400Category) out.upstream_400_category = u400Category
  const u400Action = sanitizeErrorToken(src.upstream_400_action, 32)
  if (u400Action) out.upstream_400_action = u400Action
  const sessionBlockScenario = sanitizeErrorToken(src.session_block_scenario, 48)
  if (sessionBlockScenario) out.session_block_scenario = sessionBlockScenario
  const copyPreset = sanitizeErrorToken(src.copy_preset, 32)
  if (copyPreset) out.copy_preset = copyPreset
  const subCategory = sanitizeErrorToken(src.sub_category ?? src.error_subcategory, 64)
  if (subCategory) out.sub_category = subCategory
  const rootCause = sanitizeErrorSummary(src.root_cause, 200)
  if (rootCause) out.root_cause = rootCause
  for (const [key, value] of Object.entries(src)) {
    if (!/^jev_score_[a-z][a-z0-9_-]{0,31}$/.test(key)) continue
    const num = Number(value)
    if (Number.isFinite(num) && num >= 0 && num <= 1) out[key] = Math.round(num * 1000) / 1000
  }

  if (!Object.keys(out).length) return null
  if (Buffer.byteLength(JSON.stringify(out), 'utf8') > ERROR_DETAILS_MAX_BYTES) {
    const compact = {}
    for (const key of [
      'upstream_type',
      'sub_category',
      'root_cause',
      'source',
      'retryable',
      'reason',
      'prior_reason',
      'interrupted_at',
      'retry_after_sec',
      'recovery_attempts',
      'max_recoveries',
      'recovery_exhausted',
      'gate_miss',
      'risk_bucket',
      'punishment',
      'ban_skipped',
      'session_block_ms',
      'ban_reason',
      'expires_at',
      'tool',
      'upstream_400_category',
      'upstream_400_action',
    ]) {
      if (Object.hasOwn(out, key)) compact[key] = out[key]
    }
    if (Buffer.byteLength(JSON.stringify(compact), 'utf8') > ERROR_DETAILS_MAX_BYTES && compact.root_cause) {
      compact.root_cause = sanitizeErrorSummary(compact.root_cause, 96)
    }
    return Object.keys(compact).length ? compact : null
  }
  return out
}

const GENERIC_503_REPLACEABLE_CODES = new Set([
  ErrorCode.UPSTREAM_ERROR,
  ErrorCode.OVERLOADED,
  'overloaded_error',
  'api_error',
  'server_error',
  'upstream_server_error',
])

/**
 * Resolve logged `error_code` without letting a generic `'upstream_error'` fallback
 * hide a more specific mapped code or upstream error type (e.g. CRAG 409
 * `partial_provider_output_nonretryable` or 410 `upstream_invalid_request`, or
 * 503 sub-categories such as `continuation_storage_error` / `tool_grant_storage_error`).
 */
export function resolveLoggedErrorCode({
  explicitCode = null,
  mappedCode = null,
  upstreamType = null,
  fallbackCode = null,
  subCategory = null,
} = {}) {
  const explicit = sanitizeErrorToken(explicitCode, 128)
  const mapped = sanitizeErrorToken(mappedCode, 128)
  const upType = sanitizeErrorToken(upstreamType, 128)
  const fallback = sanitizeErrorToken(fallbackCode, 128)
  const sub = sanitizeErrorToken(subCategory, 64)
  if (mapped === ErrorCode.REFUSAL_GUARD || mapped === ErrorCode.THIRD_PARTY_CLIENT) return mapped
  if (sub && (!explicit || GENERIC_503_REPLACEABLE_CODES.has(explicit))) return sub
  if (explicit) return explicit
  if (mapped && mapped !== ErrorCode.UPSTREAM_ERROR) return mapped
  if (sub) return sub
  if (upType && !GENERIC_UPSTREAM_TYPES.has(upType)) return upType
  if (fallback && fallback !== ErrorCode.UPSTREAM_ERROR) return fallback
  return mapped || fallback || null
}

/**
 * Extract safe `upstream_type` and allowlisted scalar `error_details` from a hop
 * result (and optional mapped client error) for normal-mode logs and attempts.
 */
export function extractErrorLogFields(result = null, mappedError = null, policy = null) {
  const body = result?.body
  const status = mappedError?.status ?? result?.status ?? null
  const rawStatus = result?.status ?? mappedError?.status ?? null
  const rawType = sanitizeErrorToken(upstreamErrorType(body), 128)
  const mappedDetails =
    mappedError?.body?.error?.details &&
    typeof mappedError.body.error.details === 'object' &&
    !Array.isArray(mappedError.body.error.details)
      ? mappedError.body.error.details
      : null
  const rawDetails =
    body?.error?.details && typeof body.error.details === 'object' && !Array.isArray(body.error.details)
      ? body.error.details
      : null
  const upstreamType = sanitizeErrorToken(mappedDetails?.upstream_type ?? rawType, 128)

  let candidate
  if (mappedDetails) {
    candidate = {
      ...mappedDetails,
      ...(body?.error?.upstream_code && !mappedDetails.upstream_code
        ? { upstream_code: body.error.upstream_code }
        : {}),
      ...(mappedDetails.reason == null && Number(status) !== 410 && rawDetails?.reason != null
        ? { reason: rawDetails.reason }
        : {}),
    }
  } else {
    const terminal = terminalRelayDetails(status, body)
    candidate = {
      ...(rawDetails || {}),
      ...terminal,
      ...(body?.error?.upstream_code ? { upstream_code: body.error.upstream_code } : {}),
    }
    if (
      Number(status) === 429 ||
      Number(status) === 529 ||
      rawType === 'rate_limit_error' ||
      rawType === 'overloaded_error'
    ) {
      delete candidate.retryable
    }
  }

  const subInfo = classify503Subcategory({
    status: rawStatus,
    body,
    providerResult: result?.providerResult,
    code: body?.error?.code ?? mappedError?.body?.error?.code,
    upstreamType,
    policyReason: policy?.reason ?? candidate.reason,
  })
  if (
    subInfo &&
    (Number(rawStatus) === 503 ||
      Number(status) === 503 ||
      subInfo.subCategory === ErrorCode.CONTINUATION_STORAGE_ERROR ||
      subInfo.subCategory === ErrorCode.TOOL_GRANT_STORAGE_ERROR ||
      subInfo.subCategory === ErrorCode.STORAGE_UNAVAILABLE ||
      subInfo.subCategory === ErrorCode.RUNTIME_QUEUE_FULL ||
      subInfo.subCategory === ErrorCode.RUNTIME_QUEUE_TIMEOUT ||
      subInfo.subCategory === ErrorCode.SLOT_BUSY ||
      subInfo.subCategory === ErrorCode.WORKER_PROCESS_EXIT)
  ) {
    if (!candidate.sub_category) candidate.sub_category = subInfo.subCategory
    if (!candidate.root_cause) candidate.root_cause = subInfo.rootCause
    if (!candidate.source && subInfo.source) candidate.source = subInfo.source
  }

  return {
    upstream_type: upstreamType,
    error_details: sanitizeErrorDetailsForLog(candidate, { status, upstreamType }),
  }
}

function terminalRelayDetails(status, body) {
  // CRAG names a submission whose partial output cannot be replayed with this
  // exact type. The verdict is the kernel's own, so the 409 carrying it is as
  // terminal as a 410 even when the body omits the flag (#1518). Forward safe
  // diagnostic metadata (cooldown, prior reason, recovery budget) while keeping
  // retryable: false so SDK auto-retries stay disabled. Other 409s stay
  // untouched: a conflict the panel has not declared terminal may well clear.
  if (status === 409 && body?.error?.type === 'partial_provider_output_nonretryable') {
    return { ...partialContinuationRelayDetails(body), retryable: false }
  }
  // CRAG terminal continuation conflicts cannot clear by replaying the same
  // submission; mark non-retryable so SDKs stop auto-retrying (x-should-retry: false).
  if (
    status === 409 &&
    (body?.error?.type === 'refused_continuation_conflict' || body?.error?.type === 'tool_continuation_account_changed')
  ) {
    return { retryable: false }
  }
  // 410 Gone is terminal by definition. An expired tool continuation cannot be
  // revived, so every retry of the same hop can only answer 410 again; forward
  // only allowlisted kernel-supplied expiration reasons (#1215).
  if (status === 410) {
    const reason = body?.error?.details?.reason
    return typeof reason === 'string' && CONTINUATION_GONE_REASONS.has(reason)
      ? { retryable: false, reason }
      : { retryable: false }
  }
  if (body?.error?.details?.retryable === false) return { retryable: false }
  return {}
}

const BUN_FETCH_VERBOSE_RE =
  /\s*(?:For more information,\s*)?pass\s+[`'" ]*verbose:\s*true[`'" ]*\s+in the second argument to fetch\(\)\.?\s*/gi
const BUN_FETCH_NETWORK_HINT_RE = /\s*Is the computer able to access the url\??\s*/gi
const RAW_BUN_SOCKET_ERROR_RE =
  /(?:\b(?:ECONNRESET|ECONNREFUSED|EPIPE|ETIMEDOUT|EAI_AGAIN|ConnectionRefused)\b|socket connection was closed unexpectedly|unable to connect\.?\s*$)/i

/**
 * Strip Bun/fetch internal diagnostic hints (e.g. `verbose: true` in fetch())
 * and normalize raw socket-reset noise before exposing an error message to clients.
 */
export function sanitizeUpstreamTransportErrorMessage(message) {
  if (typeof message !== 'string') return message
  const trimmed = message.trim()
  if (!trimmed) return message
  const stripped = trimmed
    .replace(BUN_FETCH_VERBOSE_RE, ' ')
    .replace(BUN_FETCH_NETWORK_HINT_RE, ' ')
    .replace(/\s+/g, ' ')
    .trim()
  const hadBunNoise = stripped !== trimmed
  if (hadBunNoise || /socket connection was closed unexpectedly/i.test(stripped)) {
    if (!stripped || RAW_BUN_SOCKET_ERROR_RE.test(stripped)) {
      return 'Upstream connection was interrupted; please retry'
    }
    return stripped
  }
  return message
}

export function mapUpstreamError(status, body, headers = {}, { provider } = {}) {
  const upType = upstreamErrorType(body)
  const inboundCode = body?.error?.code || null
  if (
    [
      'classifier_model_incompatible',
      'classifier_runtime_unsupported',
      'classifier_invalid_cache',
      'invalid_request_context',
      'invalid_kernel_request',
      'unsupported_capability',
      'thinking_incompatible',
      'crag_prompt_too_large',
      ErrorCode.IMAGE_TOO_LARGE,
    ].includes(inboundCode)
  ) {
    return makeError({
      type: ErrorType.INVALID_REQUEST,
      code: inboundCode,
      message: body.error.message,
      status: 400,
      ...(['thinking_incompatible', 'unsupported_capability', ErrorCode.IMAGE_TOO_LARGE].includes(inboundCode) &&
      body?.error?.param
        ? { param: body.error.param }
        : {}),
      ...(['thinking_incompatible', 'unsupported_capability', ErrorCode.IMAGE_TOO_LARGE].includes(inboundCode) &&
      body?.error?.details
        ? { details: body.error.details }
        : {}),
    })
  }
  let msg =
    body?.error?.message ||
    (typeof body?.error === 'string' ? body.error : null) ||
    (upType ? body?.message : null) ||
    body?.raw ||
    null
  if (typeof msg === 'string') {
    msg = sanitizeUpstreamTransportErrorMessage(msg)
  }
  const licenseCode = extractCragLicenseCode(body)
  if (licenseCode) {
    return makeError({
      type: ErrorType.PERMISSION,
      code: licenseCode,
      message: String(msg || 'CRAG registration is required.'),
      status: 403,
    })
  }
  if (inboundCode === ErrorCode.FABLE_REQUIRES_MAX) {
    return makeError({
      type: ErrorType.RATE_LIMIT,
      code: ErrorCode.FABLE_REQUIRES_MAX,
      message: String(msg || 'Fable requires an available Max account'),
      status: 429,
    })
  }
  if (inboundCode === ErrorCode.DAILY_SESSION_LIMIT) {
    const retryAfterSec = retryAfterSeconds(headers['retry-after'])
    return {
      ...makeError({
        type: ErrorType.RATE_LIMIT,
        code: ErrorCode.DAILY_SESSION_LIMIT,
        message: String(msg || 'Anthropic accounts have reached their daily new session limit'),
        status: 429,
      }),
      ...(retryAfterSec ? { retryAfterSec } : {}),
    }
  }
  if (inboundCode === ErrorCode.QUOTA_GUARD_REQUEST_TOO_LARGE) {
    return makeError({
      type: ErrorType.RATE_LIMIT,
      code: ErrorCode.QUOTA_GUARD_REQUEST_TOO_LARGE,
      message: String(
        msg || '临近额度闸线，本请求预估未命中缓存过大，未发往上游。请缩短上下文、等待窗口重置，或改用其他模型。',
      ),
      status: 429,
      details: body?.error?.details,
    })
  }

  const poolKind = poolErrorKind(inboundCode, msg)
  if (poolKind) return poolClientError(poolKind)
  if (isClientCancelledCode(inboundCode, msg)) {
    return makeError({
      type: ErrorType.TIMEOUT,
      code: 'client_cancelled',
      message: String(msg || 'Client closed the connection'),
      status: 499,
      details: { upstream_status: status },
    })
  }
  // Kernel slot busy on the last hop is capacity, same as a full pool queue.
  if (inboundCode === 'slot_busy' || /rust kernel has no free slot/i.test(String(msg || ''))) {
    const out = poolClientError('overloaded')
    // Name the local CRAG queue so a 529 here is not read as provider overload (#1213).
    const queue = /runtime queue (timeout|is full)/i.exec(String(msg || ''))
    if (queue) {
      out.body.error.details = {
        source: 'local_kernel_queue',
        reason: queue[1].toLowerCase() === 'timeout' ? 'runtime_queue_timeout' : 'runtime_queue_full',
      }
    }
    return out
  }
  if (
    inboundCode === 'wrap_connection_error' ||
    (!Object.hasOwn(KERNEL_FAILURE_STATUS, inboundCode) && isWrapConnectionError(msg))
  ) {
    return makeError({
      type: ErrorType.API,
      code: 'wrap_connection_error',
      message: String(msg || 'wrap CLI connection error'),
      status: 503,
    })
  }

  // Anthropic sometimes returns literal "Error" — enrich for clients like RikkaHub
  if (!msg || String(msg).trim() === '' || /^error$/i.test(String(msg).trim())) {
    if (status === 429 || upType === 'rate_limit_error') {
      msg = 'Rate limit exceeded (upstream). Please retry later or switch account.'
    } else if (status === 401 || status === 403 || upType === 'authentication_error') {
      msg = 'Upstream authentication failed. OAuth credential may be expired.'
    } else if (status === 529 || upType === 'overloaded_error') {
      msg = 'Upstream overloaded. Please retry shortly.'
    } else if (upType) {
      msg = `Upstream error: ${upType} (HTTP ${status})`
    } else {
      msg = `Upstream HTTP ${status}`
    }
  }
  const request_id =
    body?.error?.request_id || body?.request_id || headers['request-id'] || headers['x-request-id'] || null
  if (inboundCode === ErrorCode.REFUSAL_GUARD) {
    const prior = body?.error?.details || {}
    return makeRefusalGuardError({
      requestId: request_id,
      blockedBy: prior.blocked_by,
      provider,
      sourceRequestId: prior.source_request_id,
      details: Object.fromEntries(
        ['reason', 'score', 'ban_reason'].filter((key) => Object.hasOwn(prior, key)).map((key) => [key, prior[key]]),
      ),
    })
  }
  // Authentication failures must remain credential errors even if an upstream
  // body happens to quote the Usage Policy wording.
  if (status === 401 || upType === 'authentication_error') {
    return makeError({
      type: ErrorType.UPSTREAM,
      code: ErrorCode.UPSTREAM_AUTH,
      message: String(msg),
      status: status === 403 ? 403 : 401,
      details: {
        upstream_type: upType,
        upstream_status: status,
        ...(body?.error?.upstream_code ? { upstream_code: body.error.upstream_code } : {}),
      },
      request_id,
    })
  }
  if (isThirdPartyClientMessage(msg)) {
    return makeThirdPartyClientError({
      requestId: request_id,
      upstreamMessage: msg,
      upstreamType: upType,
      upstreamStatus: status,
    })
  }
  if (isUsagePolicyErrorMessage(msg)) {
    return makeRefusalGuardError({
      requestId: request_id,
      provider,
      details: {
        upstream_type: upType,
        upstream_status: status,
      },
    })
  }
  if (inboundCode === ErrorCode.CONTENT_FILTER_REFUSAL) {
    return makeError({
      type: ErrorType.PERMISSION,
      code: ErrorCode.CONTENT_FILTER_REFUSAL,
      message: String(msg),
      status: 403,
      details: {
        upstream_type: upType,
        upstream_status: status,
        ...(body?.error?.upstream_code ? { upstream_code: body.error.upstream_code } : {}),
      },
      request_id,
    })
  }

  if (inboundCode === 'pool_forbidden') {
    return makeError({
      type: ErrorType.PERMISSION,
      code: 'pool_forbidden',
      message: String(msg || '无权访问目标分组池'),
      status: 403,
      request_id,
    })
  }

  if (status === 401 || status === 403 || upType === 'authentication_error') {
    return makeError({
      type: ErrorType.UPSTREAM,
      code: ErrorCode.UPSTREAM_AUTH,
      message: String(msg),
      status: status === 403 ? 403 : 401,
      details: {
        upstream_type: upType,
        upstream_status: status,
        ...(body?.error?.upstream_code ? { upstream_code: body.error.upstream_code } : {}),
      },
      request_id,
    })
  }

  if (status === 429 || upType === 'rate_limit_error') {
    const retryAfterSec = retryAfterSeconds(headers['retry-after'])
    return {
      ...makeError({
        type: ErrorType.RATE_LIMIT,
        code: ErrorCode.UPSTREAM_RATE_LIMIT,
        message: String(msg),
        status: 429,
        details: {
          upstream_type: upType,
          upstream_status: status,
          retry_after: headers['retry-after'] || null,
        },
        request_id,
      }),
      ...(retryAfterSec ? { retryAfterSec } : {}),
    }
  }

  if (inboundCode === 'crag_prompt_replace_empty_unsupported') {
    return makeError({
      type: ErrorType.OVERLOADED,
      code: 'crag_prompt_replace_empty_unsupported',
      message: String(msg),
      status: 503,
      details: { retryable: false },
      request_id,
    })
  }

  const sub503 =
    status === 503 ||
    inboundCode === ErrorCode.KERNEL_UNAVAILABLE ||
    inboundCode === ErrorCode.RUNTIME_QUEUE_FULL ||
    inboundCode === ErrorCode.RUNTIME_QUEUE_TIMEOUT ||
    inboundCode === ErrorCode.CONTINUATION_STORAGE_ERROR ||
    upType === ErrorCode.CONTINUATION_STORAGE_ERROR ||
    inboundCode === ErrorCode.TOOL_GRANT_STORAGE_ERROR ||
    inboundCode === 'tool_grant_wal_error' ||
    inboundCode === ErrorCode.STORAGE_UNAVAILABLE
      ? classify503Subcategory({ status, body, code: inboundCode, upstreamType: upType, message: msg })
      : null
  if (sub503) {
    const isOverloadOrLocal503 =
      sub503.source === 'local_slot_storage' ||
      sub503.source === 'local_kernel_queue' ||
      sub503.subCategory === ErrorCode.WORKER_PROCESS_EXIT ||
      sub503.subCategory === ErrorCode.PROVIDER_OVERLOADED
    const retryAfterSec = isOverloadOrLocal503 ? retryAfterSeconds(headers['retry-after']) || 1 : undefined
    return {
      ...makeError({
        type: isOverloadOrLocal503 ? ErrorType.OVERLOADED : ErrorType.UPSTREAM,
        code: sub503.subCategory,
        message:
          sub503.source === 'local_slot_storage' ||
          sub503.source === 'local_kernel_queue' ||
          sub503.subCategory === ErrorCode.WORKER_PROCESS_EXIT
            ? sub503.rootCause
            : String(msg),
        status: 503,
        details: {
          source: sub503.source,
          sub_category: sub503.subCategory,
          root_cause: sub503.rootCause,
          upstream_type: upType,
          upstream_status: status || 503,
          ...(body?.error?.upstream_code ? { upstream_code: body.error.upstream_code } : {}),
          ...(!isOverloadOrLocal503 ? terminalRelayDetails(status, body) : {}),
        },
        request_id,
      }),
      ...(retryAfterSec ? { retryAfterSec } : {}),
    }
  }

  if (status === 529 || (status !== 503 && upType === 'overloaded_error')) {
    return {
      ...makeError({
        type: ErrorType.OVERLOADED,
        code: ErrorCode.UPSTREAM_OVERLOADED,
        message: String(msg),
        status: 529,
        details: {
          upstream_type: upType,
          upstream_status: status,
          ...(body?.error?.upstream_code ? { upstream_code: body.error.upstream_code } : {}),
        },
        request_id,
      }),
      // Every 529 carries a Retry-After: the upstream's, else 1s.
      retryAfterSec: retryAfterSeconds(headers['retry-after']) || 1,
    }
  }

  if (isImageDimensionsTooLargeMessage(msg)) {
    return makeImageTooLargeError({
      requestId: request_id,
      param: body?.error?.param || undefined,
      details: {
        upstream_message: String(msg).slice(0, 300),
        upstream_type: upType,
        upstream_status: status,
      },
    })
  }

  if (inboundCode === ErrorCode.UPSTREAM_INVALID || status === 400 || upType === 'invalid_request_error') {
    return makeError({
      type: ErrorType.INVALID_REQUEST,
      code: ErrorCode.UPSTREAM_INVALID,
      message: String(msg),
      status:
        (inboundCode === ErrorCode.UPSTREAM_INVALID || upType === 'invalid_request_error') &&
        status >= 400 &&
        status < 500
          ? status
          : 400,
      param: body?.error?.param || undefined,
      details: {
        upstream_type: upType,
        upstream_status: status,
        ...(body?.error?.upstream_code ? { upstream_code: body.error.upstream_code } : {}),
        ...terminalRelayDetails(status, body),
      },
      request_id,
    })
  }

  const kernelStatus = KERNEL_FAILURE_STATUS[inboundCode]
  if (kernelStatus) {
    return makeError({
      type: ErrorType.UPSTREAM,
      code: inboundCode,
      message: String(msg),
      status: inboundCode === ErrorCode.UPSTREAM_ERROR && status >= 500 && status < 600 ? status : kernelStatus,
      details: {
        upstream_type: upType,
        upstream_status: status,
        ...(body?.error?.upstream_code ? { upstream_code: body.error.upstream_code } : {}),
      },
      request_id,
    })
  }

  if (
    inboundCode === 'incomplete_response' ||
    inboundCode === 'upstream_stream_incomplete' ||
    inboundCode === 'stream_incomplete' ||
    /ended before a valid terminal event|stream closed before message_stop|without visible output or stop_reason/i.test(
      String(msg || ''),
    )
  ) {
    return makeError({
      type: ErrorType.UPSTREAM,
      code: inboundCode === 'incomplete_response' ? ErrorCode.INCOMPLETE_RESPONSE : ErrorCode.UPSTREAM_ERROR,
      message: String(msg),
      status: 502,
      details: { upstream_type: upType, upstream_status: status, stream: 'incomplete' },
      request_id,
    })
  }

  if (
    inboundCode === ErrorCode.UPSTREAM_TIMEOUT ||
    status === 504 ||
    status === 408 ||
    (/timeout/i.test(String(msg)) && !/aborted|econnreset|cancel/i.test(String(msg)))
  ) {
    return makeError({
      type: ErrorType.TIMEOUT,
      code: ErrorCode.UPSTREAM_TIMEOUT,
      message: String(msg),
      status: 504,
      details: { upstream_status: status },
      request_id,
    })
  }

  return makeError({
    type: ErrorType.UPSTREAM,
    code: ErrorCode.UPSTREAM_ERROR,
    message: String(msg),
    status: status >= 400 && status < 600 ? status : 502,
    details: {
      upstream_type: upType,
      upstream_status: status,
      ...(body?.error?.upstream_code ? { upstream_code: body.error.upstream_code } : {}),
      ...terminalRelayDetails(status, body),
    },
    request_id,
  })
}

const STRICT_LOCAL_GATEWAY_CODES = new Set([
  ErrorCode.FABLE_REQUIRES_MAX,
  ErrorCode.DAILY_SESSION_LIMIT,
  ErrorCode.QUOTA_GUARD_REQUEST_TOO_LARGE,
  ErrorCode.SLOT_OAUTH_UNAVAILABLE,
  ErrorCode.CLUSTER_DELIVERY_UNCONFIRMED,
  ErrorCode.CLUSTER_SLOT_RECONNECTING,
  'slot_busy',
  'pool_exhausted',
  'account_pool_exhausted',
  'api_pool_exhausted',
  'pool_overloaded',
  'pool_wait_queue_full',
  'pool_queue_timeout',
  'pool_rate_limited',
  'pool_fable_rate_limited',
  'crag_prompt_replace_empty_unsupported',
  'crag_prompt_too_large',
  'pool_forbidden',
  'pool_unavailable',
  'no_available_account',
  'continuation_storage_error',
  'tool_grant_storage_error',
  'tool_grant_wal_error',
  'storage_unavailable',
  'runtime_queue_full',
  'runtime_queue_timeout',
  'worker_process_exit',
])

const SEMANTIC_TYPE_STATUS = Object.freeze({
  invalid_request_error: 400,
  authentication_error: 401,
  billing_error: 402,
  permission_error: 403,
  not_found_error: 404,
  request_too_large: 413,
  rate_limit_error: 429,
  api_error: 500,
  timeout_error: 504,
  overloaded_error: 529,
})

/**
 * Strict passthrough error mapper for `crag_strict_passthrough === true`:
 * - Gateway-local errors (pool exhaustion, license, quota guard, client cancel,
 *   slot OAuth unavailable) keep gateway error semantics via `mapUpstreamError`.
 * - Upstream/Anthropic errors preserve exact HTTP status, verbatim Anthropic
 *   `{ type: "error", error: { type, message, ... }, request_id }` envelope,
 *   full untruncated message (no Chinese localization / no `upstream_error` rewrite),
 *   and upstream response headers for forwarding.
 */
export function passthroughUpstreamError(status, body, headers = {}, options) {
  const inboundCode = String(body?.error?.code || '')
  const rawMsg =
    body?.error?.message ??
    (typeof body?.error === 'string' ? body.error : null) ??
    (typeof body?.message === 'string' ? body.message : null) ??
    (typeof body?.raw === 'string' ? body.raw : null) ??
    null
  const inboundType = String(body?.error?.type || '')
  if (
    extractCragLicenseCode(body) ||
    STRICT_LOCAL_GATEWAY_CODES.has(inboundCode) ||
    inboundType === ErrorCode.CONTINUATION_STORAGE_ERROR ||
    inboundType === ErrorCode.TOOL_GRANT_STORAGE_ERROR ||
    inboundType === 'tool_grant_wal_error' ||
    isClientCancelledCode(inboundCode, rawMsg) ||
    (inboundCode === ErrorCode.REFUSAL_GUARD && body?.error?.details?.blocked_by !== 'upstream')
  ) {
    return { ...mapUpstreamError(status, body, headers, options), headers }
  }
  const rawErr = body?.error && typeof body.error === 'object' && !Array.isArray(body.error) ? { ...body.error } : {}
  const upType =
    (typeof rawErr.type === 'string' && rawErr.type.trim()) ||
    (typeof body?.type === 'string' && body.type !== 'error' && body.type !== 'message' ? body.type : null) ||
    'api_error'
  const message = rawMsg != null ? String(rawMsg) : `Upstream HTTP ${status || 502}`
  const requestId = body?.request_id || rawErr.request_id || headers['request-id'] || headers['Request-Id'] || null
  const errorPayload = { ...rawErr, type: upType, message }
  delete errorPayload.request_id
  const numericStatus = Number(status)
  const resolvedStatus =
    Number.isInteger(numericStatus) && numericStatus >= 400 && numericStatus < 600
      ? numericStatus
      : SEMANTIC_TYPE_STATUS[upType] || 502
  const retryAfterSec = retryAfterSeconds(headers['retry-after'] ?? headers['Retry-After'])
  return {
    status: resolvedStatus,
    body: {
      type: 'error',
      error: errorPayload,
      ...(requestId ? { request_id: String(requestId) } : {}),
    },
    headers,
    ...(retryAfterSec ? { retryAfterSec } : {}),
  }
}

/**
 * Validate protocol request body before convert/upstream.
 * @returns {{ ok: true, body } | { ok: false, errorResult }}
 */
export function validateRequestBody(protocol, body) {
  if (body == null || typeof body !== 'object' || Array.isArray(body)) {
    return {
      ok: false,
      errorResult: makeError({
        type: ErrorType.INVALID_REQUEST,
        code: ErrorCode.EMPTY_BODY,
        message: 'Request body must be a JSON object',
        status: 400,
      }),
    }
  }

  // model
  if (!body.model || typeof body.model !== 'string' || !body.model.trim()) {
    return {
      ok: false,
      errorResult: makeError({
        type: ErrorType.INVALID_REQUEST,
        code: ErrorCode.MODEL_REQUIRED,
        message: 'model is required and must be a non-empty string',
        param: 'model',
        status: 400,
      }),
    }
  }

  if (protocol === 'openai.chat' || protocol === 'anthropic.messages') {
    if (!Array.isArray(body.messages)) {
      return {
        ok: false,
        errorResult: makeError({
          type: ErrorType.INVALID_REQUEST,
          code: ErrorCode.INVALID_MESSAGES,
          message: 'messages must be an array',
          param: 'messages',
          status: 400,
        }),
      }
    }
    if (body.messages.length === 0) {
      return {
        ok: false,
        errorResult: makeError({
          type: ErrorType.INVALID_REQUEST,
          code: ErrorCode.INVALID_MESSAGES,
          message: 'messages must contain at least one item',
          param: 'messages',
          status: 400,
        }),
      }
    }
    for (let i = 0; i < body.messages.length; i++) {
      const m = body.messages[i]
      if (!m || typeof m !== 'object') {
        return {
          ok: false,
          errorResult: makeError({
            type: ErrorType.INVALID_REQUEST,
            code: ErrorCode.INVALID_MESSAGES,
            message: `messages[${i}] must be an object`,
            param: `messages[${i}]`,
            status: 400,
          }),
        }
      }
      if (!m.role || typeof m.role !== 'string') {
        return {
          ok: false,
          errorResult: makeError({
            type: ErrorType.INVALID_REQUEST,
            code: ErrorCode.MISSING_FIELD,
            message: `messages[${i}].role is required`,
            param: `messages[${i}].role`,
            status: 400,
          }),
        }
      }
      if (m.content == null && !m.tool_calls && m.clear_at == null && m.output_config == null) {
        return {
          ok: false,
          errorResult: makeError({
            type: ErrorType.INVALID_REQUEST,
            code: ErrorCode.MISSING_FIELD,
            message: `messages[${i}].content is required (unless tool_calls present)`,
            param: `messages[${i}].content`,
            status: 400,
          }),
        }
      }
    }
  }

  if (protocol === 'openai.completions') {
    const prompt = body.prompt
    const ok = typeof prompt === 'string' ? prompt.length > 0 : Array.isArray(prompt) && prompt.length > 0
    if (!ok) {
      return {
        ok: false,
        errorResult: makeError({
          type: ErrorType.INVALID_REQUEST,
          code: ErrorCode.MISSING_FIELD,
          message: 'prompt is required for Completions API',
          param: 'prompt',
          status: 400,
        }),
      }
    }
  }

  if (protocol === 'openai.responses') {
    // input can be string or array; or messages
    if (body.input == null && !Array.isArray(body.messages)) {
      return {
        ok: false,
        errorResult: makeError({
          type: ErrorType.INVALID_REQUEST,
          code: ErrorCode.MISSING_FIELD,
          message: 'input (or messages) is required for Responses API',
          param: 'input',
          status: 400,
        }),
      }
    }
  }

  if (protocol === 'anthropic.messages') {
    if (body.max_tokens != null && (typeof body.max_tokens !== 'number' || body.max_tokens < 1)) {
      return {
        ok: false,
        errorResult: makeError({
          type: ErrorType.INVALID_REQUEST,
          code: ErrorCode.INVALID_FIELD,
          message: 'max_tokens must be a positive number',
          param: 'max_tokens',
          status: 400,
        }),
      }
    }
  }

  return { ok: true, body }
}

/** Inspect body for error diagnostics (safe summary, no secrets) */
export function inspectRequestBody(body) {
  if (body == null) return { empty: true }
  if (typeof body !== 'object') return { type: typeof body }
  return {
    keys: Object.keys(body).sort(),
    model: body.model ?? null,
    stream: !!body.stream,
    messages_count: Array.isArray(body.messages) ? body.messages.length : null,
    has_input: body.input != null,
    has_tools: Array.isArray(body.tools) && body.tools.length > 0,
    has_system:
      body.system != null || (Array.isArray(body.messages) && body.messages.some((m) => m?.role === 'system')),
    max_tokens: body.max_tokens ?? body.max_output_tokens ?? null,
  }
}

export function mapModelError(modelCheck) {
  const e = modelCheck.error || {}
  return makeError({
    type: e.type || ErrorType.INVALID_REQUEST,
    code: e.code || ErrorCode.MODEL_NOT_SUPPORTED,
    message: e.message || 'Model not supported',
    param: e.param || 'model',
    status: 400,
  })
}
