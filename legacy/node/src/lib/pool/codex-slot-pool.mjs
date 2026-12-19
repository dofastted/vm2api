/**
 * OpenAI / Codex slot readiness, quota schedule, model gate, and failover helpers.
 *
 * M3 cutover (D4): pure stateless predicates & metadata evaluators ONLY.
 * All OpenAI/Codex slot selection, tier ranking, SWRR, sticky routing, and
 * session serialization are delegated solely to Rust `kin-scheduler`.
 */
import { isCodexVm } from '../vm/vm-kind.mjs'
import {
  extraToCodexSnapshot,
  extractCodexWindows,
  normalizeCodexLimits,
  codexQuotaPark,
  hasSpendableCodexCredits,
} from '../protocol/codex-usage.mjs'
import { isLeftoverQuotaScheduleOff, isQuotaWindowReason } from './availability.mjs'
import { resolveCredentialScheduleLevel } from './credential-weight.mjs'
import { expiresAtToMs } from '../oauth/oauth-credentials.mjs'
import { modelMatchesAllowlist } from './slot-model-gate.mjs'
import { proxyBlockedReason } from '../vm/proxy-policy.mjs'
import { activeHoursOf, evaluateActiveHours } from './active-hours.mjs'
import { effectiveOpenAIPolicy, evaluateOpenAIQuotaGate, normalizeOpenAIQuotaPolicy } from './openai-quota-policy.mjs'
import { isContentPolicyErrorCode } from '../core/refusal-guard.mjs'
import { classifyErrorClass } from '../scheduler/scheduler-runtime.mjs'
import { attachFailureDecision } from './unit-decision.mjs'
import { isOrganizationDisabledText, isProxyEdge403Text } from './upstream-error-policy.mjs'

// `stopped` is leftover Claude docker lifecycle. Codex kernel is independent.
const HARD_UNAVAILABLE = new Set(['dead', 'error', 'disabled'])

function nullableFiniteNumber(value) {
  if (value == null || (typeof value === 'string' && value.trim() === '')) return null
  const n = Number(value)
  return Number.isFinite(n) ? n : null
}

function windowMinutesOf(win) {
  if (win?.window_minutes != null) return win.window_minutes
  const match = /^(\d+)([mhd])$/i.exec(String(win?.id || '').trim())
  if (!match) return null
  const amount = Number(match[1])
  if (!Number.isFinite(amount) || amount <= 0) return null
  const unit = match[2].toLowerCase()
  if (unit === 'm') return amount
  if (unit === 'h') return amount * 60
  return amount * 1440
}

function extraFromSummary(vm) {
  if (vm?.codex?.extra && typeof vm.codex.extra === 'object') return vm.codex.extra
  if (vm?.codex_extra && typeof vm.codex_extra === 'object') return vm.codex_extra
  const usage = vm?.codex_usage
  const snap = usage?.snapshot
  if (snap && typeof snap === 'object' && Object.hasOwn(snap, 'primary_used_percent')) {
    return {
      codex_primary_used_percent: snap.primary_used_percent,
      codex_primary_reset_after_seconds: snap.primary_reset_after_seconds,
      codex_primary_window_minutes: snap.primary_window_minutes,
      codex_primary_reset_at: snap.primary_reset_at,
      codex_secondary_used_percent: snap.secondary_used_percent,
      codex_secondary_reset_after_seconds: snap.secondary_reset_after_seconds,
      codex_secondary_window_minutes: snap.secondary_window_minutes,
      codex_secondary_reset_at: snap.secondary_reset_at,
      codex_limited_until: vm?.codex_limited_until || null,
    }
  }
  const windows = Array.isArray(usage?.windows) ? usage.windows : []
  const custom = windows.filter((w) => w?.id && w.id !== '5h' && w.id !== '7d')
  if (custom.length) {
    const first = windows[0] || {}
    const second = windows[1] || {}
    return {
      codex_primary_used_percent: first.used_percent ?? null,
      codex_primary_reset_at: first.reset_at ?? null,
      codex_primary_reset_after_seconds: first.reset_after_seconds ?? null,
      codex_primary_window_minutes: windowMinutesOf(first),
      codex_secondary_used_percent: second.used_percent ?? null,
      codex_secondary_reset_at: second.reset_at ?? null,
      codex_secondary_reset_after_seconds: second.reset_after_seconds ?? null,
      codex_secondary_window_minutes: windowMinutesOf(second),
      codex_limited_until: vm?.codex_limited_until || null,
    }
  }
  const w5 = windows.find((w) => w?.id === '5h') || {}
  const w7 = windows.find((w) => w?.id === '7d') || {}
  const limits = usage?.limits || {}
  return {
    codex_5h_used_percent: w5.used_percent ?? limits.used_5h_percent ?? null,
    codex_7d_used_percent: w7.used_percent ?? limits.used_7d_percent ?? null,
    codex_5h_reset_at: w5.reset_at ?? limits.reset_5h_at ?? vm?.reset_5h ?? null,
    codex_7d_reset_at: w7.reset_at ?? limits.reset_7d_at ?? vm?.reset_7d ?? null,
    codex_5h_window_minutes: w5.window_minutes ?? limits.window_5h_minutes ?? null,
    codex_7d_window_minutes: w7.window_minutes ?? limits.window_7d_minutes ?? null,
    codex_limited_until: vm?.codex_limited_until || null,
  }
}

function extraPark(vm, now) {
  return codexQuotaPark(extraFromSummary(vm), now, { waiveWindowCaps: hasSpendableCodexCredits(vm, now) })
}

function quotaReset7dAt(vm) {
  const limits = normalizeCodexLimits(extraToCodexSnapshot(extraFromSummary(vm)))
  const ms = Date.parse(limits.reset_7d_at || vm?.reset_7d || '')
  return Number.isFinite(ms) ? ms : null
}

function stressOf(vm) {
  const u5 = nullableFiniteNumber(vm?.utilization_5h)
  const u7 = nullableFiniteNumber(vm?.utilization_7d)
  const windows = extractCodexWindows(extraToCodexSnapshot(extraFromSummary(vm)))
  const windowRatios = windows
    .map((w) => nullableFiniteNumber(w.used_percent))
    .filter((v) => v != null)
    .map((v) => v / 100)
  return Math.max(u5 ?? 0, u7 ?? 0, ...windowRatios, 0)
}

function parkUntil(vm, now) {
  const until = Date.parse(vm?.codex_limited_until || '')
  if (Number.isFinite(until)) return until
  return extraPark(vm, now).until || now
}

export function isCodexSlotReady(vm, now = Date.now()) {
  if (!vm || !isCodexVm(vm)) return false
  if (proxyBlockedReason(vm.proxy)) return false
  if (vm.schedulable === false && !isLeftoverQuotaScheduleOff(vm)) return false
  if (!vm.has_token) return false
  const expMs = expiresAtToMs(vm.expires_at || vm.codex?.expires_at)
  if (expMs && expMs <= now && !vm.has_refresh) return false
  const status = String(vm.status || '').toLowerCase()
  if (HARD_UNAVAILABLE.has(status)) return false
  return true
}

export function isCodexSlotParked(vm, now = Date.now(), policy = null) {
  const until = Date.parse(vm?.codex_limited_until || '')
  if (Number.isFinite(until) && until > now) return true
  return extraPark(vm, now).limited || evaluateOpenAIQuotaGate(vm, policy || {}, now).limited
}

export function codexScheduleLevel(vm, now = Date.now(), resetAt = undefined, options = {}) {
  let effectiveNow = now
  let effectiveReset = resetAt
  let effectiveOptions = options
  if (now && typeof now === 'object') {
    effectiveOptions = now
    effectiveNow = Date.now()
    effectiveReset = undefined
  }
  if (effectiveReset === undefined) {
    const localReset = quotaReset7dAt(vm)
    if (localReset != null && localReset > effectiveNow) {
      effectiveReset = localReset
    } else if (effectiveOptions?.fallbackResetAt != null) {
      effectiveReset = effectiveOptions.fallbackResetAt
    } else {
      effectiveReset = localReset
    }
  }
  return resolveCredentialScheduleLevel({
    vm,
    manualLevel: vm?.schedule_level_manual ?? undefined,
    resetAt: effectiveReset,
    now: effectiveNow,
    ...(effectiveOptions && Object.hasOwn(effectiveOptions, 'resetPriority')
      ? { resetPriority: effectiveOptions.resetPriority }
      : {}),
  })
}

export function codexAccountStatus(vm, now = Date.now(), policy = null) {
  if (!vm || !isCodexVm(vm)) return 'error'
  if (proxyBlockedReason(vm.proxy)) return 'disabled'
  if (vm.schedulable === false && !isLeftoverQuotaScheduleOff(vm)) return 'disabled'
  const status = String(vm.status || '').toLowerCase()
  if (status === 'disabled') return 'disabled'
  if (status === 'dead' || status === 'error') return 'error'
  if (!vm.has_token) return 'error'
  if (isCodexSlotParked(vm, now, policy) || codexQuotaWindowReason(vm, now)) return 'quota_exhausted'
  return 'normal'
}

/** Panel allowlist on a GPT slot. No model or no list means allowed. */
export function codexSlotAllowsModel(vm, model) {
  if (!model) return true
  return modelMatchesAllowlist(model, vm?.allowed_models ?? vm?.policy?.allowed_models)
}

/** Distinct conversation windows on a GPT slot. 0 = off. */
export function codexMaxSessions(vm, policy = null) {
  const n = effectiveOpenAIPolicy(vm, normalizeOpenAIQuotaPolicy(policy)).max_sessions
  return n > 0 ? Math.round(n) : 0
}

const CODEX_REFUSAL_RE = /content_policy|usage_policy|refusal|guard/i
const CODEX_NON_FAILOVER_REQUEST_RE = /invalid_request|tool_arguments_mismatch|upstream_protocol_error/i
const CODEX_TOKEN_EXPIRED_RE = /token is expired|authentication token is expired|expired access token|invalid_grant/i
// A rotation race can report invalid_grant; only explicit revocation proves grant death.
const CODEX_GRANT_REVOKED_RE = /token has been revoked|token_revoked|invalidated oauth token|oauth_revoked/i
const CODEX_PROXY_FAILURE_RE =
  /proxy|socks|dial|dns|tls|connect|splice_rst|reset by peer|econnrefused|ehostunreach|enetunreach/i
// The ChatGPT backend reports a spent Codex credential as HTTP 400 `api_error`
// with a message-only payload ("The usage limit has been reached"); no
// machine-readable `error.code` is present in that form.
const CODEX_USAGE_LIMIT_MESSAGE_RE = /usage limit (?:has been |)reached/i

function codexPolicyBase({ status, code, message }) {
  return {
    retrySameAccount: false,
    retrySame: false,
    failoverable: false,
    grantDead: false,
    organizationDisabled: false,
    proxyEdgeForbidden: false,
    refusal: false,
    tokenExpired: false,
    status,
    code,
    message,
  }
}

export const CODEX_AUDIO_UNSUPPORTED = 'codex_audio_unsupported'

function codexAudioFailover(body) {
  const permitsRetry = (value) =>
    value?.failoverable !== false && value?.error?.failoverable !== false && value?.error?.details?.retryable !== false
  let retry = permitsRetry(body)
  let error = body?.error
  // HTTP errors embed the upstream body, WS validation errors retain the original fields.
  const prefix = 'upstream status 400: '
  if (error?.code === 'upstream_status' && typeof error.message === 'string' && error.message.startsWith(prefix)) {
    try {
      const nested = JSON.parse(error.message.slice(prefix.length))
      retry = retry && permitsRetry(nested)
      error = nested?.error
    } catch {
      return null
    }
  }
  const unsupported =
    error?.type === 'invalid_request_error' &&
    error.code === 'invalid_value' &&
    error.param === 'input' &&
    typeof error.message === 'string' &&
    /^(?:audio input is not supported by this model|this model does not support audio input)[.!?]?$/i.test(
      error.message.trim(),
    )
  return unsupported ? retry : null
}

/**
 * Unified Codex failure classifier shared by main inference, /search, and /images.
 * Preserves legacy failover semantics, emits canonical FailureDecision + stateEffect,
 * and enforces §2.9 (bare 401/403 never permanently unschedules).
 */
export function classifyCodexFailure(
  result,
  { now = Date.now(), allow402Failover = false, failoverAny5xx = false, inputAudio = false } = {},
) {
  if (!result || result.ok === true) return null
  const status = Number(result.status) || 0
  const bodyErr = result.body?.error
  const code = String(
    bodyErr?.code || result.error_code || (typeof result.error === 'string' ? result.error : '') || '',
  ).trim()
  const message = String(
    bodyErr?.message || (typeof result.error === 'string' ? result.error : '') || result.message || '',
  ).trim()
  const hay = `${code} ${message}`.trim()
  const base = codexPolicyBase({ status, code, message })
  const sent = String(result.upstreamSent ?? result.headers?.['x-kin-upstream-sent'] ?? '')
  const sentUnknown = sent === 'unknown'

  if (result.committed === true) {
    return attachFailureDecision({
      ...base,
      scope: 'stream',
      action: 'stop',
      reason: 'downstream_committed',
      cooldownUntil: null,
      // No more failover after downstream commit. Keep the lease report valid for Rust ErrorClass.
      errorClass: 'unknown',
    })
  }

  const audioFailover =
    inputAudio &&
    status === 400 &&
    sent === '1' &&
    !result.transportError &&
    (result.upstreamStatus == null || Number(result.upstreamStatus) === 400)
      ? codexAudioFailover(result.body)
      : null
  if (audioFailover != null) {
    const failoverable = audioFailover && !/^(false|0)$/i.test(result.headers?.['x-should-failover'])
    return attachFailureDecision({
      ...base,
      scope: 'model',
      action: failoverable ? 'continue' : 'stop',
      reason: CODEX_AUDIO_UNSUPPORTED,
      cooldownUntil: null,
      failoverable,
      errorClass: 'client4xx',
    })
  }

  if (status !== 401 && (isContentPolicyErrorCode(code) || CODEX_REFUSAL_RE.test(hay))) {
    return attachFailureDecision({
      ...base,
      scope: 'request',
      action: 'stop',
      reason: 'content_policy_refusal',
      cooldownUntil: null,
      refusal: true,
      errorClass: 'refusal',
    })
  }

  if ((status === 400 || status === 401 || status === 403) && isOrganizationDisabledText(hay)) {
    return attachFailureDecision({
      ...base,
      scope: 'account',
      action: 'continue',
      reason: 'organization_disabled',
      cooldownUntil: Number.MAX_SAFE_INTEGER,
      pauseSchedule: true,
      unschedulable: true,
      unschedulableReason: 'organization_disabled',
      failoverable: !sentUnknown,
      organizationDisabled: true,
      errorClass: 'permanent_ban',
    })
  }

  if (result.grantDead === true || ((status === 401 || status === 403) && CODEX_GRANT_REVOKED_RE.test(hay))) {
    return attachFailureDecision({
      ...base,
      scope: 'credential',
      action: 'continue',
      reason: 'oauth_revoked',
      cooldownUntil: Number.MAX_SAFE_INTEGER,
      unschedulable: true,
      unschedulableReason: 'oauth_revoked',
      failoverable: !sentUnknown,
      grantDead: true,
      errorClass: 'permanent_ban',
    })
  }

  if (status !== 401 && CODEX_NON_FAILOVER_REQUEST_RE.test(hay)) {
    return attachFailureDecision({
      ...base,
      scope: 'request',
      action: 'stop',
      reason: 'invalid_request',
      cooldownUntil: null,
      errorClass: 'client4xx',
    })
  }

  if (status === 403 && isProxyEdge403Text(hay)) {
    return attachFailureDecision({
      ...base,
      scope: 'proxy',
      action: 'continue-and-cooldown',
      reason: 'proxy_or_edge_forbidden',
      cooldownUntil: now + 60_000,
      circuit: true,
      failoverable: !sentUnknown,
      proxyEdgeForbidden: true,
      errorClass: 'transport',
    })
  }

  if (status === 401 && CODEX_TOKEN_EXPIRED_RE.test(hay)) {
    return attachFailureDecision({
      ...base,
      scope: 'credential',
      action: 'continue',
      reason: 'oauth_refresh_required',
      cooldownUntil: null,
      retrySameAccount: !sentUnknown,
      retrySame: !sentUnknown,
      failoverable: !sentUnknown,
      tokenExpired: true,
      errorClass: 'auth_error',
    })
  }

  if (status === 401 || status === 403 || (allow402Failover && status === 402)) {
    return attachFailureDecision({
      ...base,
      scope: status === 401 ? 'account' : 'credential',
      action: 'continue',
      reason: status === 401 ? 'upstream_auth_error' : 'permission_denied',
      cooldownUntil: null,
      failoverable: !sentUnknown,
      errorClass:
        status === 401 || status === 403
          ? 'auth_error'
          : classifyErrorClass({ status, errorCode: code, reason: message }),
    })
  }

  if (status === 429 || /usage_limit_reached/.test(code) || CODEX_USAGE_LIMIT_MESSAGE_RE.test(message)) {
    const isUsageLimit = code === 'usage_limit_reached' || CODEX_USAGE_LIMIT_MESSAGE_RE.test(message)
    return attachFailureDecision({
      ...base,
      scope: 'account',
      action: 'continue-and-cooldown',
      reason: isUsageLimit ? 'usage_limit_reached' : 'rate_limited',
      cooldownUntil: now + 60_000,
      failoverable: !sentUnknown,
      errorClass: isUsageLimit
        ? 'quota_exhausted'
        : classifyErrorClass({ status: status || 429, errorCode: code, reason: message }),
    })
  }

  const isTransport = result.transportError === true || status === 0
  const isTimeout = status === 408 || status === 504 || code === 'upstream_timeout'
  const is502Transport = status === 502 && /upstream_transport|worker_transport|transport/i.test(code)
  const is503Failover =
    status === 503 &&
    (code === 'no_capacity' ||
      code === 'overloaded' ||
      /server_error|provider_error|upstream_error|overloaded_error|server_is_overloaded|internal_error/i.test(code))
  const is5xxFailover =
    (status === 500 || status === 502 || status === 504) &&
    (code === '' ||
      /server_error|provider_error|upstream_error|overloaded_error|server_is_overloaded|internal_error/i.test(code))
  const isTokenCodeFailover = /usage_limit_reached|upstream_auth|no_credential|sticky_unavailable/.test(code)
  const isServer503Same =
    status === 503 &&
    (code === '' ||
      /server_error|provider_error|upstream_error|overloaded_error|internal_error|server_is_overloaded|transport/i.test(
        code,
      ))
  const retrySame =
    !sentUnknown && (isTransport || status === 408 || is5xxFailover || isServer503Same || is502Transport)
  const failoverable =
    !sentUnknown &&
    (isTransport ||
      status === 408 ||
      is503Failover ||
      is502Transport ||
      is5xxFailover ||
      isTokenCodeFailover ||
      (failoverAny5xx && status >= 500))
  const proxyTransport = isTransport && CODEX_PROXY_FAILURE_RE.test(hay)
  return attachFailureDecision({
    ...base,
    scope: proxyTransport ? 'proxy' : isTimeout ? 'transport' : failoverable ? 'provider' : 'request',
    action: failoverable ? 'continue' : 'stop',
    reason: code || (isTransport ? 'transport_error' : isTimeout ? 'upstream_timeout' : `http_${status || 'error'}`),
    cooldownUntil: null,
    retrySameAccount: retrySame,
    retrySame,
    failoverable,
    errorClass: classifyErrorClass({
      status,
      errorCode: code,
      reason: message,
      isTransport,
      isTimeout,
    }),
  })
}

export function isCodexFailoverError(result) {
  return Boolean(classifyCodexFailure(result)?.failoverable)
}

export function codexQuotaWindowReason(vm, now = Date.now()) {
  const extra = extraFromSummary(vm)
  const waived = hasSpendableCodexCredits(vm, now)
  const windows = extractCodexWindows(extraToCodexSnapshot(extra))
  const isLiveCap = (win) => {
    if (waived || !win) return false
    const used = nullableFiniteNumber(win.used_percent)
    if (used == null || used < 100) return false
    const reset = Date.parse(win.reset_at || '')
    return !Number.isFinite(reset) || reset > now
  }
  if (isLiveCap(windows.find((w) => w.id === '5h'))) return 'quota_5h_header'
  if (isLiveCap(windows.find((w) => w.id === '7d'))) return 'quota_7d_header'
  const other = windows.find((w) => w.id !== '5h' && w.id !== '7d' && isLiveCap(w))
  if (other) return `quota_${other.id}_header`
  if (codexQuotaPark(extra, now, { waiveWindowCaps: waived }).limited) return 'quota_5h_header'
  return null
}

function codexRestrictionUntil(vm, now) {
  const extra = extraFromSummary(vm)
  const windows = extractCodexWindows(extraToCodexSnapshot(extra))
  const windowResets = hasSpendableCodexCredits(vm, now) ? [] : windows.map((w) => w.reset_at)
  const futures = [...windowResets, extra.codex_limited_until]
    .map((value) => Date.parse(value || ''))
    .filter((value) => Number.isFinite(value) && value > now)
  return futures.length ? Math.min(...futures) : now + 5 * 60_000
}

function hasQuotaRestriction(vm) {
  const reason = vm?.claude?.temp_unschedulable_reason || vm?.temp_unschedulable_reason
  return isQuotaWindowReason(reason)
}

/**
 * Pure quota-schedule evaluation used by `vm-registry.mjs` (`syncCodexQuotaSchedule`).
 */
export function evaluateCodexQuotaSchedule(vm, now = Date.now(), policy = null) {
  if (!vm || !isCodexVm(vm)) return { action: 'keep', reason: null }
  const hardReason = codexQuotaWindowReason(vm, now)
  const local = evaluateOpenAIQuotaGate(vm, normalizeOpenAIQuotaPolicy(policy), now)
  const reason = hardReason || (local.limited ? local.reason : null)
  const leftover = isLeftoverQuotaScheduleOff(vm)
  if (reason) {
    const until = hardReason ? codexRestrictionUntil(vm, now) : local.until
    return { action: leftover ? 'restore' : 'restrict', reason, until }
  }
  if (policy == null && /_local$/.test(vm?.claude?.temp_unschedulable_reason || vm?.temp_unschedulable_reason || '')) {
    return { action: 'keep', reason: vm?.claude?.temp_unschedulable_reason || vm?.temp_unschedulable_reason }
  }
  if (leftover) return { action: 'enable', reason: null }
  if (hasQuotaRestriction(vm)) return { action: 'clear', reason: null }
  return { action: 'keep', reason: null }
}

/**
 * Pure read-only readiness filter retained ONLY for non-dispatch inspection
 * (e.g. `GET /v1/usage?platform=openai`). Never acts as an inference scheduler.
 */
export function pickCodexSlots(vms, { pin = null, now = Date.now(), quotaPolicy = null, model = null } = {}) {
  const list = Array.isArray(vms) ? vms : []
  if (pin) {
    const vm = list.find((item) => item?.id === pin) || null
    if (!vm || !isCodexVm(vm)) return { error: 'platform_mismatch', pin, ids: [], ready: [], parked: [] }
    const blocked = proxyBlockedReason(vm.proxy)
    if (blocked) return { error: blocked, pin, ids: [], ready: [], parked: [] }
    return { ids: [vm.id], pin, ready: [vm.id], parked: [] }
  }
  const ready = []
  const parked = []
  const resting = []
  let restUntil = null
  for (const vm of list) {
    if (!isCodexSlotReady(vm, now)) continue
    const rest = evaluateActiveHours(activeHoursOf(vm), now, vm.timezone)
    if (!rest.active) {
      resting.push(vm.id)
      if (codexSlotAllowsModel(vm, model)) restUntil = restUntil == null ? rest.until : Math.min(restUntil, rest.until)
      continue
    }
    if (isCodexSlotParked(vm, now, quotaPolicy)) parked.push(vm)
    else ready.push(vm)
  }
  ready.sort((a, b) => {
    const d = codexScheduleLevel(b, now).level - codexScheduleLevel(a, now).level || stressOf(a) - stressOf(b)
    return d !== 0 ? d : String(a.id).localeCompare(String(b.id))
  })
  parked.sort((a, b) => {
    const d = parkUntil(a, now) - parkUntil(b, now)
    return d !== 0 ? d : String(a.id).localeCompare(String(b.id))
  })
  const ids = [...ready, ...parked].map((vm) => vm.id)
  if (!ids.length) {
    if (restUntil != null) return { error: 'pool_resting', retryAt: restUntil, ids: [], ready: [], parked: [], resting }
    return { error: 'no_codex_vm', ids: [], ready: [], parked: [], resting }
  }
  return {
    ids,
    ready: ready.map((vm) => vm.id),
    parked: parked.map((vm) => vm.id),
    resting,
  }
}
