/**
 * Pure-function Single Source of Truth (SSOT) for Gemini attempt failure
 * classification, circuit-breaker gating, scheduler failure reporting,
 * catalog invalidation, and attempt error scopes.
 *
 * Zero side effects; mirrors Anthropic's `src/lib/pool/upstream-error-policy.mjs`
 * and stamps the shared `FailureDecision` contract via `attachFailureDecision`.
 */

import {
  GEMINI_CONTEXT_OVERFLOW_REASON,
  LOCAL_WORKER_VALIDATION_CODES,
  MAX_QUOTA_RETRY_AFTER_MS,
  isGeminiContextOverflowMessage,
  isGeminiCooldownFastFailMessage,
  isIndividualQuotaReachedMessage,
  parseRetryDurationMs,
} from './direct-client.mjs'
import { quotaGroupForModel } from './model-catalog.mjs'
import { attachFailureDecision } from '../pool/unit-decision.mjs'
import { shouldContinue } from '../pool/upstream-error-policy.mjs'
import { classifyErrorClass } from '../scheduler/scheduler-runtime.mjs'

export { shouldContinue }

export const NON_CIRCUIT_FAILURES = new Set([
  'gemini_quota_exhausted',
  'gemini_content_rejected',
  'gemini_upstream_unavailable',
  'gemini_inference_invalid_output',
  'gemini_oauth_required',
  'gemini_api_key_invalid',
  'gemini_model_unavailable',
  'gemini_invalid_request',
  'context_length_exceeded',
  'conversation_not_found',
  'gemini_unsupported_turn',
  'gemini_inference_tool_blocked',
  'gemini_inference_output_limit',
  'gemini_inference_cancelled',
  'gemini_session_conflict',
  'gemini_tool_call_required',
  'gemini_native_config_invalid',
  'gemini_proxy_error',
  'gemini_proxy_unavailable',
  'gemini_proxy_calibration_mismatch',
  'gemini_operation_busy',
  'gemini_maintenance_draining',
  'gemini_host_unavailable',
  'gemini_host_socket_missing',
  'gemini_host_socket_refused',
  'gemini_native_worker_unavailable',
  'gemini_native_bridge_timeout',
  'gemini_inference_start_failed',
  'gemini_inference_timeout',
  'gemini_client_unsupported',
  'license_required',
  'license_expired',
  'license_not_yet_valid',
  'license_invalid',
  'license_binding_mismatch',
  'license_payload_key_mismatch',
  'license_unconfigured',
  'gemini_subscription_sync_pending',
])

export const NON_RETRYABLE_GEMINI_CODES = new Set([
  'gemini_invalid_request',
  'context_length_exceeded',
  'conversation_not_found',
  'gemini_unsupported_turn',
  'gemini_inference_tool_blocked',
  'gemini_inference_bad_input',
  'gemini_inference_output_limit',
  'gemini_tool_call_required',
  'gemini_model_unavailable',
  'gemini_api_key_invalid',
  'gemini_proxy_calibration_mismatch',
  'gemini_native_config_invalid',
  'gemini_subscription_sync_pending',
  'gemini_content_rejected',
  'license_required',
  'license_expired',
  'license_not_yet_valid',
  'license_invalid',
  'license_binding_mismatch',
  'license_payload_key_mismatch',
  'license_unconfigured',
])

export const FAILOVER_ERRORS = new Set([
  'gemini_upstream_unavailable',
  'gemini_account_verification_required',
  'gemini_location_unsupported',
  'gemini_client_unsupported',
  'gemini_account_ineligible',
  'gemini_account_suspended',
  'gemini_auth_failed',
  'gemini_oauth_required',
  'gemini_operation_busy',
  'gemini_proxy_unavailable',
  'gemini_proxy_error',
  'gemini_native_worker_unavailable',
  'gemini_native_bridge_timeout',
  'gemini_inference_start_failed',
  'gemini_inference_failed',
  'gemini_inference_timeout',
  'gemini_inference_invalid_output',
  'gemini_host_protocol_error',
])

export const ACCOUNT_WIDE_COOLDOWN_ERRORS = new Set([
  'gemini_account_verification_required',
  'gemini_location_unsupported',
  'gemini_account_ineligible',
  'gemini_account_suspended',
  'gemini_auth_failed',
  'gemini_oauth_required',
])

const CATALOG_INVALIDATING_ERRORS = new Set([
  'gemini_proxy_unavailable',
  'gemini_model_unavailable',
  'gemini_oauth_required',
  'gemini_auth_failed',
  'gemini_account_suspended',
  'gemini_account_ineligible',
  'gemini_account_verification_required',
  'gemini_location_unsupported',
  'gemini_host_protocol_error',
  'gemini_environment_conflict',
])

const LOCAL_WORKER_UNAVAILABLE_CODES = new Set([
  'gemini_native_worker_unavailable',
  'gemini_native_bridge_timeout',
  'gemini_inference_start_failed',
])

const TRANSIENT_SAME_ACCOUNT_CODES = new Set([
  'gemini_proxy_error',
  'gemini_proxy_unavailable',
  'gemini_inference_invalid_output',
  'gemini_upstream_unavailable',
  'gemini_inference_timeout',
  'gemini_inference_failed',
  'gemini_host_protocol_error',
  'gemini_native_worker_unavailable',
  'gemini_native_bridge_timeout',
  'gemini_inference_start_failed',
])

const PROXY_EDGE_403_RE = /<html|<!doctype|cloudflare|cf-ray|just a moment|\bproxy\b/i
const ACCOUNT_WIDE_QUOTA_RE =
  /account_quota_exhausted|insufficient_g1_credits_balance|individual\s+quota\s+reached|plan limit|hit your limit|daily limit|weekly limit|subscription quota/i
const TOS_DISABLED_TEXT_RE =
  /terms of service|service has been disabled in this account|违反服务条款|因违反服务条款已停用/i
const ACCOUNT_SUSPENDED_TEXT_RE = /\baccount\s+(?:has been\s+|is\s+)?(?:suspended|disabled|banned)\b/i
const ORG_DISABLED_TEXT_RE = /organization has been disabled/i

const SLOT_BUSY_RETRY_AFTER_SEC = 2
const TRANSIENT_TRANSPORT_RETRY_AFTER_SEC = 3
const TRANSIENT_SERVER_5XX_RETRY_AFTER_SEC = 5
const PROVIDER_OVERLOADED_RETRY_AFTER_SEC = 5
export const QUOTA_EXHAUSTED_MIN_COOLDOWN_SEC = 60
export const QUOTA_EXHAUSTED_MIN_COOLDOWN_MS = QUOTA_EXHAUSTED_MIN_COOLDOWN_SEC * 1000
export const QUOTA_EXHAUSTED_MAX_COOLDOWN_SEC = 30 * 86_400
export const QUOTA_EXHAUSTED_MAX_COOLDOWN_MS = QUOTA_EXHAUSTED_MAX_COOLDOWN_SEC * 1000
export const RATE_LIMIT_MAX_COOLDOWN_SEC = 300
export const RATE_LIMIT_MAX_COOLDOWN_MS = RATE_LIMIT_MAX_COOLDOWN_SEC * 1000
export const TARGETED_QUOTA_PAUSE_MIN_SEC = QUOTA_EXHAUSTED_MIN_COOLDOWN_SEC
export const TARGETED_QUOTA_PAUSE_MIN_MS = QUOTA_EXHAUSTED_MIN_COOLDOWN_MS
const TARGETED_QUOTA_PAUSE_MAX_MS = MAX_QUOTA_RETRY_AFTER_MS
const RETRY_WAIT_MS_RE = /\b(?:retry\s+requires|provider\s+requested)\s+(\d{1,9})\s*ms\s+wait\b/i
const RETRY_AFTER_MS_KV_RE = /\bretry-after-ms\s*=\s*(\d{1,9})\b/i
const RETRY_EXCEEDS_MAX_DELAY_RE = /exceeds\s+retry\.maxDelayMs/i
const RESOURCE_EXHAUSTED_CHECK_QUOTA_RE = /resource\s+has\s+been\s+exhausted\s*\(\s*e\.g\.\s*check\s+quota\s*\)/i
const REPEATED_REQUEST_429_RE = /the\s+upstream\s+keeps\s+rejecting\s+this\s+exact\s+request\s+with\s+429/i
const RESOURCE_EXHAUSTED_MARKER_RE = /\bresource_exhausted\b|\bgemini_quota_exhausted\b/i
const UPSTREAM_NO_CAPACITY_RE = /\bno capacity available\b|\bmodel_capacity_exhausted\b/i
function validHttpStatus(value) {
  return Number.isInteger(value) && value >= 100 && value <= 599 ? value : null
}

function parseFailureRetryAfterMs(failure) {
  if (Number.isFinite(failure?.retryAfterMs) && failure.retryAfterMs > 0) {
    return Math.min(TARGETED_QUOTA_PAUSE_MAX_MS, Math.round(failure.retryAfterMs))
  }
  const sec = Number(failure?.retryAfter)
  if (Number.isFinite(sec) && sec > 0) {
    return Math.min(TARGETED_QUOTA_PAUSE_MAX_MS, Math.round(sec * 1000))
  }
  const msg = String(failure?.message || '')
  if (msg) {
    const parsed = parseRetryDurationMs(msg)
    if (parsed != null) return parsed
  }
  return null
}

/**
 * Match Google's long-wait / repeated-rejection / account-level 429 quota exhaustion:
 * - `Google API error (429): ... Resource has been exhausted (e.g. check quota) ... RESOURCE_EXHAUSTED / gemini_quota_exhausted`
 * - `Retry failed after ... (Retry requires|Provider requested) <N>ms wait, exceeds retry.maxDelayMs (...)`
 * - `The upstream keeps rejecting this exact request with 429`
 * Excludes local errors and content rejections.
 */
export function isTargetedGeminiQuotaPauseFailure(failure, attemptUpstreamStatus = failure?.upstreamStatus) {
  if (!failure || typeof failure !== 'object') return false
  const code = String(failure.code || '')
  if (code === 'gemini_content_rejected' || failure.contentRejected === true) return false
  const status = validHttpStatus(attemptUpstreamStatus ?? failure.upstreamStatus ?? failure.status)
  if (isLocalGeminiFailure(failure, code, status)) return false
  const msg = String(failure.message || '')
  const upstreamReason = String(failure.upstreamReason || '')
    .trim()
    .toLowerCase()
  const hasQuotaSignal =
    code === 'gemini_quota_exhausted' ||
    status === 429 ||
    upstreamReason === 'gemini_quota_exhausted' ||
    /\bcode\s*429\b|\(429\)/i.test(msg)
  if (!hasQuotaSignal) return false
  if (
    RESOURCE_EXHAUSTED_CHECK_QUOTA_RE.test(msg) &&
    (RESOURCE_EXHAUSTED_MARKER_RE.test(msg) ||
      code === 'gemini_quota_exhausted' ||
      upstreamReason === 'gemini_quota_exhausted')
  ) {
    return true
  }
  if ((RETRY_WAIT_MS_RE.test(msg) || RETRY_AFTER_MS_KV_RE.test(msg)) && RETRY_EXCEEDS_MAX_DELAY_RE.test(msg)) {
    return true
  }
  if (
    REPEATED_REQUEST_429_RE.test(msg) &&
    (RESOURCE_EXHAUSTED_MARKER_RE.test(msg) ||
      code === 'gemini_quota_exhausted' ||
      upstreamReason === 'gemini_quota_exhausted' ||
      status === 429)
  ) {
    return true
  }
  return false
}

export function resolveTargetedGeminiQuotaPauseMs(failure, { defaultMs = QUOTA_EXHAUSTED_MIN_COOLDOWN_MS } = {}) {
  const parsed = parseFailureRetryAfterMs(failure)
  if (parsed != null) {
    return Math.min(QUOTA_EXHAUSTED_MAX_COOLDOWN_MS, Math.max(1000, parsed))
  }
  const fallback = Number(defaultMs)
  return Number.isFinite(fallback) && fallback >= 1000
    ? Math.min(QUOTA_EXHAUSTED_MAX_COOLDOWN_MS, Math.round(fallback))
    : QUOTA_EXHAUSTED_MIN_COOLDOWN_MS
}

/**
 * Gemini, Argon and third-party (Claude/GPT) models draw on separate Antigravity quota groups, so a quota 429 —
 * including account-level wording such as "Individual quota reached" or a weekly limit — only proves that the
 * request's own group is depleted. Cool that group and keep the account routable for the other groups; fall back
 * to the whole account (`*`) only when the request's group is unknown.
 */
export function resolveGeminiCooldownScope(model = null, { accountWide = false, quotaGroup = null } = {}) {
  const explicitGroup = typeof quotaGroup === 'string' && quotaGroup.trim() ? quotaGroup.trim() : null
  const group = explicitGroup || (typeof model === 'string' && model.trim() ? quotaGroupForModel(model) : null)
  if (group) return `group:${group}`
  return accountWide ? '*' : null
}

const HARD_QUOTA_UPSTREAM_REASONS = new Set([
  'QUOTA_EXHAUSTED',
  'MODEL_QUOTA_EXHAUSTED',
  'INSUFFICIENT_G1_CREDITS_BALANCE',
  'ACCOUNT_QUOTA_EXHAUSTED',
])

export function isHardGeminiQuotaExhausted(
  failure,
  attemptUpstreamStatus = failure?.upstreamStatus,
  retryAfterMs = parseFailureRetryAfterMs(failure),
) {
  if (!failure || typeof failure !== 'object') return false
  if (isAccountWideGeminiQuota(failure)) return true
  const reasonUpper = String(failure.upstreamReason || '')
    .trim()
    .toUpperCase()
  if (HARD_QUOTA_UPSTREAM_REASONS.has(reasonUpper)) return true
  if (isTargetedGeminiQuotaPauseFailure(failure, attemptUpstreamStatus)) return true
  if (Number.isFinite(retryAfterMs) && retryAfterMs > 60_000) return true
  return false
}

/**
 * Only local tool validators can exempt a failure from node health penalties.
 * An upstream error spoofing the same code/reason retains normal attribution.
 */
export function isLocalToolContractFailure(failure) {
  return (
    failure?.localError === true &&
    (failure.code === 'gemini_tool_call_required' ||
      (failure.code === 'gemini_inference_invalid_output' &&
        ['undeclared_tool_call', 'disallowed_tool_call'].includes(failure.upstreamReason)))
  )
}

export function isLocalBridgeDisconnectFailure(
  failure,
  failureCode = failure?.code,
  attemptUpstreamStatus = failure?.upstreamStatus,
) {
  if (failure?.bridgeDisconnected === true) return true
  if (
    failureCode === 'gemini_inference_failed' &&
    (attemptUpstreamStatus == null || attemptUpstreamStatus === 502) &&
    /native bridge disconnected/i.test(String(failure?.message || ''))
  ) {
    return true
  }
  return false
}

const LOCAL_GEMINI_ERROR_CODES = new Set([
  'gemini_unsupported_turn',
  'gemini_subscription_sync_pending',
  'gemini_operation_busy',
  'gemini_maintenance_draining',
  'gemini_proxy_error',
  'gemini_proxy_unavailable',
  'gemini_host_protocol_error',
  'gemini_host_unavailable',
  'gemini_host_socket_missing',
  'gemini_host_socket_refused',
  'gemini_native_worker_unavailable',
  'gemini_native_bridge_timeout',
  'gemini_inference_start_failed',
  'gemini_native_config_invalid',
  'gemini_proxy_calibration_mismatch',
  'gemini_session_conflict',
  'conversation_not_found',
])

export const MAINTENANCE_DRAIN_CODES = new Set([
  'gemini_maintenance_draining',
])

const MAINTENANCE_RESTART_HOST_CODES = new Set([
  'gemini_host_unavailable',
  'gemini_host_socket_missing',
  'gemini_host_socket_refused',
  'gemini_native_worker_unavailable',
  'gemini_inference_start_failed',
])

const MAINTENANCE_DRAIN_WORKER_CODES = new Set([
  'gemini_maintenance_draining',
  'acp_worker_draining',
  'kernel_stopping',
])

/**
 * True when a Gemini pre-TTFB failure indicates the host or native worker is
 * draining/restarting for maintenance and should wait-and-retry without
 * penalizing account health, circuit breakers, cooldowns, or risk state.
 */
export function isGeminiMaintenanceRecoveryFailure(
  failure,
  failureCode = failure?.code,
  { allowRestartDisconnect = false } = {},
) {
  if (!failure || typeof failure !== 'object') return false
  const code = String(failureCode || '')
  const workerCode = String(failure.workerCode || '')
  if (
    MAINTENANCE_DRAIN_CODES.has(code) ||
    failure.maintenanceDraining === true ||
    MAINTENANCE_DRAIN_WORKER_CODES.has(workerCode)
  ) {
    return true
  }
  if (!allowRestartDisconnect) return false
  return (
    MAINTENANCE_RESTART_HOST_CODES.has(code) ||
    failure.localSocketReset === true ||
    isLocalBridgeDisconnectFailure(failure, code, failure.upstreamStatus)
  )
}

/**
 * True when a Gemini failure originates from local gateway/worker validation,
 * licensing, proxy/host transport, or bridge teardown rather than a real Google
 * upstream rejection. Never trusts arbitrary wire JSON `localError` fields.
 */
export function isLocalGeminiFailure(
  failure,
  failureCode = failure?.code,
  attemptUpstreamStatus = failure?.upstreamStatus,
) {
  if (!failure || typeof failure !== 'object') return false
  if (failure.localError === true) return true
  const code = String(failureCode || '')
  const workerCode = String(failure.workerCode || '')
  return (
    code.startsWith('license_') ||
    LOCAL_GEMINI_ERROR_CODES.has(code) ||
    LOCAL_WORKER_VALIDATION_CODES.has(workerCode) ||
    failure.proxyEdgeForbidden === true ||
    isLocalBridgeDisconnectFailure(failure, code, attemptUpstreamStatus)
  )
}

/**
 * Context-window overflow of the request itself (CRAGGemini agy "maxMessageTokens must be
 * positive"): the same history fails on every slot, so it is a request fault, not slot health.
 */
export function isGeminiContextOverflowFailure(failure) {
  if (!failure || typeof failure !== 'object') return false
  return (
    failure.details?.reason === GEMINI_CONTEXT_OVERFLOW_REASON ||
    failure.code === GEMINI_CONTEXT_OVERFLOW_REASON ||
    failure.workerCode === GEMINI_CONTEXT_OVERFLOW_REASON ||
    isGeminiContextOverflowMessage(failure.message)
  )
}

export function isAccountWideGeminiQuota(failure) {
  const hay = `${failure?.upstreamReason || ''} ${failure?.message || ''}`
  return ACCOUNT_WIDE_QUOTA_RE.test(hay)
}

export function isIndividualQuotaReachedFailure(failure) {
  if (!failure || typeof failure !== 'object') return false
  return isIndividualQuotaReachedMessage(failure.message) || isIndividualQuotaReachedMessage(failure.upstreamReason)
}

/**
 * Only confirmed account suspension or Terms-of-Service disablement earns
 * `permanent_ban`. Recoverable 403s (region, browser verification, tier or
 * generic ineligibility, unknown PERMISSION_DENIED) stay `auth_error`.
 */
export function isConfirmedPermanentBan403(failure, code = String(failure?.code || '')) {
  if (code === 'gemini_account_suspended') return true
  const reasonUpper = String(failure?.upstreamReason || '')
    .trim()
    .toUpperCase()
  if (reasonUpper === 'ACCOUNT_SUSPENDED') return true
  if (reasonUpper === 'GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT') return false
  const message = String(failure?.message || '')
  if (code === 'gemini_account_ineligible') {
    if (reasonUpper === 'TOS_VIOLATION') return true
    return (
      TOS_DISABLED_TEXT_RE.test(message) ||
      ACCOUNT_SUSPENDED_TEXT_RE.test(message) ||
      ORG_DISABLED_TEXT_RE.test(message)
    )
  }
  if (code === 'gemini_account_verification_required' || code === 'gemini_location_unsupported') {
    return false
  }
  return (
    reasonUpper === 'TOS_VIOLATION' ||
    TOS_DISABLED_TEXT_RE.test(message) ||
    ACCOUNT_SUSPENDED_TEXT_RE.test(message) ||
    ORG_DISABLED_TEXT_RE.test(message)
  )
}

/**
 * Shared error class, minus its `permanent_ban`: that keyword match also covers region, verification
 * and revoked-grant faults, which a recheck or re-authorization fixes. Only
 * `isConfirmedPermanentBan403` may ban a Gemini account.
 */
function geminiErrorClass(fields) {
  const errorClass = classifyErrorClass(fields)
  return errorClass === 'permanent_ban' ? 'auth_error' : errorClass
}

function classifyGeminiFailureRaw(
  failure,
  { attemptUpstreamStatus = null, model = null, quotaGroup = null, quotaCooldownMs = null, now = Date.now() } = {},
) {
  const code = String(failure?.code || 'gemini_inference_failed')
  const workerCode = String(failure?.workerCode || '')
  const message = String(failure?.message || '')
  const upstreamStatus = validHttpStatus(attemptUpstreamStatus) ?? validHttpStatus(failure?.upstreamStatus)
  const httpStatus = upstreamStatus ?? validHttpStatus(failure?.status) ?? 0
  const isLocalTool = isLocalToolContractFailure(failure)
  const isBridgeDisconnect = isLocalBridgeDisconnectFailure(failure, code, upstreamStatus)
  const retryAfterMs = parseFailureRetryAfterMs(failure)

  // 1. Client cancellation
  if (code === 'gemini_inference_cancelled') {
    return {
      scope: 'client_lifecycle',
      action: 'stop',
      reason: 'client_cancelled',
      cooldownUntil: null,
      retrySameAccount: false,
      circuit: false,
      schedulerErrorClass: 'client4xx',
    }
  }

  // 1b. Context-window overflow: request-side, no failover, no circuit, no node penalty
  if (isGeminiContextOverflowFailure(failure)) {
    return {
      scope: 'request',
      action: 'stop',
      reason: GEMINI_CONTEXT_OVERFLOW_REASON,
      cooldownUntil: null,
      retrySameAccount: false,
      circuit: false,
      schedulerErrorClass: 'context_too_long',
    }
  }

  // 2. License / subscription sync failures: stop without failover or circuit trip
  if (code.startsWith('license_') || code === 'gemini_subscription_sync_pending') {
    return {
      scope: 'request',
      action: 'stop',
      reason: code,
      cooldownUntil: null,
      retrySameAccount: false,
      circuit: false,
      schedulerErrorClass: 'client4xx',
    }
  }

  // 3. Content policy refusal (429 content_rejected)
  if (code === 'gemini_content_rejected' || failure?.contentRejected === true) {
    return {
      scope: 'request',
      action: 'stop',
      reason: 'content_policy_refusal',
      cooldownUntil: null,
      retrySameAccount: false,
      rememberRefusal: true,
      refusalTtlMs: 0,
      circuit: false,
      schedulerErrorClass: 'refusal',
    }
  }

  // 4. Local tool contract failures (exempt from circuit & node cooldown;
  //    undeclared/disallowed tool calls may switch account but never short-retry same account)
  if (isLocalTool) {
    const canFailover = code !== 'gemini_tool_call_required' && failure?.failoverable !== false
    return {
      scope: 'request',
      action: canFailover ? 'continue' : 'stop',
      reason: code === 'gemini_tool_call_required' ? 'gemini_tool_call_required' : failure.upstreamReason || code,
      cooldownUntil: null,
      retrySameAccount: false,
      circuit: false,
      schedulerErrorClass: 'request_protocol',
    }
  }

  // 5. Explicit worker non-retryable / non-failover contracts
  if (workerCode === 'partial_output_nonretryable') {
    return {
      scope: 'stream',
      action: 'stop',
      reason: 'partial_output_nonretryable',
      cooldownUntil: null,
      retrySameAccount: false,
      circuit: false,
      schedulerErrorClass: 'request_protocol',
    }
  }

  if (workerCode === 'acp_builtin_tool_denied') {
    return {
      scope: 'request',
      action: 'stop',
      reason: 'acp_builtin_tool_denied',
      cooldownUntil: null,
      retrySameAccount: failure?.retryable !== false,
      failoverable: false,
      circuit: false,
      schedulerErrorClass: 'request_protocol',
    }
  }

  if (code === 'gemini_session_conflict') {
    return {
      scope: 'request',
      action: 'stop',
      reason: 'gemini_session_conflict',
      cooldownUntil: null,
      retrySameAccount: false,
      circuit: false,
      schedulerErrorClass: 'request_protocol',
    }
  }

  // 6. Local request / model unavailable / explicit non-failover errors (zero circuit, zero failover)
  //    Let 429 / gemini_quota_exhausted fall through to §10 so quota vs transient rate_limit429
  //    classification, cooldownScope, cooldownMs, and breakSessionStickiness remain intact.
  const isQuotaOr429 = code === 'gemini_quota_exhausted' || upstreamStatus === 429
  if (
    !isQuotaOr429 &&
    (failure?.failoverable === false ||
      (failure?.failoverable !== true &&
        (NON_RETRYABLE_GEMINI_CODES.has(code) ||
          upstreamStatus === 400 ||
          upstreamStatus === 413 ||
          upstreamStatus === 422)))
  ) {
    return {
      scope: 'request',
      action: 'stop',
      reason: code,
      cooldownUntil: null,
      retrySameAccount: false,
      circuit: false,
      schedulerErrorClass: geminiErrorClass({
        status: httpStatus,
        errorCode: code,
        reason: failure?.upstreamReason || '',
      }),
    }
  }

  // 6b. Host maintenance drain / restart: wait-and-retry without health, cooldown, or circuit penalty
  if (isGeminiMaintenanceRecoveryFailure(failure, code)) {
    return {
      scope: 'maintenance',
      action: 'continue',
      reason: 'gemini_maintenance_draining',
      cooldownUntil: null,
      retrySameAccount: true,
      circuit: false,
      exemptAttemptError: true,
      exemptAccountHealth: true,
      schedulerErrorClass: 'kernel_busy',
    }
  }

  // 7. Local worker busy / unavailable / bridge disconnect — MUST precede generic 503/529
  if (code === 'gemini_operation_busy') {
    return {
      scope: 'worker',
      action: 'continue',
      reason: 'slot_busy',
      cooldownUntil: null,
      retrySameAccount: false,
      circuit: false,
      schedulerErrorClass: 'server5xx',
    }
  }

  if (LOCAL_WORKER_UNAVAILABLE_CODES.has(code)) {
    return {
      scope: 'worker',
      action: 'continue',
      reason: code,
      cooldownUntil: null,
      retrySameAccount: false,
      circuit: false,
      schedulerErrorClass: code === 'gemini_native_bridge_timeout' ? 'timeout' : 'server5xx',
    }
  }

  if (isBridgeDisconnect) {
    return {
      scope: 'worker',
      action: 'continue',
      reason: 'bridge_disconnected',
      cooldownUntil: null,
      retrySameAccount: false,
      circuit: false,
      schedulerErrorClass: 'transport',
    }
  }

  // 8. Proxy / edge 403 and proxy transport failures: retryable, never cool down or trip the account
  const isEdge403 = failure?.proxyEdgeForbidden === true || (upstreamStatus === 403 && PROXY_EDGE_403_RE.test(message))
  if (code === 'gemini_proxy_error' || code === 'gemini_proxy_unavailable' || isEdge403) {
    return {
      scope: 'proxy',
      action: 'continue',
      reason: isEdge403 ? 'proxy_or_edge_forbidden' : 'proxy_transport_failure',
      cooldownUntil: null,
      retrySameAccount: true,
      circuit: false,
      schedulerErrorClass: 'transport',
    }
  }

  // 9. Explicit upstream overloaded (gemini_upstream_unavailable)
  if (code === 'gemini_upstream_unavailable') {
    return {
      scope: 'provider',
      action: 'continue',
      reason: 'provider_overloaded',
      cooldownUntil: retryAfterMs != null ? now + retryAfterMs : null,
      retrySameAccount: true,
      circuit: false,
      schedulerErrorClass: 'overloaded529',
    }
  }

  // 10. Quota / rate limit (429 / gemini_quota_exhausted):
  //     Never force-disconnect (unschedule) accounts on 429, and NEVER failover to a second
  //     account within the same request (`action: 'stop'`, `failoverable: false`) so one
  //     poisoned/NSFW prompt cannot burn multiple accounts or trigger cascading 403 verification.
  //     Still report the account's cooldown scope and break session stickiness.
  if (code === 'gemini_quota_exhausted' || upstreamStatus === 429) {
    const individualQuota = isIndividualQuotaReachedFailure(failure)
    const isCooldownCode = [failure?.code, failure?.workerCode, failure?.upstreamCode].some(
      (c) => typeof c === 'string' && c.trim().toLowerCase() === 'cooldown_fast_fail',
    )
    const cooldownFastFail =
      failure?.cooldownFastFail === true || isCooldownCode || isGeminiCooldownFastFailMessage(failure?.message)
    const allowQuotaFailover = individualQuota || cooldownFastFail
    const accountWide = individualQuota || isAccountWideGeminiQuota(failure)
    const hardQuota = accountWide || isHardGeminiQuotaExhausted(failure, upstreamStatus, retryAfterMs)
    const targetModel = model || failure?.upstreamModel || null
    const cooldownScope = resolveGeminiCooldownScope(targetModel, { accountWide, quotaGroup })
    if (hardQuota) {
      const cooldownMs = resolveTargetedGeminiQuotaPauseMs(failure, {
        defaultMs: quotaCooldownMs ?? QUOTA_EXHAUSTED_MIN_COOLDOWN_MS,
      })
      return {
        scope: accountWide ? 'account' : 'model',
        action: allowQuotaFailover ? 'continue' : 'stop',
        failoverable: allowQuotaFailover,
        reason: individualQuota
          ? 'individual_quota_reached'
          : accountWide
            ? 'account_quota_exhausted'
            : 'quota_exhausted_cooldown',
        cooldownUntil: now + cooldownMs,
        retrySameAccount: false,
        circuit: false,
        exemptAttemptError: allowQuotaFailover,
        schedulerErrorClass: 'quota_exhausted',
        cooldownScope,
        pauseScheduling: false,
        cooldownMs,
        breakSessionStickiness: true,
        resetInboundFeatures: true,
      }
    }
    const cooldownMs = retryAfterMs != null ? Math.min(RATE_LIMIT_MAX_COOLDOWN_MS, Math.max(1000, retryAfterMs)) : null
    return {
      scope: 'model',
      action: cooldownFastFail ? 'continue' : 'stop',
      failoverable: cooldownFastFail,
      reason: 'rate_limited',
      cooldownUntil: cooldownMs != null ? now + cooldownMs : null,
      retrySameAccount: false,
      circuit: false,
      ...(cooldownFastFail ? { exemptAttemptError: true } : {}),
      schedulerErrorClass: 'rate_limit429',
      cooldownScope,
      pauseScheduling: false,
      cooldownMs,
      breakSessionStickiness: true,
      resetInboundFeatures: true,
    }
  }

  // 11. OAuth 401 / auth failures — never mark oauth_no_refresh / MAX_SAFE_INTEGER
  if (code === 'gemini_oauth_required' || code === 'gemini_auth_failed' || upstreamStatus === 401) {
    return {
      scope: 'credential',
      action: 'continue',
      reason: 'oauth_refresh_required',
      cooldownUntil: null,
      retrySameAccount: false,
      circuit: code === 'gemini_auth_failed',
      schedulerErrorClass: 'auth_error',
    }
  }

  // 12. Client version / metadata unsupported (403 UNSUPPORTED_CLIENT)
  if (code === 'gemini_client_unsupported') {
    return {
      scope: 'worker',
      action: 'continue',
      reason: 'client_unsupported',
      cooldownUntil: null,
      retrySameAccount: false,
      circuit: false,
      schedulerErrorClass: 'transport',
    }
  }

  // 13. Fine-grained 403 attribution: confirmed ban -> permanent_ban; recoverable 403 -> auth_error
  if (
    code === 'gemini_account_suspended' ||
    code === 'gemini_account_ineligible' ||
    code === 'gemini_account_verification_required' ||
    code === 'gemini_location_unsupported' ||
    upstreamStatus === 403
  ) {
    if (isConfirmedPermanentBan403(failure, code)) {
      return {
        scope: 'account',
        action: 'continue',
        reason: code === 'gemini_account_suspended' ? 'account_suspended' : 'account_tos_disabled',
        cooldownUntil: null,
        retrySameAccount: false,
        circuit: true,
        schedulerErrorClass: 'permanent_ban',
      }
    }
    return {
      scope: 'account',
      action: 'continue',
      reason:
        code === 'gemini_account_verification_required'
          ? 'account_verification_required'
          : code === 'gemini_location_unsupported'
            ? 'location_unsupported'
            : code === 'gemini_account_ineligible'
              ? 'account_ineligible'
              : 'permission_denied',
      cooldownUntil: null,
      retrySameAccount: false,
      circuit: true,
      schedulerErrorClass: 'auth_error',
    }
  }

  // 14. Timeouts (408 / 504 / gemini_inference_timeout)
  if (code === 'gemini_inference_timeout' || upstreamStatus === 408 || upstreamStatus === 504) {
    const isFirstByteTimeout =
      workerCode === 'first_byte_timeout' ||
      failure?.upstreamCode === 'first_byte_timeout' ||
      failure?.upstreamReason === 'first_byte_timeout'
    return {
      scope: 'provider',
      action: 'continue',
      reason: 'provider_timeout',
      cooldownUntil: null,
      retrySameAccount: !isFirstByteTimeout,
      circuit: false,
      schedulerErrorClass: 'timeout',
    }
  }

  // 15. Generic upstream 503 / 529 / capacity overload (only after local worker & specific codes)
  if (
    !isLocalGeminiFailure(failure, code, httpStatus) &&
    (upstreamStatus === 503 ||
      upstreamStatus === 529 ||
      httpStatus === 503 ||
      httpStatus === 529 ||
      UPSTREAM_NO_CAPACITY_RE.test(message))
  ) {
    return {
      scope: 'provider',
      action: 'continue',
      reason: 'provider_overloaded',
      cooldownUntil: retryAfterMs != null ? now + retryAfterMs : null,
      retrySameAccount: true,
      circuit: false,
      schedulerErrorClass: 'overloaded529',
    }
  }

  // 16. Empty / invalid upstream output (non-local-tool)
  if (code === 'gemini_inference_invalid_output') {
    return {
      scope: 'stream',
      action: 'continue',
      reason: 'empty_response',
      cooldownUntil: null,
      retrySameAccount: true,
      circuit: false,
      schedulerErrorClass: geminiErrorClass({
        status: httpStatus,
        errorCode: code,
        reason: 'empty_response',
      }),
    }
  }

  // 16. Transient 5xx / protocol / inference failures (never persist unschedulable or trip account circuit)
  if (
    code === 'gemini_inference_failed' ||
    code === 'gemini_host_protocol_error' ||
    (httpStatus >= 500 && httpStatus <= 599)
  ) {
    return {
      scope: 'provider',
      action: 'continue',
      reason: 'upstream_server_error',
      cooldownUntil: null,
      retrySameAccount: true,
      circuit: false,
      schedulerErrorClass: 'server5xx',
    }
  }

  // 17. Fallback
  const canFailover = failure?.failoverable === true || FAILOVER_ERRORS.has(code)
  return {
    scope: canFailover ? 'provider' : 'request',
    action: canFailover ? 'continue' : 'stop',
    reason: code || (httpStatus ? `http_${httpStatus}` : 'unknown_error'),
    cooldownUntil: null,
    retrySameAccount: false,
    circuit: false,
    schedulerErrorClass: geminiErrorClass({
      status: httpStatus,
      errorCode: code,
      reason: failure?.upstreamReason || '',
    }),
  }
}

/**
 * Classify a native Gemini attempt failure directly into a unified failover
 * policy with the shared `FailureDecision` envelope attached.
 */
export function classifyGeminiFailure(
  failure,
  {
    attemptUpstreamStatus = null,
    committed = false,
    firstByteAt = null,
    model = null,
    quotaGroup = null,
    quotaCooldownMs = null,
    now = Date.now(),
  } = {},
) {
  void firstByteAt
  const raw = classifyGeminiFailureRaw(failure, {
    attemptUpstreamStatus,
    model,
    quotaGroup,
    quotaCooldownMs,
    now,
  })
  if (committed) {
    return attachFailureDecision({
      scope: 'stream',
      action: 'stop',
      reason: 'downstream_committed_or_incomplete',
      cooldownUntil: null,
      retrySameAccount: false,
      circuit: false,
      schedulerErrorClass: raw.schedulerErrorClass,
    })
  }
  const normalized = failure?.tripCircuit === false ? { ...raw, circuit: false } : raw
  return attachFailureDecision(normalized)
}

export function shouldTripGeminiCircuit(
  failure,
  policy = null,
  { adminPinNodeKey = false, attemptUpstreamStatus = null } = {},
) {
  if (adminPinNodeKey || !failure) return false
  const code = String(failure.code || 'gemini_inference_failed')
  if (
    isLocalToolContractFailure(failure) ||
    isGeminiContextOverflowFailure(failure) ||
    failure.tripCircuit === false ||
    failure.failoverable === false ||
    failure.workerCode === 'acp_builtin_tool_denied' ||
    failure.workerCode === 'partial_output_nonretryable' ||
    NON_CIRCUIT_FAILURES.has(code) ||
    code.startsWith('license_') ||
    isLocalBridgeDisconnectFailure(failure, code, attemptUpstreamStatus)
  ) {
    return false
  }
  const effectivePolicy = policy || classifyGeminiFailure(failure, { attemptUpstreamStatus })
  return effectivePolicy?.circuit === true
}

export function isTransientSameAccountRetryable(policy, failureCode, attemptUpstreamStatus) {
  if (!policy || !shouldContinue(policy)) return false
  if (policy.scope === 'request') return false
  if (policy.retrySameAccount === false) return false
  if (policy.retrySameAccount === true) return true
  if (TRANSIENT_SAME_ACCOUNT_CODES.has(failureCode)) return true
  return Number.isInteger(attemptUpstreamStatus) && attemptUpstreamStatus >= 500 && attemptUpstreamStatus <= 599
}

export function shouldInvalidateGeminiCatalog(failureCode) {
  if (typeof failureCode !== 'string' || !failureCode) return false
  return CATALOG_INVALIDATING_ERRORS.has(failureCode) || failureCode.startsWith('license_')
}

export function resolveGeminiErrorScope(
  failureCode,
  policy = null,
  { isLocalToolFailure = false, failure = null } = {},
) {
  if (
    isLocalToolFailure ||
    isLocalToolContractFailure(failure) ||
    failureCode === 'gemini_content_rejected' ||
    failure?.contentRejected === true
  ) {
    return 'request'
  }
  if (failureCode === 'gemini_client_unsupported') return 'worker'
  if (ACCOUNT_WIDE_COOLDOWN_ERRORS.has(failureCode)) return 'account'
  if (failureCode === 'gemini_quota_exhausted') return 'quota'
  return policy?.scope || 'upstream'
}

export function buildGeminiFailureReport(
  failure,
  attemptUpstreamStatus,
  policy = null,
  { model = null, quotaGroup = null, quotaCooldownMs = null } = {},
) {
  const code = String(failure?.code || 'gemini_inference_failed')
  const httpStatus = Number(attemptUpstreamStatus ?? failure?.upstreamStatus ?? failure?.status ?? 0) || 0
  const effectivePolicy =
    policy ||
    classifyGeminiFailure(failure, {
      attemptUpstreamStatus,
      model,
      quotaGroup,
      quotaCooldownMs,
    })
  const errorClass =
    effectivePolicy?.schedulerErrorClass ||
    geminiErrorClass({
      status: httpStatus,
      errorCode: code,
      reason: effectivePolicy?.reason || failure?.upstreamReason || '',
    })
  if (effectivePolicy?.exemptAccountHealth === true || errorClass === 'kernel_busy') {
    return {
      http_status: httpStatus || 503,
      error_class: 'kernel_busy',
      error_signature: code.slice(0, 128),
      ...(failure?.message ? { error_message: String(failure.message).slice(0, 300) } : {}),
    }
  }
  const retryAfterMs = parseFailureRetryAfterMs(failure)
  const parsedRetryAfterSec = retryAfterMs != null ? Math.max(1, Math.ceil(retryAfterMs / 1000)) : null
  const defaultQuotaSec =
    Number.isFinite(Number(quotaCooldownMs)) && Number(quotaCooldownMs) >= 1000
      ? Math.min(QUOTA_EXHAUSTED_MAX_COOLDOWN_SEC, Math.ceil(Number(quotaCooldownMs) / 1000))
      : QUOTA_EXHAUSTED_MIN_COOLDOWN_SEC
  // Contract B:
  // - Hard `quota_exhausted`: honor real upstream retry_after (clamped [1, 7200]s), defaulting to
  //   `quota_cooldown_ms` (60s) when upstream omits a reset hint, scoped to `cooldown_scope`.
  // - Transient `rate_limit429`: pass upstream retry_after (clamped [1, 300]s) or omit so Rust
  //   applies its short ladder + half-open probeOne.
  // - Transient 5xx/transport/worker faults: emit bounded short cooldowns (2-5s) instead of 0s so
  //   Rust sinks failing nodes out of health bucket 0 without triggering the 30s-600s node ladder.
  // - Timeouts: omit retry_after_sec so Rust applies its model-level timeout cooldown + escalation.
  const retryAfterSec =
    errorClass === 'quota_exhausted'
      ? parsedRetryAfterSec != null
        ? Math.min(QUOTA_EXHAUSTED_MAX_COOLDOWN_SEC, parsedRetryAfterSec)
        : defaultQuotaSec
      : errorClass === 'rate_limit429'
        ? parsedRetryAfterSec != null
          ? Math.min(RATE_LIMIT_MAX_COOLDOWN_SEC, parsedRetryAfterSec)
          : null
        : parsedRetryAfterSec != null
          ? Math.min(QUOTA_EXHAUSTED_MAX_COOLDOWN_SEC, parsedRetryAfterSec)
          : effectivePolicy?.reason === 'slot_busy'
            ? SLOT_BUSY_RETRY_AFTER_SEC
            : effectivePolicy?.reason === 'provider_overloaded'
              ? PROVIDER_OVERLOADED_RETRY_AFTER_SEC
              : errorClass === 'timeout'
                ? null
                : errorClass === 'transport'
                  ? TRANSIENT_TRANSPORT_RETRY_AFTER_SEC
                  : errorClass === 'server5xx'
                    ? TRANSIENT_SERVER_5XX_RETRY_AFTER_SEC
                    : null
  const cooldownScope =
    errorClass === 'quota_exhausted' || errorClass === 'rate_limit429'
      ? (effectivePolicy?.cooldownScope ??
        resolveGeminiCooldownScope(model || failure?.upstreamModel || null, {
          accountWide: isAccountWideGeminiQuota(failure),
          quotaGroup,
        }))
      : null
  // A first-byte timeout is reported as `first_byte_timeout` so kin-scheduler treats it as a
  // slow turn (no ban / cooldown ladder), same as the Rust dataplane.
  const isFirstByteTimeout =
    errorClass === 'timeout' &&
    (failure?.workerCode === 'first_byte_timeout' ||
      failure?.upstreamCode === 'first_byte_timeout' ||
      failure?.upstreamReason === 'first_byte_timeout')
  const rawSig = isFirstByteTimeout
    ? 'first_byte_timeout'
    : code === 'gemini_inference_failed'
      ? (typeof failure?.workerCode === 'string' && failure.workerCode.trim()) ||
        (typeof failure?.upstreamReason === 'string' && failure.upstreamReason.trim()) ||
        code
      : code
  return {
    http_status: httpStatus,
    error_class: errorClass,
    error_signature: rawSig.slice(0, 128),
    ...(failure?.message ? { error_message: String(failure.message).slice(0, 300) } : {}),
    ...(retryAfterSec != null ? { retry_after_sec: retryAfterSec } : {}),
    ...(cooldownScope ? { cooldown_scope: cooldownScope } : {}),
  }
}
