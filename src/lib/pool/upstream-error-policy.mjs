import { canRepairAdaptiveThinking, normalizeThinkingForModel } from '../protocol/thinking.mjs'
import { removeCacheControlFields } from '../protocol/cache-ttl.mjs'
import { flattenSearchResultHistory, rectifyUnofficialRequestForRetry } from '../protocol/request-rectifier.mjs'
import {
  assistantStopReason,
  assistantVisibleOutput,
  classify503Subcategory,
  extractCragLicenseCode,
  isCompleteAssistantMessage,
  isClientCancelledResult,
  isIncompleteAssistantMessage,
  isThirdPartyClientMessage,
  isUsagePolicyErrorMessage,
  isWrapConnectionError,
  ErrorCode,
} from '../core/errors.mjs'
import { isContentPolicyErrorCode } from '../core/refusal-guard.mjs'
import { isPlanLimitMessage, parseLimitResetFromMessage, parseResetMs } from './quota-window.mjs'
import { attachFailureDecision, isGrantRevokedText } from './unit-decision.mjs'

export const BARE_429_COOLDOWN_MS = 8_000

const ENTITLEMENT_PATTERNS = [
  /extra usage required/i,
  /usage credits? (?:are )?required/i,
  /fast (?:mode|request).*(?:credit|entitlement)/i,
]

// A Fable 429 with one of these bodies is the account's plan, not this request:
// Pro seats whose included Fable allowance is gone answer every Fable request
// this way until credits are bought. Any other model keeps the request stop.
const FABLE_CREDITS_PATTERNS = [/extra usage required/i, /usage credits? (?:are )?required/i]

/** Whether an upstream message says the account must buy usage credits (not fast mode). */
export function isFableCreditsRequiredMessage(message) {
  const text = String(message || '')
  return !/\bfast (?:mode|request)/i.test(text) && FABLE_CREDITS_PATTERNS.some((pattern) => pattern.test(text))
}

const SIGNATURE_PATTERNS = [
  /signature/i,
  /expected[`\s].*thinking/i,
  /cannot be modified/i,
  /must contain thinking/i,
  /each thinking block/i,
]

const PREFILL_PATTERNS = [
  /conversation must (?:end|start)/i,
  /final (?:assistant )?message/i,
  /messages?:.*(?:end|start).*(?:user|assistant)/i,
  /must (?:end|start) with a user/i,
]

const TOOL_PAIR_PATTERNS = [/tool_use.*tool_result/i, /tool_result.*(?:required|missing|expected)/i, /tool_use_id/i]

const SCHEMA_PATTERNS = [/additionalProperties/i, /output_config/i]

// Replayed search history encrypted for another account/organization.
const SEARCH_HISTORY_PATTERNS = [/encrypted_content/i, /`?search_result`?\s+block/i, /web_search_result/i]

const ADAPTIVE_PATTERNS = [/adaptive thinking/i, /thinking\.type.*adaptive/i, /does not support adaptive/i]

// The upstream refuses the sampling fields themselves, not their values: a
// relay or vendor model that rejects `temperature` outright, or one that only
// accepts temperature=1 under thinking. Pinning the mimicry value again would
// be refused the same way, so the retry carries no sampling at all.
const SAMPLING_PATTERNS = [
  /`?(?:temperature|top_p|top_k)`?\s+(?:is|are)\s+(?:deprecated|not supported)/i,
  /`?(?:temperature|top_p|top_k)`?\s+may only be set to/i,
  /(?:does not support|unsupported)[^.]*\b(?:temperature|top_p|top_k)\b/i,
]

const ORGANIZATION_DISABLED_PATTERNS = [
  /organization has been disabled/i,
  /oauth authentication is currently not allowed/i,
  /organization.*(?:blocked|banned|disabled)/i,
  /account_deactivated/i,
  /workspace_deactivated/i,
]

// Anthropic withholds replies until the account holder passes verification.
const ACCOUNT_VERIFICATION_PATTERNS = [/portal\.anthropic\.com\/verify/i, /anthropic verification portal/i]

export function isAccountVerificationText(text) {
  const blob = String(text || '')
  return ACCOUNT_VERIFICATION_PATTERNS.some((pattern) => pattern.test(blob))
}

// Static Pydantic / request-schema validation 400s fail the same way on every
// healthy slot and must not open the unit circuit breaker.
const DETERMINISTIC_REQUEST_SCHEMA_400_PATTERNS = [
  /\b(?:tools|messages|system)\.\d+[^:]*:\s*(?:extra inputs are not permitted|input tag\b.+\bdoes not match|field required|input should be|string should have|list should have)/i,
  /\b(?:input_schema|tool_choice|output_config|thinking|max_tokens)\b[^:]*:\s*(?:extra inputs are not permitted|field required|input should be|greater than|less than)/i,
]

function isDeterministicRequestSchema400(message) {
  const text = String(message || '')
  if (!text) return false
  return DETERMINISTIC_REQUEST_SCHEMA_400_PATTERNS.some((pattern) => pattern.test(text))
}

/**
 * The org refuses this seat. Shared by the runtime 400/401/403 classifier and
 * the official /usage probe pipeline so both park the slot on the same
 * wording — a probe hit parks without waiting for real traffic to trip it.
 * `usage_error` may be a structured object (crs-usage-probe falls back to the
 * whole error body), so extract the human text before matching.
 */
export function isOrganizationDisabledText(text) {
  const blob = typeof text === 'string' ? text : String(text?.message || text?.error || '')
  if (!blob) return false
  return ORGANIZATION_DISABLED_PATTERNS.some((pattern) => pattern.test(blob))
}

/** A usage-probe result carries the org refusal: park it like the runtime does (400/401/403). */
export function isOrganizationDisabledUsageResult(result = {}) {
  if (result?.ok === true || result?.usage_scope_missing) return false
  const status = Number(result?.usage_status || result?.status || 0)
  if (status !== 400 && status !== 401 && status !== 403) return false
  const text = result?.usage_error || result?.error || result?.fable?.error || result?.message || ''
  return isOrganizationDisabledText(text)
}

function bodyMessage(body) {
  if (typeof body === 'string') return body
  return String(body?.error?.message || body?.error?.error || body?.message || body?.error || '')
}

function bodyCode(body) {
  return String(body?.error?.code || body?.error?.type || body?.type || '')
}

function header(headers, name) {
  const target = String(name).toLowerCase()
  for (const [key, value] of Object.entries(headers || {})) {
    if (String(key).toLowerCase() === target) return Array.isArray(value) ? value[0] : value
  }
  return null
}

function resetFromHeaders(headers, now = Date.now()) {
  const retryAfter = header(headers, 'retry-after')
  if (retryAfter != null) {
    const seconds = Number(retryAfter)
    if (Number.isFinite(seconds) && seconds >= 0) return now + seconds * 1000
    const parsed = Date.parse(String(retryAfter))
    if (Number.isFinite(parsed)) return parsed
  }
  const resetNames = [
    'anthropic-ratelimit-unified-5h-reset',
    'anthropic-ratelimit-unified-7d-reset',
    'anthropic-ratelimit-requests-reset',
  ]
  const resets = resetNames
    .map((name) => header(headers, name))
    .map((value) => {
      if (value == null) return null
      const number = Number(value)
      if (Number.isFinite(number)) return number < 1e12 ? number * 1000 : number
      const parsed = Date.parse(String(value))
      return Number.isFinite(parsed) ? parsed : null
    })
    .filter((value) => value && value > now)
  return resets.length ? Math.min(...resets) : null
}

function usageWindowReset(usage, now = Date.now()) {
  if (!usage || typeof usage !== 'object') return null
  const candidates = [usage.reset_5h, usage.reset_7d, usage['5h']?.reset, usage['7d']?.reset]
    .map((value) => parseResetMs(value))
    .filter((value) => Number.isFinite(value) && value > now)
  return candidates.length ? Math.min(...candidates) : null
}

function accountLimitUntil(reset, usage, now, message = '') {
  return reset || parseLimitResetFromMessage(message, now) || usageWindowReset(usage, now) || now + 30 * 60_000
}

export const FABLE_FAMILY_KEY = 'fable'

/** A model family the upstream text itself names; the request model does not count. */
function modelFamilyInMessage(message) {
  const value = String(message || '').toLowerCase()
  for (const family of ['opus', 'sonnet', 'haiku', 'fable']) {
    if (new RegExp(`\\b${family}\\b`).test(value)) return family
  }
  return null
}

const SHORT_WINDOW_MESSAGE = /per[- ]minute|\brpm\b|\btpm\b/i
const SHORT_WINDOW_HEADERS = [
  'anthropic-ratelimit-requests-remaining',
  'anthropic-ratelimit-tokens-remaining',
  'anthropic-ratelimit-input-tokens-remaining',
  'anthropic-ratelimit-output-tokens-remaining',
]

/** Per-minute limit evidence. Retry-After alone only says when, not which window. */
function isShortWindowLimit(message, headers) {
  if (SHORT_WINDOW_MESSAGE.test(String(message || ''))) return true
  return SHORT_WINDOW_HEADERS.some((name) => {
    const value = header(headers, name)
    return value != null && String(value).trim() === '0'
  })
}

export function isFableModel(model) {
  return String(model || '')
    .toLowerCase()
    .includes('fable')
}

export function modelCooldownKeys(model) {
  const key = normalizeModelKey(model)
  if (!key) return []
  const keys = [key]
  if (isFableModel(key) && key !== FABLE_FAMILY_KEY) keys.push(FABLE_FAMILY_KEY)
  return keys
}

function isFableWindowLimit(headers) {
  const claim = String(header(headers, 'anthropic-ratelimit-unified-representative-claim') || '')
  const statusOi = String(header(headers, 'anthropic-ratelimit-unified-7d_oi-status') || '').toLowerCase()
  return /seven_day_overage_included|7d_oi/i.test(claim) || statusOi === 'rejected' || statusOi === 'rate_limited'
}

function fableResetFromHeaders(headers, now = Date.now()) {
  const raw = header(headers, 'anthropic-ratelimit-unified-7d_oi-reset')
  if (raw == null) return null
  const number = Number(raw)
  if (Number.isFinite(number)) {
    const ms = number < 1e12 ? number * 1000 : number
    return ms > now ? ms : null
  }
  const parsed = Date.parse(String(raw))
  return Number.isFinite(parsed) && parsed > now ? parsed : null
}

function isUnifiedAccountLimit(headers) {
  const status5h = String(header(headers, 'anthropic-ratelimit-unified-5h-status') || '').toLowerCase()
  const status7d = String(header(headers, 'anthropic-ratelimit-unified-7d-status') || '').toLowerCase()
  return [status5h, status7d].some((status) => status === 'rejected' || status === 'rate_limited')
}

function resultErrorCode(result) {
  return String(result?.body?.error?.code || result?.body?.error?.type || '')
}

function cacheRefusal(reason) {
  return {
    scope: 'request',
    action: 'stop',
    reason,
    cooldownUntil: null,
    retrySameAccount: false,
    rememberRefusal: true,
    refusalTtlMs: 0,
  }
}

function refusalCodes(result, code, workerCode) {
  return [
    code,
    workerCode,
    result?.body?.error?.type,
    result?.body?.error?.upstream_code,
    result?.providerResult?.error?.code,
    result?.providerResult?.error?.type,
    result?.code,
    result?.error_code,
  ]
}

const PROXY_EDGE_403_RE = /<html|<!doctype|cloudflare|cf-ray|just a moment|proxy|captcha|turnstile|challenge-platform/i

/** True when a 403 payload looks like an HTML, Cloudflare, or proxy-edge block. */
export function isProxyEdge403Text(text) {
  return PROXY_EDGE_403_RE.test(String(text || ''))
}

/**
 * First wrap hop after idle often streams a local/stale 401
 * (`request_id:null` or `upstream_stream_incomplete`) because the CLI
 * has not loaded the host ticket yet. That is not grant death.
 */
export function isUnconfirmedAuthFailure(result = {}) {
  const message = bodyMessage(result.body)
  const code = bodyCode(result.body)
  const workerCode = resultErrorCode(result)
  const hay = `${code} ${message} ${workerCode}`
  const authish =
    Number(result.status) === 401 ||
    isGrantRevokedText(hay) ||
    /authentication_error|needs_refresh|credential needs refresh|no credential|credential_required/i.test(hay)
  if (!authish) return false
  if (result.terminalState === 'incomplete' || /upstream_stream_incomplete/i.test(hay)) return true
  if (/"request_id"\s*:\s*null/.test(message)) return true
  if (/needs_refresh|credential needs refresh|slot has no credential|credential_required/i.test(hay)) return true
  return false
}

const TIMEOUT_PATTERNS = /timeout|deadline|response header|timed out/i
const PROXY_PATTERNS =
  /proxy|socks|dial|dns|tls|connect|splice_rst|reset by peer|econnrefused|ehostunreach|enetunreach/i
const PRE_FIRST_FRAME_TRANSPORT_CODES = new Set([
  'upstream_network_error',
  'transport_error',
  'upstream_transport_error',
  'upstream_transport',
])

function isTimeoutFailure(workerCode, message) {
  return TIMEOUT_PATTERNS.test(`${workerCode} ${message}`)
}

function isProxyFailure(workerCode, message) {
  const hay = `${workerCode} ${message}`
  if (isTimeoutFailure(workerCode, message)) return false
  return PROXY_PATTERNS.test(hay)
}

function proxyTransportFailure(now) {
  return {
    scope: 'proxy',
    action: 'continue-and-cooldown',
    reason: 'proxy_transport_failure',
    cooldownUntil: now + 60_000,
    retrySameAccount: false,
  }
}

/** Pre-first-frame non-timeout transport/proxy failure (before downstream commit or any upstream event). */
export function isPreFirstFrameTransportFailure(
  result,
  workerCode = resultErrorCode(result),
  message = bodyMessage(result?.body),
) {
  if (result?.committed || result?.firstByteAt != null || result?.cragPolicyBlock === true) return false
  const facts = result?.providerResult
  if (facts?.observation?.policy_blocked === true) return false
  const combinedMessage = `${message || ''} ${facts?.error?.message || ''}`.trim()
  if (isTimeoutFailure(workerCode, combinedMessage)) return false
  if (isNativeProcessExit(workerCode, combinedMessage) || facts?.error?.type === 'process_error') return false
  if (
    [
      workerCode,
      facts?.error?.type,
      facts?.error?.code,
      result?.body?.error?.type,
      result?.body?.error?.code,
      facts?.observation?.kind,
      result?.observation?.kind,
    ].some((value) => PRE_FIRST_FRAME_TRANSPORT_CODES.has(String(value || '')))
  ) {
    return true
  }
  if (isProxyFailure(workerCode, combinedMessage)) return true
  return facts?.schema_version === 2 && facts.provider_complete === false && facts.http_status == null
}

function continueWithoutCooldown({ scope, reason, retrySameAccount = true } = {}) {
  return {
    scope,
    action: 'continue',
    reason,
    cooldownUntil: null,
    retrySameAccount,
  }
}

/** crag-v2: `process_error` "Claude process exited (None): Claude native process exited with code …". */
export function isNativeProcessExit(workerCode, text) {
  if (workerCode === 'process_error') return true
  return /native process exited|claude process exited/i.test(String(text || ''))
}

function claudeStopReasonOf(result) {
  return assistantStopReason(result)
}

function claudeHasVisibleOutput(body) {
  return assistantVisibleOutput(body)
}

/** 200 + stop_reason=refusal with no visible text — not a successful empty reply. */
function isContentFilterRefusal(result = {}) {
  return isSilentClaudeRefusal(result)
}

export function isSilentClaudeRefusal(result = {}) {
  if (claudeStopReasonOf(result) !== 'refusal') return false
  return !claudeHasVisibleOutput(result.body)
}

export const DEFAULT_OAUTH_401_COOLDOWN_MS = 120_000
export const MAX_OAUTH_401_COOLDOWN_MS = 600_000
/**
 * A slot whose own credential refresh failed stops taking traffic for a while.
 * Bounded rather than permanent: the worker only forwards the token endpoint's
 * status, so a slot that is merely temporarily unable to refresh gets another
 * chance instead of being parked until an operator re-imports it by hand.
 */
export const CREDENTIAL_ENSURE_COOLDOWN_MS = 10 * 60_000
/** Upstream 5xx: stop the account and the same prompt. Do not open another slot. */
export const PROVIDER_PAUSE_MS = 60 * 60 * 1000

export function clampOauth401CooldownMs(ms) {
  const n = Number(ms)
  if (!Number.isFinite(n)) return DEFAULT_OAUTH_401_COOLDOWN_MS
  return Math.min(MAX_OAUTH_401_COOLDOWN_MS, Math.max(5_000, n))
}

// OpenAI/codex revocations come as `error.code = "token_revoked"` with the message
// "Encountered invalidated oauth token for user" — same grant death as Anthropic's
// "token has been revoked", just spelled differently.
function classifyOAuth401(hasRefresh, hay) {
  if (hasRefresh === false) {
    return {
      scope: 'account',
      action: 'continue-and-cooldown',
      reason: 'oauth_no_refresh',
      cooldownUntil: Number.MAX_SAFE_INTEGER,
      retrySameAccount: false,
    }
  }
  if (isGrantRevokedText(hay)) {
    return {
      scope: 'account',
      action: 'continue-and-cooldown',
      reason: 'oauth_revoked',
      cooldownUntil: Number.MAX_SAFE_INTEGER,
      retrySameAccount: false,
    }
  }
  return {
    scope: 'credential',
    action: 'continue',
    reason: 'oauth_refresh_required',
    cooldownUntil: null,
    retrySameAccount: true,
  }
}

function overloadedUnit(now) {
  return {
    scope: 'provider',
    action: 'continue',
    reason: 'provider_overloaded',
    cooldownUntil: null,
    retrySameAccount: false,
    circuit: true,
  }
}

function classifyUpstreamResultRaw(
  result = {},
  {
    model = null,
    requestBody = null,
    now = Date.now(),
    repaired = false,
    hasRefresh = null,
    oauth401CooldownMs = DEFAULT_OAUTH_401_COOLDOWN_MS,
    credentialGeneration = null,
    priorAuth401Generation = null,
    signatureRepair = false,
    disableRequestRepair = false,
    usage = null,
  } = {},
) {
  if (isClientCancelledResult(result)) {
    return {
      scope: 'client_lifecycle',
      action: 'stop',
      reason: 'client_cancelled',
      cooldownUntil: null,
      retrySameAccount: false,
    }
  }
  // A refusal marker takes precedence over repair hints and account-error text.
  if (refusalCodes(result, bodyCode(result.body), resultErrorCode(result)).some((code) => code === 'refusal_guard')) {
    return cacheRefusal('content_policy_refusal')
  }
  if (result.cragPolicyBlock === true && !result.committed) {
    if (result.cragCacheControlBlocked === true && !repaired && !disableRequestRepair) {
      return {
        scope: 'request',
        action: 'repair-and-retry',
        reason: 'cache_control_repairable',
        cooldownUntil: null,
        retrySameAccount: true,
      }
    }
    return {
      scope: 'request',
      action: 'stop',
      reason: 'crag_policy_blocked',
      cooldownUntil: null,
      retrySameAccount: false,
    }
  }
  const handoffCode = result?.body?.error?.code
  if (handoffCode === ErrorCode.SLOT_OAUTH_UNAVAILABLE) {
    return {
      scope: 'worker',
      action: result.committed ? 'stop' : 'continue',
      reason: handoffCode,
      cooldownUntil: null,
      retrySameAccount: false,
    }
  }
  if (
    result.nativeHandoff === true &&
    /^native_handoff_(missing|invalid|conflict|incomplete)$/.test(handoffCode || '')
  ) {
    // The provider may already have finished. Missing terminal proof is not
    // permission to execute the same turn again or penalize another account.
    return {
      scope: 'request',
      action: 'stop',
      reason: handoffCode,
      cooldownUntil: null,
      retrySameAccount: false,
    }
  }
  if (result.clusterDeliveryUnconfirmed === true) {
    return { scope: 'request', action: 'stop', reason: ErrorCode.CLUSTER_DELIVERY_UNCONFIRMED }
  }
  if (handoffCode === ErrorCode.CLUSTER_SLOT_RECONNECTING) {
    return { scope: 'request', action: 'stop', reason: handoffCode }
  }
  if (isContentFilterRefusal(result) && !result.committed) {
    return cacheRefusal('content_filter_refusal')
  }
  const completeAssistant = isCompleteAssistantMessage(result)
  const malformedSuccess =
    !completeAssistant &&
    (result.ok === true || result.terminalState === 'verified') &&
    Number(result.status || 200) >= 200 &&
    Number(result.status || 200) < 300
  if ((isIncompleteAssistantMessage(result) || malformedSuccess) && !result.committed) {
    return continueWithoutCooldown({
      scope: 'stream',
      reason: 'incomplete_assistant',
      retrySameAccount: true,
    })
  }
  if (completeAssistant) {
    return { scope: 'success', action: 'complete', cooldownUntil: null }
  }
  const status = Number(result.status) || 0
  const message = bodyMessage(result.body)
  const code = bodyCode(result.body)
  const workerCode = resultErrorCode(result)
  const licenseCode = extractCragLicenseCode(result.body)
  const reset = resetFromHeaders(result.headers, now)

  const hay = `${code} ${message} ${workerCode}`
  // Both are host-capacity answers given before any upstream execution. usage_unverified is the
  // transient one (an entitlement republish or a slot sync racing this admission), so stopping the
  // whole request on it turned a sub-second window into a client-visible 403. Another slot answers.
  if (
    (code === 'license_crag_host_over_quota' || code === 'license_crag_host_usage_unverified') &&
    result.upstreamExecutions === 0 &&
    !result.committed
  ) {
    return continueWithoutCooldown({ scope: 'worker', reason: code, retrySameAccount: false })
  }
  // After one resync+backoff retry on a single slot still answers license_invalid before commit,
  // try another healthy slot without cooling down the account; a second slot stops immediately.
  if (licenseCode === 'license_invalid' && result.license_retried === true && !result.committed) {
    return continueWithoutCooldown({ scope: 'worker', reason: 'license_invalid', retrySameAccount: false })
  }
  // CRAG V5.1 locks one process to its initial account_uuid and returns 409
  // principal_identity_drift if credentials.json switched accounts without a
  // kernel restart. That is a local slot state error (never reached upstream),
  // not a caller 4xx: fail over immediately via node-scoped circuit without
  // account-wide cooldown (multiple slots may share the same account_uuid).
  if (
    status === 409 &&
    !result.committed &&
    (code === 'principal_identity_drift' ||
      workerCode === 'principal_identity_drift' ||
      result?.body?.error?.type === 'principal_identity_drift' ||
      /drifted from locked principal/i.test(message))
  ) {
    return {
      scope: 'worker',
      action: 'continue',
      reason: 'principal_identity_drift',
      cooldownUntil: null,
      retrySameAccount: false,
      circuit: true,
    }
  }
  if (/Claude native launch failed/i.test(message)) {
    return {
      scope: 'worker',
      action: 'stop',
      reason: /Permission denied|Operation not permitted|os error (?:1|13)\b/i.test(message)
        ? 'native_launch_permission_denied'
        : 'native_launch_failed',
      cooldownUntil: null,
      retrySameAccount: false,
    }
  }
  if (
    licenseCode ||
    [code, workerCode].some((value) =>
      /^license_(required|expired|not_yet_valid|invalid|binding_mismatch|unconfigured|crag_host_over_quota|crag_host_usage_unverified)$/.test(
        value,
      ),
    )
  ) {
    return {
      scope: 'request',
      action: 'stop',
      reason: licenseCode || code || workerCode,
      cooldownUntil: null,
      retrySameAccount: false,
    }
  }
  // The caller is a third-party client and the seat has no extra usage.
  // Every seat without extra usage answers the same and one with it bills
  // money, so stop here; the seat itself is fine, so no cooldown, no cache.
  if (isThirdPartyClientMessage(message) || isThirdPartyClientMessage(hay)) {
    return {
      scope: 'request',
      action: 'stop',
      reason: 'third_party_client',
      cooldownUntil: null,
      retrySameAccount: false,
    }
  }
  // Claude Code wraps an AUP refusal as "API Error" and the kernel often
  // surfaces it as HTTP 400. That is the prompt, not a repairable request
  // and not an account failure: stop, do not hop again, cache forever.
  if (isUsagePolicyErrorMessage(message) || isUsagePolicyErrorMessage(hay)) {
    return cacheRefusal('usage_policy_refusal')
  }
  if (refusalCodes(result, code, workerCode).some(isContentPolicyErrorCode)) {
    return cacheRefusal('content_policy_refusal')
  }
  // The org refuses this seat. Not a token death and not a timed cooldown:
  // pause the slot until an operator resumes it, and give the request to
  // another unit instead of returning the 403.
  if ((status === 400 || status === 401 || status === 403) && isOrganizationDisabledText(message)) {
    return {
      scope: 'account',
      action: result.committed ? 'stop' : 'continue',
      reason: 'organization_disabled',
      cooldownUntil: null,
      retrySameAccount: false,
      pauseSchedule: true,
      ...(status === 400 || status === 403 ? { circuit: true } : {}),
      detail: { status, message: message.slice(0, 500) },
    }
  }
  // Only the account holder can lift this, so a timed cooldown just re-burns the
  // slot. Recoverable, so the reason must not contain `verification_required`:
  // classifyErrorClass maps that to permanent_ban.
  if (status === 403 && isAccountVerificationText(message)) {
    return {
      scope: 'account',
      action: result.committed ? 'stop' : 'continue',
      reason: 'account_verification',
      cooldownUntil: null,
      retrySameAccount: false,
      pauseSchedule: true,
      circuit: true,
      detail: { status, message: message.slice(0, 500) },
    }
  }
  if (isGrantRevokedText(hay) || /authentication_error/i.test(hay) || status === 401) {
    if (isUnconfirmedAuthFailure(result)) {
      return {
        scope: 'account',
        action: result.committed ? 'stop' : 'continue',
        reason: 'oauth_unconfirmed',
        cooldownUntil: null,
      }
    }
    return classifyOAuth401(hasRefresh, hay)
  }

  if (result.committed) {
    return {
      scope: 'stream',
      action: 'stop',
      reason: 'downstream_committed_or_incomplete',
      cooldownUntil: null,
    }
  }
  // Non-fatal ensure failures keep the token endpoint's 400. Fatal grants are
  // escalated to 401 above and must keep the permanent oauth_revoked path.
  if (result.credential_ensure_failed === true && status === 400) {
    return {
      scope: 'account',
      action: 'continue-and-cooldown',
      reason: 'credential_refresh_failed',
      cooldownUntil: now + CREDENTIAL_ENSURE_COOLDOWN_MS,
      retrySameAccount: false,
      circuit: true,
    }
  }
  // Plan limit arrives as 429, as a kernel 502 provider_error, or (pre-restore)
  // as 200 + SSE error. Never let an upstream HTTP 400 body trigger failover.
  if (status !== 400 && isPlanLimitMessage(message)) {
    return {
      scope: 'account',
      action: 'continue-and-cooldown',
      reason: 'account_quota_exhausted',
      cooldownUntil: accountLimitUntil(reset, usage, now, message),
      retrySameAccount: false,
    }
  }
  if (workerCode === 'empty_response' || workerCode === ErrorCode.UPSTREAM_EMPTY_STREAM) {
    return {
      scope: 'account',
      action: 'continue',
      reason: 'empty_response',
      cooldownUntil: null,
      retrySameAccount: true,
    }
  }
  // Kernel / cli-node named the cause; none of these is the account's fault.
  if (workerCode === ErrorCode.UPSTREAM_NETWORK) {
    if (isProxyFailure('', message)) return proxyTransportFailure(now)
    return continueWithoutCooldown({ scope: 'worker', reason: 'upstream_network_error', retrySameAccount: false })
  }
  if (workerCode === ErrorCode.UPSTREAM_STREAM_INTERRUPTED) {
    return continueWithoutCooldown({ scope: 'stream', reason: 'stream_interrupted' })
  }
  if (
    workerCode === ErrorCode.KERNEL_UNAVAILABLE ||
    workerCode === ErrorCode.CLI_ERROR ||
    workerCode === ErrorCode.KERNEL_ERROR
  ) {
    return continueWithoutCooldown({ scope: 'worker', reason: workerCode, retrySameAccount: false })
  }
  if (isWrapConnectionError(message) || isWrapConnectionError(hay)) {
    return continueWithoutCooldown({
      scope: 'worker',
      reason: 'wrap_connection_error',
      retrySameAccount: true,
    })
  }
  if (code === 'crag_prompt_replace_empty_unsupported' || workerCode === 'crag_prompt_replace_empty_unsupported') {
    return continueWithoutCooldown({
      scope: 'worker',
      reason: 'crag_prompt_replace_empty_unsupported',
      retrySameAccount: false,
    })
  }
  if (result.transportError || status === 0) {
    if (isProxyFailure(workerCode, message)) return proxyTransportFailure(now)
    return continueWithoutCooldown({
      scope: 'worker',
      reason: isTimeoutFailure(workerCode, message) ? 'worker_timeout' : 'worker_transport_failure',
    })
  }
  if (status === 400) {
    if (code === 'invalid_kernel_request' || code === 'unsupported_capability' || code === 'thinking_incompatible') {
      return {
        scope: 'request',
        action: 'stop',
        reason:
          code === 'thinking_incompatible'
            ? 'thinking_incompatible'
            : code === 'unsupported_capability'
              ? 'unsupported_capability'
              : 'invalid_request',
        cooldownUntil: null,
      }
    }
    const hay = `${code} ${message}`
    // Default off. Turning this on drops thinking history and retries, so the
    // client sees 200 and never learns the upstream rejected the signature.
    // Probe / forged signatures need the 400. Search / prefill / tool-pair
    // / schema / adaptive repairs are independent of this switch, except when
    // `disableRequestRepair` (crag_strict_passthrough) turns all silent 400 repairs off.
    if (
      !repaired &&
      !disableRequestRepair &&
      signatureRepair &&
      SIGNATURE_PATTERNS.some((pattern) => pattern.test(hay))
    ) {
      return {
        scope: 'request',
        action: 'repair-and-retry',
        reason: 'signature_repairable',
        cooldownUntil: null,
      }
    }
    if (!repaired && !disableRequestRepair && SEARCH_HISTORY_PATTERNS.some((pattern) => pattern.test(hay))) {
      return {
        scope: 'request',
        action: 'repair-and-retry',
        reason: 'search_repairable',
        cooldownUntil: null,
      }
    }
    if (!repaired && !disableRequestRepair && PREFILL_PATTERNS.some((pattern) => pattern.test(hay))) {
      return {
        scope: 'request',
        action: 'repair-and-retry',
        reason: 'prefill_repairable',
        cooldownUntil: null,
      }
    }
    if (!repaired && !disableRequestRepair && TOOL_PAIR_PATTERNS.some((pattern) => pattern.test(hay))) {
      return {
        scope: 'request',
        action: 'repair-and-retry',
        reason: 'tool_pair_repairable',
        cooldownUntil: null,
      }
    }
    if (!repaired && !disableRequestRepair && SCHEMA_PATTERNS.some((pattern) => pattern.test(hay))) {
      return {
        scope: 'request',
        action: 'repair-and-retry',
        reason: 'schema_repairable',
        cooldownUntil: null,
      }
    }
    if (!repaired && !disableRequestRepair && SAMPLING_PATTERNS.some((pattern) => pattern.test(hay))) {
      return {
        scope: 'request',
        action: 'repair-and-retry',
        reason: 'sampling_repairable',
        cooldownUntil: null,
      }
    }
    if (!repaired && !disableRequestRepair && ADAPTIVE_PATTERNS.some((pattern) => pattern.test(hay))) {
      if (requestBody && !canRepairAdaptiveThinking(requestBody, model)) {
        return {
          scope: 'request',
          action: 'stop',
          reason: 'thinking_incompatible',
          cooldownUntil: null,
        }
      }
      return {
        scope: 'request',
        action: 'repair-and-retry',
        reason: 'thinking_repairable',
        cooldownUntil: null,
      }
    }
    // Deterministic Pydantic / request-schema validation 400s fail identically on
    // every healthy slot, so they must not trip the unit circuit breaker.
    if (isDeterministicRequestSchema400(message)) {
      return {
        scope: 'request',
        action: 'stop',
        reason: 'invalid_request_schema',
        cooldownUntil: null,
      }
    }
    return { scope: 'request', action: 'stop', reason: 'invalid_request', cooldownUntil: null, circuit: true }
  }
  if (status === 401) return classifyOAuth401(hasRefresh, hay)
  if (status === 403) {
    if (isProxyEdge403Text(message)) {
      return {
        scope: 'proxy',
        action: 'continue-and-cooldown',
        reason: 'proxy_or_edge_forbidden',
        cooldownUntil: now + 60_000,
        circuit: true,
      }
    }
    if (isFableModel(model)) {
      return {
        scope: 'account',
        action: 'continue',
        reason: 'fable_plan_denied',
        cooldownUntil: null,
        retrySameAccount: false,
        mark_tier: 'pro',
        circuit: true,
      }
    }
    return {
      scope: 'credential',
      action: 'continue-and-cooldown',
      reason: 'permission_denied',
      cooldownUntil: now + clampOauth401CooldownMs(oauth401CooldownMs),
      circuit: true,
    }
  }
  if (status === 429) {
    if (ENTITLEMENT_PATTERNS.some((pattern) => pattern.test(message))) {
      if (isFableModel(model) && isFableCreditsRequiredMessage(message)) {
        return {
          scope: 'account',
          action: 'continue',
          reason: 'fable_credits_required',
          cooldownUntil: null,
          retrySameAccount: false,
        }
      }
      return { scope: 'request', action: 'stop', reason: 'entitlement_required', cooldownUntil: null }
    }
    const facts = result.providerResult
    const upstreamHeaders = facts?.response_headers
    // #1139: CRAG reports this rejection before generation. Require the
    // provider's own HTTP observation; a bare 429 alone proves no request error.
    if (
      facts?.schema_version === 2 &&
      facts.source === 'provider_http' &&
      facts.http_status === 429 &&
      facts.error?.type === 'rate_limit_error' &&
      facts.error.message === 'Error' &&
      result.body?.error?.type === 'rate_limit_error' &&
      message === 'Error' &&
      upstreamHeaders &&
      typeof upstreamHeaders === 'object' &&
      !Array.isArray(upstreamHeaders) &&
      ![upstreamHeaders, result.headers].some((headers) =>
        Object.keys(headers || {}).some((name) => /^(anthropic-ratelimit-|retry-after$)/i.test(name)),
      )
    ) {
      return { scope: 'request', action: 'stop', reason: 'crag_opaque_429', cooldownUntil: null }
    }
    if (isUnifiedAccountLimit(result.headers)) {
      return {
        scope: 'account',
        action: 'continue-and-cooldown',
        reason: 'account_quota_exhausted',
        cooldownUntil: accountLimitUntil(reset, usage, now, message),
      }
    }
    if (isFableWindowLimit(result.headers) || isFableWindowLimit(upstreamHeaders)) {
      const fableReset =
        fableResetFromHeaders(result.headers, now) || fableResetFromHeaders(upstreamHeaders, now) || reset
      return {
        scope: 'model',
        action: 'continue-and-cooldown',
        reason: 'fable_rate_limited',
        model: FABLE_FAMILY_KEY,
        cooldownUntil: fableReset || now + 60_000,
      }
    }
    // The model name alone never decides scope (#163): only upstream text
    // naming a model family proves a model limit, and only a per-minute
    // limit proves RPM. A bare 429 stays unknown: this unit steps aside for
    // this request and a bounded usage probe decides the real scope.
    const namedFamily = modelFamilyInMessage(message)
    if (namedFamily) {
      return {
        scope: 'model',
        action: 'continue-and-cooldown',
        reason: `${namedFamily}_rate_limited`,
        model: namedFamily === 'fable' ? FABLE_FAMILY_KEY : normalizeModelKey(model),
        cooldownUntil: reset || now + 60_000,
        retrySameAccount: false,
      }
    }
    if (isShortWindowLimit(message, result.headers)) {
      return {
        scope: 'account',
        action: 'continue-and-cooldown',
        reason: 'rpm_limited',
        cooldownUntil: reset || now + 60_000,
        retrySameAccount: false,
      }
    }
    return {
      scope: 'account',
      action: 'continue-and-cooldown',
      reason: 'rate_limited_unknown',
      // Bounded short cooldown stops concurrent requests from hammering a
      // bare-429 account while never honoring long Retry-After headers or
      // parking unrelated models for long windows; the usage probe resolves
      // any deeper quota limit asynchronously.
      cooldownUntil: now + BARE_429_COOLDOWN_MS,
      retrySameAccount: false,
    }
  }
  if (status === 529) {
    // Original gate: RateLimitService writes overload_until. Do not also open the unit circuit.
    return {
      scope: 'provider',
      action: 'continue',
      reason: 'provider_overloaded',
      cooldownUntil: null,
      retrySameAccount: false,
    }
  }
  if (status === 408 || status === 502 || status === 503 || status === 504 || status >= 500) {
    const providerMessage = String(result?.providerResult?.error?.message || '')
    const combinedMessage = providerMessage ? `${message} ${providerMessage}`.trim() : message
    const combinedHay = providerMessage
      ? `${hay} ${result?.providerResult?.error?.type || ''} ${result?.providerResult?.error?.code || ''} ${providerMessage}`
      : hay
    const sub503 = classify503Subcategory({
      status,
      body: result?.body,
      providerResult: result?.providerResult,
      code: workerCode,
      upstreamType: result?.body?.error?.type || result?.providerResult?.error?.type,
      message: combinedMessage,
    })
    if (sub503?.source === 'local_slot_storage') {
      return {
        scope: 'worker',
        action: 'continue',
        reason: sub503.subCategory,
        cooldownUntil: null,
        retrySameAccount: false,
        circuit: true,
      }
    }
    if (
      sub503?.subCategory === ErrorCode.RUNTIME_QUEUE_FULL ||
      sub503?.subCategory === ErrorCode.RUNTIME_QUEUE_TIMEOUT ||
      sub503?.subCategory === ErrorCode.SLOT_BUSY ||
      workerCode === 'slot_busy' ||
      /no free slot|slot_busy/i.test(hay)
    ) {
      return continueWithoutCooldown({
        scope: 'worker',
        reason: sub503?.subCategory || 'slot_busy',
        retrySameAccount: false,
      })
    }
    // The VM's native Claude process died before answering (cgroup OOM or pids
    // limit, crash). The account is fine: try another unit, open no circuit.
    if (isNativeProcessExit(workerCode, combinedHay) || result?.providerResult?.error?.type === 'process_error') {
      return continueWithoutCooldown({
        scope: 'worker',
        reason: 'worker_process_exit',
        retrySameAccount: false,
      })
    }
    const preFirstFrame = !result.committed && result.firstByteAt == null
    // #1562: Pre-first-frame 502 timeout naming SOCKS/proxy is egress dial failure, not provider_timeout.
    if (
      status === 502 &&
      preFirstFrame &&
      isTimeoutFailure(workerCode, combinedMessage) &&
      /socks|proxy/i.test(combinedHay)
    ) {
      return proxyTransportFailure(now)
    }
    if (isFableModel(model) && (status === 408 || status === 504 || /timeout/i.test(message))) {
      return {
        scope: 'model',
        action: 'continue-and-cooldown',
        reason: 'fable_timeout',
        model: FABLE_FAMILY_KEY,
        cooldownUntil: now + 30_000,
      }
    }
    if (status === 408 || isTimeoutFailure(workerCode, combinedMessage)) {
      return continueWithoutCooldown({
        scope: 'provider',
        reason: 'provider_timeout',
      })
    }
    // #1562: Pre-first-frame 502 transport failure cools proxy on proxy markers, else switches unit via circuit.
    if (status === 502 && isPreFirstFrameTransportFailure(result, workerCode, message)) {
      if (isProxyFailure(workerCode, combinedMessage)) return proxyTransportFailure(now)
      return {
        scope: 'worker',
        action: 'continue',
        reason: 'upstream_network_error',
        cooldownUntil: null,
        retrySameAccount: false,
        circuit: true,
      }
    }

    // Remaining uncommitted incomplete 502 (post-first-frame stream drop or generic incomplete hop, not overload).
    if (result.terminalState === 'incomplete' && !result.committed && !/overload/i.test(message)) {
      return continueWithoutCooldown({
        scope: 'stream',
        reason: 'empty_response',
        retrySameAccount: true,
      })
    }
    return {
      ...overloadedUnit(now),
      reason: /overload/i.test(message) ? 'provider_overloaded' : 'upstream_server_error',
    }
  }
  return { scope: 'request', action: 'stop', reason: `http_${status}`, cooldownUntil: null }
}

export function classifyUpstreamResult(result, opts) {
  return attachFailureDecision(classifyUpstreamResultRaw(result, opts))
}

export function shouldContinue(policy) {
  return policy?.action === 'continue' || policy?.action === 'continue-and-cooldown'
}

export function normalizeModelKey(model) {
  return String(model || '')
    .trim()
    .toLowerCase()
}

function placeholderContent(role) {
  return [
    {
      type: 'text',
      text: role === 'assistant' ? '(assistant content removed)' : '(content removed)',
    },
  ]
}

function rectifyMessageContent(content, role) {
  if (!Array.isArray(content)) return content
  const next = []
  for (const block of content) {
    if (!block || typeof block !== 'object') {
      next.push(block)
      continue
    }
    if (block.type === 'text' && !String(block.text || '').trim()) continue
    if (block.type === 'thinking') {
      const text = String(block.thinking || '').trim()
      if (text) next.push({ type: 'text', text })
      continue
    }
    if (block.type === 'redacted_thinking') continue
    if (block.type === 'tool_result' && Array.isArray(block.content)) {
      next.push({ ...block, content: rectifyMessageContent(block.content, role) })
      continue
    }
    next.push(block)
  }
  return next.length ? next : placeholderContent(role)
}

/** Convert every thinking block to text and disable top-level thinking before retrying. */
export function repairAnthropicRequest(body = {}, policy = {}) {
  if (policy.action !== 'repair-and-retry') return body
  const reason = String(policy.reason || '')
  if (reason === 'prefill_repairable' || reason === 'tool_pair_repairable' || reason === 'schema_repairable') {
    return rectifyUnofficialRequestForRetry(body)
  }
  if (reason === 'search_repairable') {
    return flattenSearchResultHistory(body)
  }
  if (reason === 'cache_control_repairable') {
    return removeCacheControlFields(body)
  }
  if (reason === 'thinking_repairable') {
    const next = structuredClone(body)
    normalizeThinkingForModel(next)
    return next
  }
  // Sampling is owned by the outbound assembly, which rebuilds from caller input
  // after this repair runs; `dropSampling` there strips the fields. Removing them
  // here would only be refilled, and falling through would drop thinking as well.
  if (reason === 'sampling_repairable') return body
  const out = structuredClone(body)
  if (out.thinking) delete out.thinking
  if (Array.isArray(out.context_management?.edits)) {
    const edits = out.context_management.edits.filter((edit) => edit?.type !== 'clear_thinking_20251015')
    if (edits.length) out.context_management.edits = edits
    else delete out.context_management.edits
  }
  if (Array.isArray(out.messages)) {
    out.messages = out.messages.map((message) => {
      if (!Array.isArray(message?.content)) return message
      return { ...message, content: rectifyMessageContent(message.content, message.role) }
    })
  }
  return out
}
