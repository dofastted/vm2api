/**
 * Codex hop from handle-protocol backed solely by Rust `kin-scheduler` (M3 / D4).
 * Claude convert/pool/CRS never runs here; OpenAI nodes are hard-locked to passthrough.
 */
import { recordCodexOverloadAttempt } from './codex-overload-attempt.mjs'
import { codexViewOfResponsesHistory } from './responses-replay.mjs'
import crypto from 'node:crypto'
import path from 'node:path'
import { maxAccountsPerRequest, resolveStreamIdleTimeoutMs } from '../core/config.mjs'
import { upstreamRiskClientError } from './intercept-gate.mjs'
import { buildAnthropicSseError } from './stream-truncation.mjs'
import { isClientStream, fromClaudeToOpenAIChat, fromClaudeToOpenAICompletions } from './convert.mjs'
import { getVm, listVms, markUnschedulable, persistCodexUsage } from '../vm/vm-registry.mjs'
import {
  codexIdentityFromUserAgent,
  codexUserAgentOverride,
  isCodexProtocolAllowed,
  isCodexVm,
  normalizeCodexRouting,
} from './codex-route.mjs'
import { keyAllowsVm, keyScopeFromRequest, vmPoolDenial } from '../admin/key-scope.mjs'
import { ownerScopeFromRequest, pinnedVmIdFromRequest, vmMatchesOwnerScope } from '../admin/resource-owner.mjs'
import { restrictCodexClient } from './codex-restriction.mjs'
import {
  responsesSseToChatChunk,
  responsesSseToAnthropicEvents,
  createAnthropicSseState,
  createResponsesSseEventNamer,
  assembleCodexBodyFromSse,
  codexBodyToAnthropicMessage,
  codexCompatibleFunctionTools,
  isToolArgumentsError,
  toCodexResponses,
} from './codex-convert.mjs'
import {
  extraFromCodexHeaders,
  codexCreditsFromHeaders,
  codexQuotaPark,
  codexFailureParkFallbackMs,
} from './codex-usage.mjs'
import { disjointOpenaiUsage, mergeUsage, preferUsage } from './openai-usage.mjs'
import {
  acquireCodexKernelInFlight,
  callCodexAccountOp,
  invalidateCodexKernelHealthCache,
  streamCodexKernel,
} from '../transport/codex-kernel-client.mjs'
import { ensureRedaction, maskJson, restoreJsonValue } from '../redaction/runtime.mjs'
import {
  codexKernelRequestOptions,
  ensureCodexKernel,
  getCodexKernelMode,
  upsertSharedCodexAccount,
  writeCodexKernelConfig,
} from '../transport/codex-kernel-supervisor.mjs'
import { deriveCodexIdentityFromComputerProfile, readComputerProfile } from '../identity/unified-identity.mjs'
import { isLocalEgressProxy } from '../vm/egress.mjs'
import { vmNodeId } from '../cluster/placement.mjs'
import { hostProxyUrlForVm } from '../vm/slot-host.mjs'
import {
  openaiUsageAccountId,
  readCodexAccounts,
  upsertCodexAccount,
  persistCodexCredentialState,
  markCodexGrantDead,
} from '../vm/codex-slot.mjs'
import {
  clientBlockErrorOf,
  isTrustedGateDecision,
  projectCandidateAccounts,
  resolveRiskReposAsync,
  runUnifiedPreDispatch,
} from './unified-pre-dispatch.mjs'
import {
  CODEX_APP_VERSION,
  CODEX_CATALOG_ORIGINATOR,
  CODEX_IMAGE_EDITS_URL,
  CODEX_IMAGE_GENERATIONS_URL,
  CODEX_SEARCH_URL,
  CODEX_USER_AGENT,
  makeProxyFetch,
  refreshCodexAccessToken,
} from './codex-models.mjs'
import {
  CODEX_AUDIO_UNSUPPORTED,
  classifyCodexFailure,
  codexSlotAllowsModel,
  isCodexFailoverError,
} from '../pool/codex-slot-pool.mjs'
import { getActiveCodexRuntimeStore } from '../pool/codex-runtime-store.mjs'
import { getCacheRuntime } from '../cache/index.mjs'
import { BoundedLruCache } from '../cache/cache-client.mjs'
import { deriveCredentialKey } from '../stats/credential-lifecycle-tracker.mjs'
import { applyOpenaiWashLog } from './openai-wash.mjs'
import { canonicalImageToolModel, imageGenerationTools } from './image-tool-models.mjs'
import { isImageToolModelEnabled } from './gpt-model-policy.mjs'
import { reasoningEffortOf, sessionIdForLog } from './log-fields.mjs'
import { redactHeaders } from '../admin/request-log.mjs'
import {
  extractCallerSession,
  extractFirstUserIdentity,
  firstUserIdentityText,
  outboundSessionMode,
  resolveOutboundSessionId,
  resolveSchedulerIdentity,
} from '../identity/identity-rewrite.mjs'
import { clientIp } from '../pool/sticky-router.mjs'
import { withCredentialRefreshLock } from '../transport/go-worker-client.mjs'
import { queueAllowedByHeaders } from './queue-hint.mjs'
import {
  SchedulerApiError,
  SchedulerUnavailableError,
  VIRTUAL_POOL_IDS,
  classifyErrorClass,
  formatNodeKey,
  formatSchedulerError,
} from '../scheduler/scheduler-runtime.mjs'
import {
  classify503Subcategory,
  extractErrorLogFields,
  isClientCancelledResult,
  resolveLoggedErrorCode,
  rewriteClient503To429,
} from '../core/errors.mjs'

// Official Codex client headers for ChatGPT Responses. Auth is attached by the kernel.
const CODEX_KERNEL_HEADER_ALLOWLIST = Object.freeze([
  'openai-beta',
  'session-id',
  'thread-id',
  'x-client-request-id',
  'x-codex-beta-features',
  'x-codex-installation-id',
  'x-codex-parent-thread-id',
  'x-codex-turn-metadata',
  'x-codex-turn-state',
  'x-codex-window-id',
  'x-openai-internal-codex-responses-lite',
  'x-openai-memgen-request',
  'x-openai-subagent',
])

const CODEX_OBS_MAX_CONCURRENCY = 10_000
const CODEX_OBS_SLOT_TTL_SEC = 300

/**
 * Non-blocking, fail-open Codex hop observability:
 * - Optionally guards local `kin-codex-kernel` process recycling (`acquireCodexKernelInFlight`).
 * - Mirrors active hop slot + minute-bucket RPM into `ConcurrencyCache` (Redis ZSET/bucket in
 *   cluster mode, local Map fallback otherwise) so panels across all instances see real cluster
 *   `inflight` & `rpm`. Rust `kin-scheduler` stays the sole admission authority.
 */
function beginCodexHopObservability(vmId, { trackKernelInFlight = false } = {}) {
  const releaseKernel = trackKernelInFlight ? acquireCodexKernelInFlight(vmId) : null
  const concurrency = vmId ? getCacheRuntime()?.concurrency || null : null
  let released = false
  let acquiredPromise = null
  const scope = vmId ? `codex:${vmId}` : ''
  const slotReqId = concurrency && scope ? crypto.randomUUID() : ''
  if (concurrency && scope) {
    try {
      acquiredPromise = Promise.resolve(
        concurrency.acquire(scope, slotReqId, CODEX_OBS_MAX_CONCURRENCY, CODEX_OBS_SLOT_TTL_SEC),
      ).catch(() => false)
      if (typeof concurrency.recordRpmObservation === 'function') {
        Promise.resolve(concurrency.recordRpmObservation('codex', vmId)).catch(() => {})
      }
    } catch {}
  }
  const release = () => {
    if (released) return
    released = true
    releaseKernel?.()
    if (!concurrency || !scope || !slotReqId) return
    if (!concurrency.cache?.hasRedis) {
      Promise.resolve(concurrency.release(scope, slotReqId)).catch(() => {})
      return
    }
    if (acquiredPromise) {
      acquiredPromise
        .then((acquired) => {
          if (acquired) return concurrency.release(scope, slotReqId)
        })
        .catch(() => {})
    }
  }
  // `ensureCodexKernel` recognises only the handle `acquireCodexKernelInFlight` registered, not
  // this wrapper (`ownsCodexKernelInFlight`), so expose it for the caller to pass as `requestLease`.
  release.kernelLease = releaseKernel
  return release
}

function headerString(headers, name) {
  const value = headers?.[name]
  return typeof value === 'string' && value.trim() ? value : ''
}

function codexKernelHeaders(reqHeaders = {}, body = {}, session = null) {
  const headers = {}
  for (const name of CODEX_KERNEL_HEADER_ALLOWLIST) {
    const value = headerString(reqHeaders, name)
    if (value) headers[name] = value
  }
  if (typeof session?.session_id === 'string' && session.session_id) {
    headers['session-id'] = session.session_id
  }
  const model = typeof body?.model === 'string' ? body.model.trim() : ''
  if (model) {
    const tier = typeof body?.service_tier === 'string' ? body.service_tier.trim().toLowerCase() : ''
    headers['x-codex-routing-hint'] =
      tier && tier !== 'default' && tier !== 'standard' && tier !== 'auto'
        ? `model=${model};tier=${tier}`
        : `model=${model}`
  }
  return headers
}

// A borrowed slot can own a response without owning the session's sticky pin.
const codexResponseOwners = new BoundedLruCache(2048)
const responseOwnerTtlMs = 30 * 60_000

function responseOwnerKey(projectRoot, id) {
  const digest = crypto
    .createHash('sha256')
    .update(JSON.stringify([projectRoot, id]))
    .digest('hex')
  return `sched:codex-response:${digest}`
}

async function lookupResponseOwner(projectRoot, id) {
  const key = responseOwnerKey(projectRoot, id)
  const local = codexResponseOwners.get(key)
  if (local.hit) return local.value
  const cache = getCacheRuntime()?.stateClient
  if (cache?.hasRedis) return (await cache.get(key)).value
}

function sessionFrom(req, body) {
  const headers = req.headers || {}
  return {
    session_id:
      headers['x-session-id'] ||
      headers['session-id'] ||
      headers['x-conversation-id'] ||
      body?.conversation_id ||
      body?.session_id ||
      null,
    previous_response_id: body?.previous_response_id || null,
  }
}

/** Session seed identity: first non-empty input item, first non-reminder block (firstUserIdentityText). */
function firstUserIdentityFromCodex(body = {}) {
  if (typeof body?.input === 'string') return body.input
  if (Array.isArray(body?.input)) {
    for (const item of body.input) {
      const texts =
        typeof item === 'string'
          ? [item]
          : typeof item?.content === 'string'
            ? [item.content]
            : Array.isArray(item?.content)
              ? item.content.map((part) =>
                  typeof part === 'string' ? part : typeof part?.text === 'string' ? part.text : '',
                )
              : []
      const text = firstUserIdentityText(texts).trim()
      if (text) return text
    }
  }
  return extractFirstUserIdentity(body?.messages) || String(body?.prompt || '')
}

/** Codex failover shares the Claude pool's attempt budget and Web SSOT account cap. */
export function codexFailoverBudget(routing = {}) {
  const failover = routing?.failover || {}
  const attempts = Number(failover.max_total_attempts)
  const switches = Number(failover.max_account_switches)
  const sameRetries = Number(failover.max_same_account_retries)
  const maxAccounts = maxAccountsPerRequest(failover)
  const rawSwitches = Number.isFinite(switches) && switches >= 0 ? Math.min(63, Math.floor(switches)) : 3
  return {
    maxAccounts,
    maxAttempts: Number.isFinite(attempts) && attempts > 0 ? Math.min(64, Math.floor(attempts)) : 12,
    maxSwitches: Math.min(rawSwitches, Math.max(0, maxAccounts - 1)),
    maxSameAccountRetries: Number.isFinite(sameRetries) && sameRetries >= 0 ? Math.min(16, Math.floor(sameRetries)) : 3,
  }
}

function upstreamSentOf(result) {
  const raw = result?.upstreamSent ?? result?.headers?.['x-kin-upstream-sent']
  return raw == null ? '' : String(raw).trim().toLowerCase()
}

/** Same-account retries are only useful for transient failures; auth and quota errors switch seats. */
export function isRetryableSameCodexAccount(
  result,
  { headersSent = false, conversionError = null, signal = null } = {},
) {
  if (!result || result.ok === true || result.committed === true || headersSent || conversionError) return false
  if (upstreamSentOf(result) === 'unknown') return false
  if (signal?.aborted) return false
  const status = Number(result.status) || 0
  const code = String(result.body?.error?.code || result.error_code || '')
  const message = String(result.body?.error?.message || result.error || '')
  if (
    /content_policy|refusal|usage_policy|guard|tool_arguments_mismatch|upstream_protocol_error/i.test(
      `${code} ${message}`,
    )
  )
    return false
  if (result.transportError === true || status === 0) return true
  if (status === 408) return true
  if (status === 500 || status === 502 || status === 503 || status === 504) {
    return (
      code === '' ||
      /server_error|provider_error|upstream_error|overloaded_error|internal_error|server_is_overloaded|transport/i.test(
        code,
      )
    )
  }
  return false
}

function applyCodexRebuildBody(body, sessionId, mode) {
  const out = { ...body }
  if (mode !== 'rebuild') return out
  out.prompt_cache_key = sessionId
  delete out.conversation_id
  delete out.session_id
  return out
}

function ingestCodexHop(projectRoot, vmId, result, now = Date.now(), policy = null, schedulerRuntime = null) {
  const headers = result?.headers || {}
  const extra = extraFromCodexHeaders(headers, now)
  let limitedUntil = null
  let quotaExceeded = false
  const failureDecision = classifyCodexFailure(result)
  const isUsageLimitFailure = failureDecision?.reason === 'usage_limit_reached'
  if (isCodexFailoverError(result) && (Number(result?.status) === 429 || isUsageLimitFailure)) {
    // A usage_limit_reached body carries no rate-limit headers, so the generic
    // 60s fallback would bounce a spent slot back into the eligible pool every
    // minute; quota failures park on the longer bounded window instead.
    const fallbackParkMs = codexFailureParkFallbackMs({ usageLimitReached: isUsageLimitFailure })
    const park = extra ? codexQuotaPark(extra, now) : { limited: true, until: now + fallbackParkMs }
    limitedUntil = park.until || now + fallbackParkMs
    quotaExceeded = isUsageLimitFailure
  }
  if (!extra && !limitedUntil && !codexCreditsFromHeaders(headers, now)) return null
  const updated = persistCodexUsage(projectRoot, vmId, { headers, extra, limitedUntil, quotaExceeded, now, policy })
  if (
    updated &&
    schedulerRuntime?.enqueueCodexVmTelemetry &&
    (limitedUntil || quotaExceeded || updated.temp_unschedulable_until || updated.codex?.extra?.codex_limited_until)
  ) {
    schedulerRuntime.enqueueCodexVmTelemetry(updated, { now })
  }
  return updated
}

function execFor(projectRoot, vm) {
  return {
    vmId: vm.id,
    homeDir: path.join(projectRoot, 'vms', vm.id, 'cli-home'),
    vm,
  }
}

function resolveCodexSlotIdentity(projectRoot, vm, fallbackInstallationId = null) {
  const vmId = String(vm?.id || '').trim()
  const fallbackId = String(fallbackInstallationId || vm?.codex?.installation_id || vm?.device_id || '').trim() || null
  if (projectRoot && vmId) {
    try {
      const profile = readComputerProfile(path.join(projectRoot, 'data', 'computers', vmId))
      if (profile) {
        const derived = deriveCodexIdentityFromComputerProfile(profile, { installationId: fallbackId })
        if (derived) {
          return {
            deviceId: derived.deviceId || fallbackId,
            clientEnvironment: derived.clientEnvironment || null,
            telemetryRuntime: derived.telemetryRuntime || null,
          }
        }
      }
    } catch {}
  }
  const guest = vm?.runtime
  const telemetryRuntime =
    guest?.identity_collected_at && guest.guest_platform && guest.guest_os_version && guest.guest_arch
      ? {
          runtime_os: guest.guest_platform,
          runtime_os_version: guest.guest_os_version,
          runtime_arch: guest.guest_arch,
        }
      : null
  return {
    deviceId: fallbackId,
    clientEnvironment: null,
    telemetryRuntime,
  }
}

function isKernelReauthRequired(result) {
  if (!result || result.ok === true) return false
  if (Number(result.status) !== 401) return false
  if (result.reauthRequired === true) return true
  const code = String(result.body?.error?.code || result.code || '')
    .trim()
    .toLowerCase()
  return code === 'reauth_required'
}

export function isRetryableCodexTransport(result) {
  if (!result || result.ok === true) return false
  if (result.committed === true) return false
  const sent = upstreamSentOf(result)
  if (sent === 'unknown' || sent === '1') return false
  const code = String(result.body?.error?.code || result.error_code || '')
  const msg = String(result.body?.error?.message || result.error || '')
  const status = Number(result.status) || 0
  if (result.transportError === true) return true
  if (status === 0) return true
  if (status === 502 && /upstream_transport|worker_transport|transport/i.test(`${code} ${msg}`)) return true
  return /upstream_transport|worker_transport_error/i.test(code)
}

export function isCodexGrantDead(result) {
  return classifyCodexFailure(result)?.grantDead === true
}

/**
 * A 401 whose body says the access token expired (not revoked). The AT TTL is
 * ~240h and only the quota/search paths rotate on 401, so an inference hit on
 * an expired token used to surface the 401 to the client until a manual probe
 * rotated the RT. The kernel re-reads codex-credentials.json on every hop, so
 * one rotation recovers the in-flight request too.
 */
export function isCodexTokenExpired(result) {
  return classifyCodexFailure(result)?.tokenExpired === true
}

function normalizeServiceTier(raw) {
  if (typeof raw !== 'string') return null
  const tier = raw.trim().toLowerCase()
  return tier && tier.length <= 64 && !/[\x00-\x1f\x7f]/.test(tier) ? tier : null
}

export function serviceTierFromSseLine(line) {
  if (typeof line !== 'string' || !line.startsWith('data:') || !line.includes('service_tier')) return null
  try {
    const ev = JSON.parse(line.slice(5).trim())
    return normalizeServiceTier(ev?.response?.service_tier ?? ev?.service_tier)
  } catch {
    return null
  }
}

export function usageFromSseLine(line) {
  if (typeof line !== 'string' || !line.startsWith('data:') || !line.includes('usage')) return null
  try {
    const ev = JSON.parse(line.slice(5).trim())
    const usage = ev?.response?.usage || ev?.usage
    return usage && typeof usage === 'object' ? usage : null
  } catch {
    return null
  }
}

export function imageGenUsageFromSseLine(line) {
  if (typeof line !== 'string' || !line.startsWith('data:') || !line.includes('tool_usage')) return null
  try {
    const ev = JSON.parse(line.slice(5).trim())
    if (ev?.type !== 'response.completed' && ev?.type !== 'response.incomplete') return null
    const usage = ev.response?.tool_usage?.image_gen
    return usage && typeof usage === 'object' ? usage : null
  } catch {
    return null
  }
}

function disabledImageTool(body, logBag) {
  for (const tool of imageGenerationTools(body)) {
    const model = typeof tool.model === 'string' ? tool.model.trim() : ''
    if (!model) continue
    logBag.image_model = canonicalImageToolModel(model) || model
    if (isImageToolModelEnabled(model) === false) return model
  }
  return null
}

function clientGoneSignal(req, res) {
  const controller = new AbortController()
  const onGone = () => controller.abort()
  req?.once?.('aborted', onGone)
  res?.once?.('close', onGone)
  return {
    signal: controller.signal,
    settle() {
      req?.off?.('aborted', onGone)
      res?.off?.('close', onGone)
    },
  }
}

function isAbortErr(err, signal) {
  return Boolean(signal?.aborted || err?.name === 'AbortError' || err?.code === 'ABORT_ERR')
}

function deterministicUuidFromSeed(seed) {
  const hash = crypto.createHash('sha256').update(String(seed)).digest()
  hash[6] = (hash[6] & 0x0f) | 0x40
  hash[8] = (hash[8] & 0x3f) | 0x80
  const hex = hash.toString('hex')
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20, 32)}`
}

function parseRetryAfterSec(headers) {
  const retryHdr = Number(headers?.['retry-after'] ?? headers?.['Retry-After'])
  return Number.isFinite(retryHdr) && retryHdr > 0 ? Math.max(1, Math.ceil(retryHdr)) : undefined
}

function persistCodexSlotFailure(
  projectRoot,
  vmId,
  result,
  cls,
  rt = null,
  { lifecycleTracker = null, deadSlotReapConfig = null } = {},
) {
  if (!projectRoot || !vmId || !cls) return
  const status = Number(result?.status) || 0
  const desc = result?.body?.error?.message || result?.body?.error?.code || result?.error || null
  if (cls.grantDead) {
    try {
      persistCodexCredentialState(projectRoot, vmId, { error: 'oauth_revoked' })
      markCodexGrantDead(projectRoot, vmId, { description: desc, status }, { lifecycleTracker, deadSlotReapConfig })
      rt?.enqueueTelemetry?.([
        {
          node_key: formatNodeKey('codex_vm', vmId),
          schedulable: false,
          unschedulable_reason: 'oauth_revoked',
        },
      ])
    } catch {}
    return
  }
  if (cls.organizationDisabled) {
    try {
      markUnschedulable(
        projectRoot,
        vmId,
        'organization_disabled',
        {
          message: desc ? String(desc).slice(0, 300) : null,
          upstream: status || null,
        },
        { lifecycleTracker, deadSlotReapConfig, actor: 'system' },
      )
      rt?.enqueueTelemetry?.([
        {
          node_key: formatNodeKey('codex_vm', vmId),
          schedulable: false,
          unschedulable_reason: 'organization_disabled',
        },
      ])
    } catch {}
  }
}

function buildCodexFailureReport(result, opts = {}) {
  const httpStatus = Number(result?.status) || 0
  const code = String(result?.body?.error?.code || result?.error_code || result?.error || '').trim()
  const msg = String(result?.body?.error?.message || result?.error || '').trim()
  const cls = opts.classification ?? classifyCodexFailure(result, opts)
  const signature =
    cls?.reason === CODEX_AUDIO_UNSUPPORTED
      ? CODEX_AUDIO_UNSUPPORTED
      : code === CODEX_AUDIO_UNSUPPORTED
        ? 'invalid_request'
        : code
  const errorClass =
    cls?.errorClass ||
    classifyErrorClass({
      status: httpStatus,
      errorCode: code,
      reason: msg,
      isTransport: Boolean(result?.transportError) || httpStatus === 0,
      isTimeout: httpStatus === 408 || httpStatus === 504 || code === 'upstream_timeout',
    })
  const retryAfterSec = parseRetryAfterSec(result?.headers)
  return {
    http_status: httpStatus,
    error_class: errorClass,
    ...(signature ? { error_signature: signature.slice(0, 128) } : {}),
    ...(msg ? { error_message: msg.slice(0, 300) } : {}),
    ...(retryAfterSec != null ? { retry_after_sec: retryAfterSec } : {}),
  }
}

function isCodexPanelDiagnostics(req, pinVmId = undefined) {
  if (req?.apiKeyKind !== 'master') return false
  const pin = pinVmId === undefined ? pinnedVmIdFromRequest(req) : pinVmId
  return Boolean(pin)
}

function sendCodexError(res, json, status, body, { panelDiagnostics = false, retryAfterSec = null } = {}) {
  const numericStatus = Number(status) || 502
  if (!panelDiagnostics && numericStatus === 503) {
    const mapped429 = rewriteClient503To429({ status: 503, body, retryAfterSec }, { panelDiagnostics })
    if (!res.headersSent) res.setHeader?.('retry-after', String(mapped429.retryAfterSec || 1))
    return json(res, mapped429.status, mapped429.body)
  }
  if (retryAfterSec != null && !res.headersSent) res.setHeader?.('retry-after', String(retryAfterSec))
  return json(res, numericStatus, body)
}

function respondCodexSchedulerError({ res, json, stats, logBag, err, panelDiagnostics = false }) {
  stats.errors++
  if (err instanceof SchedulerUnavailableError || err?.code === 'scheduler_unavailable') {
    logBag.error_code = 'scheduler_unavailable'
    logBag.error_message = err?.message || 'Rust scheduler sidecar is unavailable'
    logBag.error_details = {
      sub_category: 'scheduler_unavailable',
      root_cause: logBag.error_message,
      source: 'local_scheduler',
    }
    logBag.final_state = 'scheduler_unavailable'
    return sendCodexError(
      res,
      json,
      503,
      {
        type: 'error',
        error: {
          type: 'api_error',
          code: 'scheduler_unavailable',
          message: logBag.error_message,
        },
      },
      { panelDiagnostics, retryAfterSec: 1 },
    )
  }
  const formatted = formatSchedulerError(err)
  logBag.error_code = formatted.code
  logBag.error_message = formatted.body?.error?.message || null
  if (formatted.explain) logBag.scheduler_explain = formatted.explain
  logBag.final_state = formatted.status === 422 ? 'poison_abort' : 'failed'
  return sendCodexError(res, json, formatted.status, formatted.body, {
    panelDiagnostics,
    retryAfterSec: formatted.retryAfterSec,
  })
}

function validateCodexPreconditions({
  projectRoot,
  req,
  keyScope,
  ownerScope,
  pinVmId,
  model,
  res,
  json,
  stats,
  logBag,
}) {
  const scope = keyScope || keyScopeFromRequest(req)
  const poolDenial = vmPoolDenial(scope)
  if (poolDenial) {
    stats.errors++
    logBag.error_code = 'vm_pool_unavailable'
    json(res, 403, {
      error: {
        type: 'permission_error',
        code: 'vm_pool_unavailable',
        message: poolDenial.message || '账号池不可用',
      },
    })
    return { ok: false, scope }
  }
  if (scope.group_type === 'anthropic') {
    stats.errors++
    logBag.error_code = 'key_group_mismatch'
    json(res, 403, {
      error: { type: 'permission_error', code: 'key_group_mismatch', message: '此密钥不能调用 openai' },
    })
    return { ok: false, scope }
  }
  const pin = pinVmId === undefined ? pinnedVmIdFromRequest(req) : pinVmId
  if (pin) {
    const vm = getVm(projectRoot, pin)
    if (!vm || !isCodexVm(vm)) {
      stats.errors++
      logBag.error_code = 'platform_mismatch'
      json(res, 400, {
        error: { type: 'invalid_request_error', code: 'platform_mismatch', message: `vm '${pin}' is not a GPT slot` },
      })
      return { ok: false, scope, pin }
    }
    if (!keyAllowsVm(scope, vm)) {
      stats.errors++
      logBag.error_code = 'key_group_mismatch'
      json(res, 403, {
        error: { type: 'permission_error', code: 'key_group_mismatch', message: '此密钥不能调用 openai' },
      })
      return { ok: false, scope, pin }
    }
    if (!codexSlotAllowsModel(vm, model)) {
      stats.errors++
      logBag.error_code = 'model_not_allowed'
      json(res, 400, {
        error: {
          type: 'invalid_request_error',
          code: 'model_not_allowed',
          message: `model '${model || ''}' is not allowed on any GPT slot`,
          param: 'model',
        },
      })
      return { ok: false, scope, pin }
    }
  }
  const owner = ownerScope || ownerScopeFromRequest(req)
  return { ok: true, scope, owner, pin }
}

export function reasoningHistoryFallback(args, result) {
  if (process.env.KIN_CODEX_REASONING_HISTORY_FALLBACK === '0') return null
  const body = args.body
  const error = result?.body?.error || result?.body?.response?.error
  if (result?.ok || result?.committed || result?.transportError || args.signal?.aborted) return null
  if (![500, 502].includes(Number(result?.status)) || error?.code !== 'server_error') return null
  if (body?.model !== 'gpt-6-astra' || body?.reasoning?.context !== 'all_turns' || !Array.isArray(body.input))
    return null
  if (String(args.envelope?.headers?.['x-openai-internal-codex-responses-lite']).toLowerCase() !== 'true') return null
  if (body.previous_response_id || args.envelope?.session?.previous_response_id) return null
  const encrypted = (item) =>
    item?.type === 'reasoning' && typeof item.encrypted_content === 'string' && item.encrypted_content.length > 0
  const history = body.input.filter(encrypted)
  const originalBytes = Buffer.byteLength(JSON.stringify(history.map((item) => item.encrypted_content)))
  if (originalBytes <= 128 * 1024) return null
  let retainedBytes = 2
  const keep = new Set()
  for (let i = body.input.length - 1; i >= 0; i--) {
    const item = body.input[i]
    if (!encrypted(item)) continue
    const bytes = Buffer.byteLength(JSON.stringify(item.encrypted_content)) + (keep.size ? 1 : 0)
    if (retainedBytes + bytes > 120 * 1024) break
    retainedBytes += bytes
    keep.add(i)
  }
  if (!keep.size || keep.size === history.length) return null
  const nextBody = { ...body, input: body.input.filter((item, i) => !encrypted(item) || keep.has(i)) }
  return {
    args: { ...args, body: nextBody, envelope: { ...args.envelope, body: nextBody } },
    info: {
      original_array_bytes: originalBytes,
      retained_array_bytes: retainedBytes,
      original_items: history.length,
      retained_items: keep.size,
      omitted_items: history.length - keep.size,
    },
  }
}

export async function runCodexKernelHop({ hop, args = {}, onEvent, onReasoningFallback, onAttempt } = {}) {
  let emitted = false
  const wrapped = async (line) => {
    emitted = true
    if (onEvent) await onEvent(line)
  }
  const invoke = async (hopArgs) => {
    const startedAt = Date.now()
    const res = await hop({ ...hopArgs, onEvent: wrapped })
    if (onAttempt) onAttempt(res, startedAt)
    return res
  }
  let result = await invoke(args)
  if (!result?.ok && !emitted && isRetryableCodexTransport(result)) {
    result = { ...(await invoke(args)), transport_retried: true }
  }
  const fallback = !emitted && !result?.transport_retried ? reasoningHistoryFallback(args, result) : null
  if (fallback) {
    if (onReasoningFallback)
      await onReasoningFallback({ originalResult: result, body: fallback.args.body, ...fallback.info })
    if (args.signal?.aborted) return result
    result = {
      ...(await invoke(fallback.args)),
      reasoning_history_retried: true,
      reasoning_history_fallback: fallback.info,
    }
  }
  return result
}

function resolveCodexAccountIdentity(projectRoot, vm, slotRegistry = null) {
  if (!vm?.id) return { accountId: null, usageAccountId: null, email: null, chatgptAccountId: null, slotCode: null }
  const rtRow = getActiveCodexRuntimeStore()?.get?.(vm.id) || null
  const cred = searchCredentials(projectRoot, vm)
  const workspaceId =
    [rtRow?.chatgpt_account_id, vm.codex?.chatgpt_account_id, cred?.accountId]
      .map((id) => String(id ?? '').trim())
      .find(Boolean) || null
  const chatgptAccountId = workspaceId || String(vm.org_uuid || '').trim() || null
  let slotIdent = null
  if (slotRegistry) {
    try {
      slotIdent = slotRegistry.resolveSlotIdentity?.(vm.id) || slotRegistry.getBySlotId?.(vm.id) || null
    } catch {}
  }
  const email =
    String(rtRow?.email || vm.codex?.email || vm.email || cred?.first?.email || slotIdent?.email || '').trim() || null
  const usageAccountId =
    openaiUsageAccountId(chatgptAccountId) ||
    deriveCredentialKey({
      provider: 'openai',
      chatgptAccountId,
      email,
      secretMaterial: cred?.access || cred?.refresh || null,
      authMethod: 'oauth',
    }) ||
    null
  const accountId = email || chatgptAccountId || vm.id
  return {
    accountId,
    workspaceId,
    usageAccountId,
    email,
    chatgptAccountId,
    slotCode: slotIdent?.slot_code || null,
  }
}

function emitCodexLivePhase({ requestLog, requestId, patch }) {
  if (!requestId || !patch) return
  if (requestLog && typeof requestLog.updatePhase === 'function') {
    try {
      requestLog.updatePhase(requestId, patch)
      return
    } catch {}
  }
  try {
    const liveLogs = getCacheRuntime()?.liveLogs
    if (liveLogs && typeof liveLogs.updatePhase === 'function') {
      liveLogs.updatePhase(requestId, patch)
    }
  } catch {}
}

function recordCodexAttemptError(lifecycleTracker, vmId, statusCode = 0) {
  if (!lifecycleTracker || typeof lifecycleTracker.recordAttemptError !== 'function' || !vmId) return
  try {
    lifecycleTracker.recordAttemptError({
      slotId: vmId,
      provider: 'openai',
      statusCode: Number(statusCode) || 0,
    })
  } catch {}
}

export async function handleCodexProtocol({
  req,
  res,
  protocol,
  ctx,
  inbound,
  logBag,
  stats,
  json,
  writeSSEHeaders,
  routing = {},
  projectRoot,
  ops = {},
  stickyRouter = null,
  body = null,
  captureOutbound = false,
  requestStartedAt = Date.now(),
  preDispatchDecision = null,
  settings = null,
  refusalGuards = null,
  refusalDevices = null,
  refusalSessions = null,
  keyScope = null,
  afterHop = null,
  recordFinal400 = null,
  ownerScope = null,
  pinVmId = undefined,
  poolAccess = null,
  originPoolId = null,
  jevDowngradePoolId = null,
  inboundIdentity = null,
  isAdminDiagnostic = undefined,
  allowQueue = undefined,
  schedulerRuntime = null,
  cfg = null,
  requestLog = null,
  lifecycleTracker = null,
  slotRegistry = null,
  attemptsRepo = null,
  deps = null,
}) {
  const effectiveLifecycleTracker = lifecycleTracker || deps?.lifecycleTracker || null
  const effectiveSlotRegistry = slotRegistry || deps?.slotRegistry || null
  const effectiveRequestLog = requestLog || deps?.requestLog || null
  const codex = normalizeCodexRouting(routing.codex)
  const allowed = isCodexProtocolAllowed(protocol, { codex })
  if (!allowed.ok) {
    stats.errors++
    logBag.via = 'codex-kernel'
    logBag.error_code = allowed.code
    return json(res, 400, {
      error: {
        type: 'invalid_request_error',
        code: allowed.code,
        message: `protocol '${protocol}' is not allowed on the Codex hop`,
      },
    })
  }
  const restriction = restrictCodexClient(req.headers, ctx.body || inbound, { codex }, protocol)
  if (!restriction.ok) {
    stats.errors++
    logBag.via = 'codex-kernel'
    logBag.error_code = restriction.code
    return json(res, 403, {
      error: { type: 'permission_error', code: restriction.code, message: restriction.message },
    })
  }
  if (protocol === 'openai.responses') {
    const replay = codexViewOfResponsesHistory(ctx.body)
    if (replay !== ctx.body) ctx = { ...ctx, body: replay }
  }
  const converted = toCodexResponses(protocol, ctx.body, codex.convert)
  if (!converted.ok) {
    stats.errors++
    logBag.via = 'codex-kernel'
    applyOpenaiWashLog(logBag, {
      inboundPath: ctx.path,
      inboundProtocol: protocol,
      converted: false,
    })
    logBag.error_code = converted.code
    return json(res, 400, {
      error: {
        type: 'invalid_request_error',
        code: converted.code,
        message: converted.message || 'request could not be converted to Codex Responses',
      },
    })
  }
  applyOpenaiWashLog(logBag, {
    inboundPath: ctx.path,
    inboundProtocol: protocol,
    converted: converted.converted,
    outboundBody: converted.body,
  })
  const disabledImage = disabledImageTool(converted.body, logBag)
  if (disabledImage) {
    stats.errors++
    logBag.via = 'codex-kernel'
    logBag.error_code = 'model_disabled'
    return json(res, 400, {
      error: {
        type: 'invalid_request_error',
        code: 'model_disabled',
        message: `image_generation model '${disabledImage}' is disabled by gateway GPT model policy`,
      },
    })
  }

  // Enforce pre-dispatch JEV BEFORE Rust `acquireNode` so blocked requests reserve zero slots.
  if (!isTrustedGateDecision(preDispatchDecision || req?._preDispatchDecision) && settings) {
    const riskState = await resolveRiskReposAsync({ settings, refusalGuards, refusalDevices, refusalSessions })
    const candidateAccounts = projectCandidateAccounts({
      projectRoot,
      keyScope,
      ownerScope,
      platform: 'openai',
    })
    const decision = await runUnifiedPreDispatch({
      req,
      inbound: inbound || body,
      body: body || converted.body || inbound,
      headers: req.headers,
      distillRules: cfg?.distill,
      policy: riskState.policy,
      settings,
      repo: riskState.repo,
      devices: riskState.devices,
      sessions: riskState.sessions,
      requestId: res?._kinRequestId || '',
      candidateAccounts,
      poolJevProfile: req?.poolJevProfile || keyScope?.jev_profile || null,
      channel: 'openai',
      backend: 'oauth',
      openaiPlatform: true,
    })
    if (decision.action === 'block') {
      stats.errors++
      logBag.via = decision.via
      logBag.attempt_count = 0
      logBag.final_state = decision.final_state
      logBag.error_code = decision.error_code
      logBag.error_message = decision.message
      if (decision.error_details) {
        logBag.error_details = { ...(logBag.error_details || {}), ...decision.error_details }
      }
      logBag.intercept = decision.intercept || null
      logBag.jev_state = decision.jev_state || null
      if (decision.retry_after_sec) res.setHeader?.('retry-after', String(decision.retry_after_sec))
      const clientErr = clientBlockErrorOf(decision)
      return json(res, clientErr.status, clientErr.body)
    }
    if (decision.intercept && !logBag.intercept) logBag.intercept = decision.intercept
    if (decision.action === 'downgrade' && decision.route) {
      logBag.risk_route = decision.route
    }
    if (decision.action === 'downgrade' && decision.jev_downgrade_pool_id) {
      logBag.jev_downgrade_pool_id = decision.jev_downgrade_pool_id
    }
    if (decision.jev_passed) {
      logBag._jevPassed = true
      if (decision.jev_state) logBag._jevPassState = decision.jev_state
      if (decision.scores) logBag._jevPassScores = decision.scores
    }
  }

  const preCheck = validateCodexPreconditions({
    projectRoot,
    req,
    keyScope,
    ownerScope,
    pinVmId,
    model: converted.body?.model,
    res,
    json,
    stats,
    logBag,
  })
  if (!preCheck.ok) return

  const rt = schedulerRuntime || req?._schedulerRuntime || null
  const panelDiagnostics = isCodexPanelDiagnostics(req, pinVmId)
  if (!rt) {
    return respondCodexSchedulerError({
      res,
      json,
      stats,
      logBag,
      panelDiagnostics,
      err: new SchedulerUnavailableError('Rust scheduler runtime is unavailable for Codex dispatch', {
        reason: 'runtime_missing',
      }),
    })
  }

  const stream =
    protocol === 'google.gemini'
      ? String(ctx?.path || '').includes(':streamGenerateContent')
      : isClientStream(inbound || ctx.body, req.headers) && ctx.body?.stream !== false
  const inboundSession = sessionFrom(req, converted.body)
  const sessionMode = outboundSessionMode(routing)
  const wsChainSessionId = String(req?._responsesWsChainSessionId || '').trim()
  const isResponsesWs = Boolean(req?._responsesWsReplay && typeof req._responsesWsReplay === 'object')
  const callerSession =
    extractCallerSession({
      inbound: inbound || body || ctx?.body || converted.body,
      body: body || ctx?.body || converted.body,
      headers: req.headers,
    }) || wsChainSessionId
  if (!logBag.session_id) logBag.session_id = sessionIdForLog(callerSession)
  const firstUserIdentity = firstUserIdentityFromCodex(converted.body)
  const hop = ops.streamCodexKernel || streamCodexKernel
  const writeCfg = ops.writeCodexKernelConfig || writeCodexKernelConfig
  const ensure = ops.ensureCodexKernel || ensureCodexKernel
  const anthropicSse = protocol === 'anthropic.messages' ? createAnthropicSseState() : null
  const chatSse =
    protocol === 'openai.chat' || protocol === 'openai.completions'
      ? { id: 'codex', seq: 0, tools: new Map(), sawTool: false }
      : null

  const effectivePoolAccess = poolAccess || req?._poolAccess || null
  const effectiveIdentity =
    inboundIdentity ||
    ctx?.inboundIdentity ||
    resolveSchedulerIdentity({
      inbound: inbound || body || ctx?.body || converted.body,
      body: body || ctx?.body || converted.body,
      headers: req.headers,
      poolId: originPoolId || effectivePoolAccess?.effectivePool?.id || '',
      apiKeyId: req.apiKeyRecord?.id || '',
      wsChainSessionId,
      isResponsesWs,
      requestedModel: converted.body?.model || body?.model || '',
    })
  const resolvedAcquireSessionId =
    (effectiveIdentity?.generated ? callerSession || effectiveIdentity.sessionId : effectiveIdentity?.sessionId) ||
    callerSession ||
    crypto.randomUUID()
  const resolvedOriginPoolId =
    originPoolId ||
    effectivePoolAccess?.originPool?.id ||
    effectivePoolAccess?.effectivePool?.id ||
    preCheck.scope?.vm_pool_id ||
    VIRTUAL_POOL_IDS.codex
  const isManagedPool = Boolean(effectivePoolAccess && effectivePoolAccess.legacy === false)
  const resolvedAllowedNodeKeys =
    !isManagedPool && Array.isArray(preCheck.scope?.allowed_vms) && preCheck.scope.allowed_vms.length > 0
      ? preCheck.scope.allowed_vms.map((id) => formatNodeKey('codex_vm', id))
      : undefined
  const resolvedSessionIdSource =
    effectiveIdentity?.generated && callerSession ? 'explicit' : effectiveIdentity?.sessionSource || null
  const isDerivedCodexSession =
    resolvedSessionIdSource === 'derived_first_turn' ||
    resolvedSessionIdSource === 'derived_multi_turn' ||
    resolvedSessionIdSource === 'derived_digest'
  const rawPreviousId = inboundSession.previous_response_id || body?.previous_response_id
  const previousId = rawPreviousId || req?._responsesWsReplay?.previous_response_id
  const hasPreviousResponseId = Boolean(previousId)
  const keyScopeId = JSON.stringify([req.apiKeyKind, req.apiKeyRecord?.id])
  const responseOwner = previousId && (await lookupResponseOwner(projectRoot, previousId))
  const ownerNode = responseOwner && formatNodeKey('codex_vm', responseOwner.vmId)
  const rejectContinuation = () => {
    stats.errors++
    logBag.error_code = hasPreviousResponseId ? 'previous_response_not_found' : 'state_reference_invalid'
    logBag.final_state = 'failed'
    return json(res, 400, {
      error: {
        type: 'invalid_request_error',
        code: logBag.error_code,
        message: 'Cannot resume the conversation on this slot.',
      },
    })
  }
  // Only an explicitly single-slot route can pass an unknown raw ID upstream.
  // Session affinity can still point to A after a turn borrowed B.
  const singleSlot = preCheck.pin
    ? formatNodeKey('codex_vm', preCheck.pin)
    : resolvedAllowedNodeKeys?.length === 1 && resolvedAllowedNodeKeys[0]
  if (
    (hasPreviousResponseId && !responseOwner && !(rawPreviousId && singleSlot)) ||
    (responseOwner &&
      (responseOwner.keyScopeId !== keyScopeId || (preCheck.pin && preCheck.pin !== responseOwner.vmId))) ||
    (ownerNode && resolvedAllowedNodeKeys && !resolvedAllowedNodeKeys.includes(ownerNode))
  ) {
    return rejectContinuation()
  }
  const gateDerivedCodexSessions = codex?.gate_derived_sessions === true
  const input = Array.isArray(converted.body?.input) ? converted.body.input : []
  const isAudio = (part) => part?.type === 'input_audio' || part?.type === 'audio_url'
  const currentAudio = input.some(
    (item) =>
      isAudio(item) ||
      ((!item?.type || item.type === 'message') && Array.isArray(item?.content) && item.content.some(isAudio)),
  )
  const inputAudio = currentAudio || responseOwner?.inputAudio === true
  const boundFile = (part) =>
    part?.file_id ||
    part?.input_audio?.file_id ||
    part?.file?.file_id ||
    [part?.audio_url, part?.image_url, part?.file_url].some(
      (url) => typeof url === 'string' && url.startsWith('sediment://'),
    )
  const boundAudio =
    currentAudio &&
    (hasPreviousResponseId ||
      Boolean(effectiveIdentity?.parentSessionId) ||
      input.some(
        (item) =>
          (typeof item?.type === 'string' && item.type.endsWith('_call_output')) ||
          boundFile(item) ||
          (Array.isArray(item?.content) && item.content.some(boundFile)),
      ))
  const baseAcquireParams = {
    requestId: crypto.randomUUID(),
    originPoolId: resolvedOriginPoolId,
    jevDowngradePoolId: jevDowngradePoolId || logBag.jev_downgrade_pool_id || null,
    apiKeyRecord: req.apiKeyRecord || null,
    apiKeyKind: req.apiKeyKind || null,
    poolAccess: effectivePoolAccess,
    ownerScope: preCheck.owner,
    allowedNodeKeys: ownerNode ? [ownerNode] : resolvedAllowedNodeKeys,
    codexResponseNode: ownerNode,
    nodeTypes: ['codex_vm'],
    model: String(converted.body?.model || ''),
    inputAudio,
    isToolContinuation: boundAudio || hasPreviousResponseId,
    modelFamily: 'openai',
    protocol: protocol || 'openai.responses',
    machineId: effectiveIdentity?.machineId || null,
    sessionId: resolvedAcquireSessionId,
    legacySessionId: !callerSession && effectiveIdentity?.legacySessionId ? effectiveIdentity.legacySessionId : null,
    sessionIdSource: resolvedSessionIdSource,
    parentSessionId: effectiveIdentity?.parentSessionId || null,
    isEphemeralProbe: isResponsesWs ? false : Boolean(effectiveIdentity?.isEphemeralProbe),
    // Previous-response continuations must retain FIFO ordering on every attempt.
    // Derived stateless sessions skip FIFO queuing by default (preserving L1 stickiness)
    // unless `routing.codex.gate_derived_sessions` is explicitly enabled.
    ...((codex.skip_session_gate || (isDerivedCodexSession && !gateDerivedCodexSessions)) && !hasPreviousResponseId
      ? { skipSessionGate: true }
      : {}),
    noQueue: allowQueue === false || !queueAllowedByHeaders(req.headers),
    isAdminDiagnostic: isAdminDiagnostic !== undefined ? Boolean(isAdminDiagnostic) : Boolean(preCheck.pin),
    pinNodeKey: preCheck.pin ? formatNodeKey('codex_vm', preCheck.pin) : null,
  }

  logBag.scheduler_session_id = baseAcquireParams.sessionId

  const excludedNodeKeys = new Set()
  const modelGatedNodeKeys = new Set()
  const gone = clientGoneSignal(req, res)
  const codexTimingAttempts = []
  const failoverBudget = codexFailoverBudget(routing)
  const sameRetryDelay = Number(routing?.failover?.same_account_retry_delay_ms)
  const sameRetryDelayMs =
    Number.isFinite(sameRetryDelay) && sameRetryDelay >= 0 ? Math.min(10_000, sameRetryDelay) : 100
  logBag.via = 'codex-kernel'
  logBag.attempt_count = 0

  let activeLeaseId = null
  let activeVmId = null
  let activeStoodIn = false
  let activeResetGeneration = 0
  let activeSlotSwitched = false
  let activeCommitted = false
  let commitPromise = null
  let releaseLocalInFlight = null
  let last = null
  let hops = 0
  let attempts = 0
  let switches = 0
  let counted = false
  let compatibleTools = null
  let lastAudioRejection = false

  const releaseLocalInFlightNow = () => {
    const fn = releaseLocalInFlight
    releaseLocalInFlight = null
    fn?.()
  }

  const releaseActiveLeaseNow = async (payload) => {
    releaseLocalInFlightNow()
    const lid = activeLeaseId
    activeLeaseId = null
    if (!lid) return
    try {
      await rt.releaseLease(lid, payload)
    } catch {}
  }

  const markCommitted = () => {
    activeCommitted = true
    if (activeLeaseId && !commitPromise) {
      const lid = activeLeaseId
      commitPromise = rt.commitLease(lid).catch(() => {})
    }
  }

  try {
    let acquired
    try {
      acquired = await rt.acquireNode(
        { ...baseAcquireParams, attemptNo: 1, excludeNodes: [...excludedNodeKeys] },
        { signal: gone.signal },
      )
    } catch (err) {
      if (isAbortErr(err, gone.signal)) {
        logBag.final_state = 'cancelled'
        return
      }
      if (
        inputAudio &&
        !err.explain?.order?.length &&
        err.explain?.excluded?.some((e) => e.detail === CODEX_AUDIO_UNSUPPORTED)
      ) {
        stats.errors++
        logBag.error_code = CODEX_AUDIO_UNSUPPORTED
        logBag.final_state = 'failed'
        return json(res, 400, {
          error: {
            type: 'invalid_request_error',
            code: 'invalid_value',
            param: 'input',
            message: 'No available slot supports audio input for this model.',
          },
        })
      }
      return respondCodexSchedulerError({ res, json, stats, logBag, err })
    }

    activeLeaseId = acquired.lease_id
    activeVmId = String(acquired.selected_node?.node_id || '')
    activeStoodIn = acquired.stood_in === true
    activeResetGeneration = Number(acquired.reset_generation) || 0
    const priorNodeKey = String(acquired.prior_node_key || acquired.parent_node_key || '').trim()
    const selectedNodeKey = activeVmId ? formatNodeKey('codex_vm', activeVmId) : ''
    activeSlotSwitched = Boolean(
      activeStoodIn ||
        acquired.sticky_rebound === true ||
        (priorNodeKey && selectedNodeKey && priorNodeKey !== selectedNodeKey),
    )
    const unsafeRawId =
      rawPreviousId &&
      !responseOwner &&
      (singleSlot !== selectedNodeKey ||
        activeSlotSwitched ||
        activeResetGeneration > 0 ||
        acquired.sticky_generation > 1)
    if (
      (ownerNode && selectedNodeKey !== ownerNode) ||
      unsafeRawId ||
      (!ownerNode && boundAudio && activeSlotSwitched)
    ) {
      await releaseActiveLeaseNow({ outcome: 'aborted' })
      return rejectContinuation()
    }
    if (acquired.resolved_pool_id) logBag.resolved_pool_id = acquired.resolved_pool_id

    const switchCodexNode = async (failureReport) => {
      const failedVmId = activeVmId
      releaseLocalInFlightNow()
      if (gone.signal.aborted) {
        await releaseActiveLeaseNow({ outcome: 'aborted' })
        return { ok: false, aborted: true }
      }
      const failedNodeKey = formatNodeKey('codex_vm', failedVmId)
      excludedNodeKeys.add(failedNodeKey)
      if (failureReport.error_signature === CODEX_AUDIO_UNSUPPORTED) modelGatedNodeKeys.add(failedNodeKey)
      switches += 1
      if (
        switches > failoverBudget.maxSwitches ||
        attempts >= failoverBudget.maxAttempts ||
        preCheck.pin ||
        boundAudio ||
        hasPreviousResponseId
      ) {
        await releaseActiveLeaseNow({
          outcome: failureReport.error_class === 'timeout' ? 'timeout' : 'error',
          http_status: failureReport.http_status || undefined,
          error_class: failureReport.error_class,
          error_signature: failureReport.error_signature,
          error_message: failureReport.error_message,
          retry_after_sec: failureReport.retry_after_sec,
        })
        return { ok: false, exhausted: true }
      }
      const prevLeaseId = activeLeaseId
      try {
        const switched = await rt.switchNode(
          {
            release_lease_id: prevLeaseId,
            failure: failureReport,
            next_attempt: {
              ...baseAcquireParams,
              attemptNo: attempts + 1,
              excludeNodes: [...excludedNodeKeys],
              modelGatedNodeKeys: [...modelGatedNodeKeys],
            },
          },
          { signal: gone.signal },
        )
        if (failureReport.error_signature !== CODEX_AUDIO_UNSUPPORTED) {
          recordCodexAttemptError(effectiveLifecycleTracker, failedVmId, failureReport?.http_status || 0)
        }
        activeLeaseId = switched.lease_id
        if (gone.signal.aborted) {
          await releaseActiveLeaseNow({ outcome: 'aborted' })
          return { ok: false, aborted: true }
        }
        activeVmId = String(switched.selected_node?.node_id || '')
        activeStoodIn = switched.stood_in === true
        activeResetGeneration = Number(switched.reset_generation) || activeResetGeneration
        activeSlotSwitched = true
        activeCommitted = false
        commitPromise = null
        if (switched.resolved_pool_id) logBag.resolved_pool_id = switched.resolved_pool_id
        return { ok: true }
      } catch (switchErr) {
        if (isAbortErr(switchErr, gone.signal)) {
          // The scheduler may have consumed the old lease; release by ID is idempotent.
          await releaseActiveLeaseNow({ outcome: 'aborted' })
          return { ok: false, aborted: true }
        }
        activeLeaseId = null
        if (
          switchErr instanceof SchedulerUnavailableError ||
          switchErr?.code === 'scheduler_unavailable' ||
          (switchErr instanceof SchedulerApiError && (switchErr.code === 'poison_abort' || switchErr.status === 422))
        ) {
          return { ok: false, fatalErr: switchErr }
        }
        return { ok: false, exhausted: true, switchErr }
      }
    }

    for (;;) {
      releaseLocalInFlightNow()
      const vm = getVm(projectRoot, activeVmId)
      if (!vm || !isCodexVm(vm)) {
        const sw = await switchCodexNode({
          http_status: 503,
          error_class: 'server5xx',
          error_signature: 'codex_vm_missing',
        })
        if (sw.ok) continue
        if (sw.aborted) {
          logBag.final_state = 'cancelled'
          return
        }
        if (sw.fatalErr) return respondCodexSchedulerError({ res, json, stats, logBag, err: sw.fatalErr })
        break
      }
      attempts += 1
      if (attempts > failoverBudget.maxAttempts) {
        await releaseActiveLeaseNow({ outcome: 'error' })
        break
      }
      if (!counted) {
        counted = true
        stats.requests++
        stats.by_route[protocol] = (stats.by_route[protocol] || 0) + 1
      }

      releaseLocalInFlight = beginCodexHopObservability(vm.id, { trackKernelInFlight: true })
      const localExit = isLocalEgressProxy(vm.proxy)
      const slotProxyUrl = localExit && !vmNodeId(vm) ? '' : hostProxyUrlForVm(vm)
      const baseSlotIdentity = resolveCodexSlotIdentity(projectRoot, vm)
      const written = writeCfg(projectRoot, vm, {
        proxyUrl: slotProxyUrl,
        proxyRequired: true,
        routing,
        codexIdentity: baseSlotIdentity,
      })
      const slotIdentity = resolveCodexSlotIdentity(
        projectRoot,
        vm,
        written?.installationId || baseSlotIdentity.deviceId,
      )
      const ready = await ensure(execFor(projectRoot, vm), {
        requestLease: releaseLocalInFlight.kernelLease,
        projectRoot,
        routing,
        proxyUrl: slotProxyUrl,
        proxyRequired: true,
        codexIdentity: slotIdentity,
      })
      if (!ready?.ok) {
        last = {
          ok: false,
          status: 503,
          committed: false,
          body: {
            error: {
              type: 'api_error',
              code: 'codex_kernel_unavailable',
              message: `Codex kernel 未就绪（${ready?.reason || 'not_ready'}）。GPT 槽走独立 kernel，不是 wrap cli-hop。`,
            },
          },
        }
        if (!res.headersSent) {
          const sw = await switchCodexNode({
            http_status: 503,
            error_class: 'server5xx',
            error_signature: 'codex_kernel_unavailable',
            error_message: last.body.error.message,
          })
          if (sw.ok) continue
          if (sw.aborted) {
            logBag.final_state = 'cancelled'
            return
          }
          if (sw.fatalErr)
            return respondCodexSchedulerError({ res, json, stats, logBag, panelDiagnostics, err: sw.fatalErr })
          break
        }
        await releaseActiveLeaseNow({ outcome: 'error', http_status: 503, error_class: 'server5xx' })
        stats.errors++
        logBag.error_code = 'codex_kernel_unavailable'
        logBag.error_message = last.body.error.message
        logBag.error_details = {
          sub_category: 'codex_kernel_unavailable',
          root_cause: last.body.error.message,
          source: 'codex_kernel',
        }
        return sendCodexError(res, json, 503, last.body, { panelDiagnostics })
      }

      hops += 1
      const codexIdent = resolveCodexAccountIdentity(projectRoot, vm, effectiveSlotRegistry)
      // A log label (email or VM ID) cannot establish workspace ownership.
      const principal = codexIdent.workspaceId
        ? crypto.createHash('sha256').update(`workspace:${codexIdent.workspaceId}`).digest('hex')
        : null
      const latestOwner = previousId && codexResponseOwners.get(responseOwnerKey(projectRoot, previousId)).value
      const owner = latestOwner || responseOwner
      if (
        owner &&
        (!principal ||
          owner.keyScopeId !== keyScopeId ||
          owner.vmId !== vm.id ||
          owner.principal !== principal ||
          (owner.inputAudio && !inputAudio))
      ) {
        await releaseActiveLeaseNow({ outcome: 'aborted' })
        return rejectContinuation()
      }
      const rememberOwner = async (id) => {
        if (protocol === 'openai.responses' && typeof id === 'string' && id.length > 0 && id.length <= 256) {
          const key = responseOwnerKey(projectRoot, id)
          const metadata = { vmId: vm.id, keyScopeId, principal, inputAudio }
          codexResponseOwners.set(key, metadata, responseOwnerTtlMs)
          const cache = getCacheRuntime()?.stateClient
          if (cache?.hasRedis) await cache.set(key, metadata, { ttlMs: responseOwnerTtlMs })
        }
      }
      logBag.vm_id = vm.id
      logBag.account_id = codexIdent.accountId
      logBag.final_account_id = codexIdent.accountId
      logBag.attempt_count += 1
      logBag.usage_account_id = codexIdent.usageAccountId
      if (codexIdent.email) logBag.email = codexIdent.email
      const liveRequestId = res?._kinRequestId || req?._kinRequestId || null
      const chunks = []
      const nameSseEvent = createResponsesSseEventNamer()
      let responseServiceTier = null
      let streamedUsage = null
      let streamedImageUsage = null
      let conversionError = null
      const attemptStartedAt = Date.now()
      const codexBaseEpoch = `${activeStoodIn ? 'standin' : 'vm'}:${vm.id}`
      const sessionOptions = {
        vmId: vm.id,
        accountId: vm.id,
        firstUserIdentity,
        clientIp: clientIp(req),
        userAgent: req.headers?.['user-agent'] || '',
        slotSwitched: activeSlotSwitched,
        sessionPurified: activeSlotSwitched || activeResetGeneration > 0,
        epoch: activeResetGeneration > 0 ? `${codexBaseEpoch}:rg${activeResetGeneration}` : codexBaseEpoch,
      }
      const outboundSessionId =
        sessionMode === 'passthrough' && !activeSlotSwitched && activeResetGeneration === 0
          ? inboundSession.session_id ||
            resolveOutboundSessionId(callerSession, { ...sessionOptions, mode: 'passthrough', officialClient: true })
          : resolveOutboundSessionId(callerSession, {
              ...sessionOptions,
              mode: sessionMode,
              ...(sessionMode === 'passthrough' ? { officialClient: true } : {}),
            })
      const session = {
        session_id: outboundSessionId,
        previous_response_id: rawPreviousId || null,
      }
      logBag.outbound_session_id = sessionIdForLog(outboundSessionId)
      emitCodexLivePhase({
        requestLog: effectiveRequestLog,
        requestId: liveRequestId,
        patch: {
          phase: attempts > 1 ? 'retrying' : 'upstream',
          attempt_count: logBag.attempt_count,
          vm_id: vm.id,
          account_id: codexIdent.accountId,
          session_id: logBag.session_id,
          outbound_session_id: logBag.outbound_session_id,
          ...(codexIdent.slotCode ? { active_provider: codexIdent.slotCode } : {}),
        },
      })
      // OpenAI / Codex nodes strictly enforce passthrough (zero Anthropic prompt injection).
      let outboundBody = applyCodexRebuildBody(
        { ...converted.body, ...(compatibleTools && { tools: compatibleTools }), stream: true },
        outboundSessionId,
        sessionMode,
      )
      const outboundEffort = reasoningEffortOf(outboundBody)
      if (outboundEffort) {
        logBag.actual_reasoning_effort = outboundEffort
      } else if (logBag.reasoning_effort === 'none') {
        logBag.actual_reasoning_effort = 'none'
      }
      const outboundHeaders = codexKernelHeaders(req.headers, outboundBody, session)
      if (captureOutbound) logBag.outbound_body = outboundBody
      logBag.outbound_headers = redactHeaders(outboundHeaders)
      let hopEmitted = false
      let streamingPhaseEmitted = false
      let clientFirstWriteMs = null
      const isSharedMode = ready?.mode === 'shared' && Boolean(ready?.socketPath) && Number(ready?.envGeneration) >= 1
      const effectiveSlotIdentity = {
        deviceId: ready?.deviceId || slotIdentity.deviceId || written?.installationId || null,
        clientEnvironment: ready?.clientEnvironment ?? slotIdentity.clientEnvironment ?? null,
        telemetryRuntime: ready?.telemetryRuntime ?? slotIdentity.telemetryRuntime ?? null,
      }
      const hopExec = {
        ...execFor(projectRoot, vm),
        ...(ready?.health ? { workerStatus: ready.health } : {}),
        _codexInFlightTracked: true,
        ...(isSharedMode
          ? {
              mode: 'shared',
              codexShared: {
                socketPath: ready.socketPath,
                tokenPath: ready.tokenPath,
                token: ready.token,
                accountRef: ready.accountRef || vm.id,
                envGeneration: Number(ready.envGeneration),
                codexIdentity: effectiveSlotIdentity,
              },
            }
          : {}),
      }
      const upsertShared = ops.upsertSharedCodexAccount || upsertSharedCodexAccount
      const onGenerationMismatch = isSharedMode
        ? async () => {
            const synced = await upsertShared(vm, {
              projectRoot,
              routing,
              proxyUrl: slotProxyUrl,
              proxyRequired: true,
              codexIdentity: effectiveSlotIdentity,
              force: true,
            })
            if (!synced?.ok || !(Number(synced.envGeneration) >= 1)) return null
            if (hopExec.codexShared) {
              hopExec.codexShared.envGeneration = Number(synced.envGeneration)
            }
            return {
              ref: synced.ref || vm.id,
              envGeneration: Number(synced.envGeneration),
              ...(synced.deviceId ? { installationId: synced.deviceId } : {}),
              ...(synced.telemetryRuntime !== undefined ? { telemetryRuntime: synced.telemetryRuntime } : {}),
            }
          }
        : undefined
      // WS already expanded the connection history. Only pass an upstream replay hint to its owner.
      const wsReplay = isResponsesWs && responseOwner ? req._responsesWsReplay : undefined
      const recordTimingAttempt = (attemptResult, startedAt) => {
        if (routing.notify?.enabled === true && routing.notify.events?.account_upstream_error_burst === true) {
          recordCodexOverloadAttempt(attemptsRepo, attemptResult, {
            requestId: liveRequestId,
            attemptNo: codexTimingAttempts.length + 1,
            startedAt,
            ownerId: vm.owner_user_id || preCheck.owner?.userId,
            usageAccountId: codexIdent.usageAccountId,
            slotId: vm.id,
            slotLabel: vm.name || codexIdent.slotCode,
            model: outboundBody.model,
          })
        }
        const firstTextMs = Number.isFinite(attemptResult?.firstTokenAt)
          ? Math.max(0, attemptResult.firstTokenAt - requestStartedAt)
          : (attemptResult?.ttftMs ?? null)
        const firstByteMs = Number.isFinite(attemptResult?.firstByteAt)
          ? Math.max(0, attemptResult.firstByteAt - requestStartedAt)
          : (attemptResult?.firstByteMs ?? null)
        codexTimingAttempts.push({
          kernel_request_id: attemptResult?.hopRequestId || null,
          vm_id: vm.id,
          status: attemptResult?.status ?? null,
          upstream_sent: upstreamSentOf(attemptResult) || null,
          upstream: attemptResult?.turnTiming || null,
          ...(attemptResult?.udsPacked ? { uds_packed: attemptResult.udsPacked } : {}),
          ...(attemptResult?.upstreamError ? { upstream_error: attemptResult.upstreamError } : {}),
          node: {
            first_byte_ms: firstByteMs,
            first_text_ms: firstTextMs,
            first_generated_event_type: attemptResult?.nodeTiming?.firstGeneratedEventType || null,
            first_release_type: attemptResult?.nodeTiming?.firstReleaseType || null,
            client_first_write_ms: clientFirstWriteMs,
            client_first_write_source_type: attemptResult?.nodeTiming?.clientFirstWriteSourceType || null,
          },
        })
        logBag.hop_meta = {
          ...logBag.hop_meta,
          codex_vm_timing: { attempts: codexTimingAttempts },
        }
      }
      const runHop = () =>
        runCodexKernelHop({
          hop,
          onAttempt: recordTimingAttempt,
          args: {
            exec: hopExec,
            ...(isSharedMode ? { mode: 'shared', codexIdentity: effectiveSlotIdentity, onGenerationMismatch } : {}),
            signal: gone.signal,
            timeoutMs: cfg?.limits?.upstream_timeout_ms ?? 600_000,
            idleTimeoutMs: resolveStreamIdleTimeoutMs(routing, cfg),
            routing,
            redactionPrincipal: req.apiKeyRecord?.id || (req.apiKeyKind === 'master' ? 'master' : ''),
            redactionSession: String(req.headers?.['x-session-id'] || inboundSession.session_id || ''),
            gatewayRequestId: res?._kinRequestId || null,
            onInterruptReady: req?._onCodexInterruptReady,
            body: outboundBody,
            envelope: {
              body: outboundBody,
              headers: outboundHeaders,
              stream: true,
              session,
              options: {
                ...codexKernelRequestOptions(routing, vm, { codexIdentity: effectiveSlotIdentity }),
                ...(effectiveSlotIdentity.deviceId ? { installation_id: effectiveSlotIdentity.deviceId } : {}),
                ...(wsReplay ? { ws_replay: wsReplay } : {}),
              },
            },
          },
          onReasoningFallback: ({ body: retryBody }) => {
            if (captureOutbound) logBag.outbound_body = retryBody
          },
          onEvent: async (line) => {
            hopEmitted = true
            markCommitted()
            if (!streamingPhaseEmitted) {
              streamingPhaseEmitted = true
              emitCodexLivePhase({
                requestLog: effectiveRequestLog,
                requestId: liveRequestId,
                patch: {
                  phase: 'streaming',
                  attempt_count: logBag.attempt_count,
                  vm_id: vm.id,
                  account_id: codexIdent.accountId,
                  ttft_ms: Math.max(0, Date.now() - requestStartedAt),
                  ...(codexIdent.slotCode ? { active_provider: codexIdent.slotCode } : {}),
                },
              })
            }
            if (conversionError) return
            if (
              line.startsWith('data:') &&
              (line.includes('response.completed') || line.includes('response.incomplete'))
            ) {
              const event = parseJson(line.slice(5))
              if (event?.type === 'response.completed' || event?.type === 'response.incomplete')
                await rememberOwner(event.response?.id)
            }
            const tier = serviceTierFromSseLine(line)
            if (tier) responseServiceTier = tier
            const seen = usageFromSseLine(line)
            if (seen) streamedUsage = mergeUsage(streamedUsage, seen)
            const imageGen = imageGenUsageFromSseLine(line)
            if (imageGen) streamedImageUsage = imageGen
            if (!stream) {
              chunks.push(line)
              return
            }
            if (!res.headersSent) writeSSEHeaders(res)
            if (protocol !== 'openai.responses') {
              try {
                const mapped =
                  protocol === 'anthropic.messages'
                    ? responsesSseToAnthropicEvents(line, anthropicSse)
                    : responsesSseToChatChunk(line, 'codex', chatSse)
                if (mapped) {
                  if (clientFirstWriteMs == null) clientFirstWriteMs = Math.max(0, Date.now() - requestStartedAt)
                  res.write(mapped)
                }
              } catch (error) {
                if (error.code !== 'tool_arguments_mismatch') throw error
                conversionError = { type: 'upstream_protocol_error', code: error.code, message: error.message }
                if (clientFirstWriteMs == null) clientFirstWriteMs = Math.max(0, Date.now() - requestStartedAt)
                res.write(
                  protocol === 'anthropic.messages'
                    ? `event: error\ndata: ${JSON.stringify({ type: 'error', error: conversionError })}\n\n`
                    : `data: ${JSON.stringify({ error: conversionError })}\n\ndata: [DONE]\n\n`,
                )
              }
              return
            }
            const named = nameSseEvent(line)
            if (named) {
              if (clientFirstWriteMs == null) clientFirstWriteMs = Math.max(0, Date.now() - requestStartedAt)
              res.write(named)
            }
          },
        })

      const runAttempt = async () => {
        let result = await runHop()
        let policyRefusal = afterHop?.(result, { blockSessionOn400: false })
        const error = result?.body?.error
        if (
          !compatibleTools &&
          !policyRefusal &&
          !result?.ok &&
          Number(result?.status) === 400 &&
          error?.code === 'invalid_json_schema' &&
          /^Invalid schema for 'tools\[\d+\]\.parameters': Unsatisfiable schema:/.test(error.message || '') &&
          !result.committed &&
          !result.transportError &&
          !hopEmitted &&
          !res.headersSent &&
          !gone.signal.aborted &&
          attempts < failoverBudget.maxAttempts
        ) {
          compatibleTools = codexCompatibleFunctionTools(outboundBody.tools)
          if (compatibleTools) {
            attempts += 1
            logBag.attempt_count += 1
            outboundBody = { ...outboundBody, tools: compatibleTools }
            if (captureOutbound) logBag.outbound_body = outboundBody
            result = await runHop()
            policyRefusal = afterHop?.(result, { blockSessionOn400: false })
          }
        }
        return { result, policyRefusal }
      }

      if (lastAudioRejection && res.headersSent) {
        await releaseActiveLeaseNow({ outcome: 'aborted' })
        logBag.error_code = CODEX_AUDIO_UNSUPPORTED
        logBag.final_state = 'incomplete'
        stats.errors++
        return res.end()
      }
      lastAudioRejection = false
      let { result, policyRefusal } = await runAttempt()
      // ABI 2 shared kernel is the sole credential writer and already performed
      // 3-step 401 recovery internally. Surface `401 reauth_required` as grantDead
      // so persistCodexSlotFailure unschedules the slot & fails over cleanly.
      if (isKernelReauthRequired(result)) {
        result = { ...result, grantDead: true, reauthRequired: true }
      }
      // Self-heal an expired access token before any failover decision (ABI 1
      // per-slot only — NEVER race with ABI 2 shared kernel's single writer!).
      if (
        !isSharedMode &&
        !policyRefusal &&
        isCodexTokenExpired(result) &&
        !res.headersSent &&
        !hopEmitted &&
        !result.committed &&
        !gone.signal.aborted &&
        attempts < failoverBudget.maxAttempts
      ) {
        const heal = await rotateCodexAccessForRequest(projectRoot, vm, {
          proxyUrl: localExit && !vmNodeId(vm) ? '' : hostProxyUrlForVm(vm),
          fetchImpl: ops.fetchImpl,
          refresh: ops.refreshCodexAccessToken,
          userAgent: codexUserAgentOverride(routing) || undefined,
        })
        if (heal.grantDead) {
          // The token endpoint answered revocation: park the slot through the grant-dead branch
          // below, otherwise every request would hit the token endpoint again with a dead RT.
          result = { ...result, grantDead: true }
        } else if (heal.rotated) {
          attempts += 1
          hops += 1
          logBag.attempt_count += 1
          logBag.codex_access_rotated = true
          hopEmitted = false
          const healed = await runAttempt()
          result = healed.result
          policyRefusal = healed.policyRefusal
        }
      }
      let sameAccountRetries = result?.transport_retried || result?.reasoning_history_retried ? 1 : 0
      while (
        !policyRefusal &&
        sameAccountRetries < failoverBudget.maxSameAccountRetries &&
        attempts < failoverBudget.maxAttempts &&
        isRetryableSameCodexAccount(result, {
          headersSent: res.headersSent || hopEmitted,
          conversionError,
          signal: gone.signal,
        })
      ) {
        recordCodexAttemptError(effectiveLifecycleTracker, vm.id, result?.status || 0)
        sameAccountRetries += 1
        attempts += 1
        hops += 1
        logBag.attempt_count += 1
        logBag.codex_same_account_retried = sameAccountRetries
        emitCodexLivePhase({
          requestLog: effectiveRequestLog,
          requestId: liveRequestId,
          patch: {
            phase: 'retrying',
            attempt_count: logBag.attempt_count,
            vm_id: vm.id,
            account_id: codexIdent.accountId,
            ...(codexIdent.slotCode ? { active_provider: codexIdent.slotCode } : {}),
          },
        })
        await new Promise((resolve) => setTimeout(resolve, sameRetryDelayMs))
        hopEmitted = false
        streamingPhaseEmitted = false
        const retried = await runAttempt()
        result = retried.result
        policyRefusal = retried.policyRefusal
      }

      logBag.first_token_ms = Number.isFinite(result?.firstTokenAt)
        ? Math.max(0, result.firstTokenAt - requestStartedAt)
        : (result?.ttftMs ?? null)
      logBag.first_byte_ms = Number.isFinite(result?.firstByteAt)
        ? Math.max(0, result.firstByteAt - requestStartedAt)
        : (result?.firstByteMs ?? null)
      logBag.generation_ms = result?.generationMs ?? null
      if (conversionError) {
        result.ok = false
        result.status = 502
        result.terminalState = 'incomplete'
        result.body = { error: conversionError }
      }
      if (result?.transportError === true || Number(result?.status) === 0) {
        invalidateCodexKernelHealthCache(vm.id)
      }
      ingestCodexHop(projectRoot, vm.id, result, Date.now(), normalizeCodexRouting(routing.codex).quota, rt)
      if (result?.hopRequestId) {
        logBag.hop_meta = { ...logBag.hop_meta, hop_request_id: result.hopRequestId }
      }
      if (result?.transport_retried) logBag.transport_retried = true
      if (result?.reasoning_history_retried) {
        logBag.attempt_count += 1
        logBag.reasoning_history_retried = true
      }
      last = result
      const hopUsage = result.usage || result.body?.usage || result.body?.response?.usage || null
      const preferredUsage = preferUsage(hopUsage, streamedUsage)
      const usage = mergeUsage(preferredUsage === hopUsage ? streamedUsage : hopUsage, preferredUsage)
      const delivered = !policyRefusal && !conversionError && result?.ok

      if (delivered) {
        await rememberOwner(result.body?.response?.id || result.body?.id)
        const serviceTier = normalizeServiceTier(outboundBody.service_tier)
        logBag.upstream_service_tier = responseServiceTier
        const logged = disjointOpenaiUsage(usage ? { ...usage, service_tier: serviceTier } : usage)
        logBag.usage = logged
        const imageUsage =
          result.body?.tool_usage?.image_gen || result.body?.response?.tool_usage?.image_gen || streamedImageUsage
        if (imageUsage) logBag.image_usage = imageUsage
        logBag.input_tokens = logged?.input_tokens ?? null
        logBag.output_tokens = logged?.output_tokens ?? null
        logBag.cache_read_tokens = logged?.cache_read_input_tokens ?? logged?.cache_read_tokens ?? null
        logBag.cache_creation_tokens = logged?.cache_creation_input_tokens ?? logged?.cache_creation_tokens ?? null
        logBag.final_state = result.terminalState || 'verified'
        logBag.stop_reason = result.body?.incomplete_details?.reason || null
        logBag.upstream_model = converted.body.model
        if (hops > 1) logBag.codex_failed_over = true

        if (activeLeaseId) {
          await (commitPromise || rt.commitLease(activeLeaseId).catch(() => {}))
        }
        const totalTokens = Number(logged?.input_tokens || 0) + Number(logged?.output_tokens || 0)
        await releaseActiveLeaseNow({
          outcome: 'ok',
          http_status: 200,
          ...(Number.isFinite(result?.ttftMs) ? { ttft_ms: Math.max(0, Math.round(result.ttftMs)) } : {}),
          ...(totalTokens > 0 ? { tokens_used: totalTokens } : {}),
        })

        if (!stream) {
          if (protocol === 'openai.responses' && result.body?.status === 'incomplete')
            return json(res, 200, result.body)
          let assembledOut
          try {
            const assembled = assembleCodexBodyFromSse(chunks, result.body || {})
            assembledOut = assembled
            if (protocol !== 'openai.responses') {
              const message = codexBodyToAnthropicMessage(assembled, converted.body.model)
              assembledOut =
                protocol === 'openai.chat'
                  ? fromClaudeToOpenAIChat(message, converted.body.model)
                  : protocol === 'openai.completions'
                    ? fromClaudeToOpenAICompletions(message, converted.body.model)
                    : message
            }
          } catch (error) {
            if (!isToolArgumentsError(error)) throw error
            stats.errors++
            logBag.error_code = error.code
            logBag.final_state = 'incomplete'
            return json(res, 502, {
              error: { type: 'upstream_protocol_error', code: error.code, message: error.message },
            })
          }
          return json(res, 200, assembledOut)
        }
        if (!res.headersSent) writeSSEHeaders(res)
        return res.end()
      }

      const failureCls = policyRefusal ? null : classifyCodexFailure(result, { inputAudio })
      if (failureCls?.grantDead || failureCls?.organizationDisabled) {
        persistCodexSlotFailure(projectRoot, vm.id, result, failureCls, rt, {
          lifecycleTracker: effectiveLifecycleTracker,
          deadSlotReapConfig: routing?.dead_slot_reap,
        })
      }

      if (policyRefusal) {
        if (!gone.signal.aborted) recordFinal400?.(result)
        await releaseActiveLeaseNow({ outcome: 'ok', http_status: Number(result?.status) || 400 })
        stats.errors++
        const error = upstreamRiskClientError(
          policyRefusal,
          res._kinRequestId,
          logBag._riskPolicy || null,
          logBag._riskPunishment,
          { provider: 'OpenAI' },
        )
        logBag.final_state = 'refusal_guard'
        logBag.error_code = error.body.error.code
        logBag.error_message = logBag.error_message || result?.body?.error?.message || error.body.error.message
        logBag.upstream_status = result?.status ?? null
        if (!res.headersSent && !hopEmitted) return json(res, error.status, error.body)
        if (protocol === 'anthropic.messages') {
          res.write(buildAnthropicSseError(error.body.error))
        } else if (protocol === 'openai.responses') {
          const { code, message, param = null } = error.body.error
          res.write(`event: error\ndata: ${JSON.stringify({ type: 'error', code, message, param })}\n\n`)
        } else {
          res.write(`data: ${JSON.stringify(error.body)}\n\n`)
        }
        return res.end()
      }

      const failureReport = buildCodexFailureReport(result, { classification: failureCls })
      lastAudioRejection = failureCls?.reason === CODEX_AUDIO_UNSUPPORTED
      if (res.headersSent || hopEmitted) {
        if (!lastAudioRejection && !gone.signal.aborted) recordFinal400?.(result)
        if (gone.signal.aborted || isClientCancelledResult(result)) {
          await releaseActiveLeaseNow({ outcome: 'aborted' })
        } else {
          await releaseActiveLeaseNow({
            outcome: failureReport.error_class === 'timeout' ? 'timeout' : 'error',
            http_status: failureReport.http_status || undefined,
            error_class: failureReport.error_class,
            error_signature: failureReport.error_signature,
            error_message: failureReport.error_message,
            retry_after_sec: failureReport.retry_after_sec,
          })
        }
        stats.errors++
        logBag.error_code = result?.body?.error?.code || 'codex_upstream'
        logBag.upstream_status = result?.status || 0
        logBag.final_state = result?.terminalState || 'incomplete'
        if (stream) return res.end()
        return json(res, result?.status >= 400 ? result.status : 502, result?.body)
      }

      if (
        !policyRefusal &&
        failureCls?.failoverable &&
        upstreamSentOf(result) !== 'unknown' &&
        (!lastAudioRejection || (!activeCommitted && !result.committed))
      ) {
        const sw = await switchCodexNode(failureReport)
        if (sw.ok) continue
        if (sw.aborted) {
          logBag.final_state = 'cancelled'
          return
        }
        if (sw.fatalErr)
          return respondCodexSchedulerError({ res, json, stats, logBag, panelDiagnostics, err: sw.fatalErr })
        break
      }

      await releaseActiveLeaseNow({
        outcome: failureCls?.refusal ? 'ok' : failureReport.error_class === 'timeout' ? 'timeout' : 'error',
        http_status: failureReport.http_status || undefined,
        error_class: failureReport.error_class,
        error_signature: failureReport.error_signature,
        error_message: failureReport.error_message,
        retry_after_sec: failureReport.retry_after_sec,
      })
      break
    }
  } finally {
    releaseLocalInFlightNow()
    if (activeLeaseId) {
      await releaseActiveLeaseNow({
        outcome: gone.signal.aborted ? 'aborted' : activeCommitted ? 'ok' : 'error',
      })
    }
    gone.settle()
  }

  if (last && !last.ok && !gone.signal.aborted && !lastAudioRejection) recordFinal400?.(last)
  stats.errors++
  const errFields = last ? extractErrorLogFields(last) : null
  const sub503 =
    last?.status === 503
      ? classify503Subcategory({
          status: 503,
          body: last.body,
          code: last?.body?.error?.code,
          upstreamType: errFields?.upstream_type,
          message: last?.body?.error?.message,
        })
      : null
  logBag.error_code =
    resolveLoggedErrorCode({
      explicitCode: last?.body?.error?.code,
      upstreamType: errFields?.upstream_type,
      subCategory: sub503?.subCategory || errFields?.error_details?.sub_category,
      fallbackCode: 'codex_upstream',
    }) || 'codex_upstream'
  if (errFields?.upstream_type) logBag.upstream_type = errFields.upstream_type
  if (errFields?.error_details || sub503) {
    logBag.error_details = errFields?.error_details || {
      sub_category: sub503.subCategory,
      root_cause: sub503.rootCause,
      source: sub503.source,
    }
  }
  logBag.error_message ||= sub503?.rootCause || last?.body?.error?.message || null
  logBag.upstream_status = last?.status || 0
  return sendCodexError(
    res,
    json,
    last?.status || 502,
    last?.body || { error: { type: 'api_error', code: 'codex_upstream' } },
    { panelDiagnostics },
  )
}

const CODEX_SEARCH_TIMEOUT_MS = 120000
const CODEX_SEARCH_DROP_FIELDS = Object.freeze(['prompt_cache_key', 'prompt_cache_retention', 'store'])
const searchRefreshes = new Map()

function searchCredentials(projectRoot, vm) {
  const first = readCodexAccounts(projectRoot, vm.id)[0] || {}
  return {
    first,
    access: String(first.access_token || vm.codex?.access_token || '').trim(),
    refresh: String(first.refresh_token || vm.codex?.refresh_token || '').trim(),
    accountId: String(first.chatgpt_account_id || vm.codex?.chatgpt_account_id || '').trim(),
  }
}

/**
 * Rotate the slot's codex access token for the in-flight request path.
 * `usedAccess` must be the token the failed hop actually used (read from the
 * credential file): passing null would make refreshSearchAccess return the
 * on-disk token as "already different" and never hit the token endpoint.
 */
async function rotateCodexAccessForRequest(
  projectRoot,
  vm,
  { proxyUrl, fetchImpl, refresh = refreshCodexAccessToken, userAgent } = {},
) {
  const used = searchCredentials(projectRoot, vm).access
  const next = await refreshSearchAccess(projectRoot, vm, used, { proxyUrl, fetchImpl, refresh, userAgent })
  if (typeof next === 'string' && next.startsWith('grant-dead:')) return { rotated: false, grantDead: true }
  if (!next || next === used) return { rotated: false }
  return { rotated: true }
}

function refreshSearchAccess(projectRoot, vm, usedAccess, { proxyUrl, fetchImpl, refresh, userAgent }) {
  const now = searchCredentials(projectRoot, vm)
  if (now.access && now.access !== usedAccess) return now.access
  if (!now.refresh) return ''
  let pending = searchRefreshes.get(vm.id)
  if (!pending) {
    pending = withCredentialRefreshLock(`codex:${vm.id}`, async () => {
      const again = searchCredentials(projectRoot, vm)
      if (again.access && again.access !== usedAccess) return again.access
      const tok = await refresh({ refreshToken: again.refresh || now.refresh, proxyUrl, fetchImpl, userAgent })
      if (!tok?.ok && tok?.error === 'oauth_revoked') return `grant-dead:${tok.error}`
      if (!tok?.ok || !tok.access_token) return ''
      const latest = readCodexAccounts(projectRoot, vm.id)[0] || {}
      if (latest.refresh_token && latest.refresh_token !== (again.refresh || now.refresh)) {
        return latest.access_token || tok.access_token
      }
      upsertCodexAccount(projectRoot, vm.id, {
        access_token: tok.access_token,
        refresh_token: tok.refresh_token || again.refresh || now.refresh,
        id_token: tok.id_token || latest.id_token || now.first.id_token,
        expires_at: tok.expires_at || latest.expires_at || now.first.expires_at,
      })
      return tok.access_token
    })
      .catch((err) => {
        if (err?.code === 'oauth_refresh_lock_busy') {
          const again = searchCredentials(projectRoot, vm)
          return again.access && again.access !== usedAccess ? again.access : ''
        }
        throw err
      })
      .finally(() => searchRefreshes.delete(vm.id))
    searchRefreshes.set(vm.id, pending)
  }
  return pending
}

function plainHeaders(headers) {
  if (typeof headers?.entries === 'function') return Object.fromEntries(headers.entries())
  return { ...(headers || {}) }
}

async function postCodexJson({
  url,
  timeoutMs,
  projectRoot,
  vm,
  body,
  turnMetadata,
  extraHeaders = {},
  fetchImpl,
  refresh = refreshCodexAccessToken,
  userAgent,
}) {
  const proxyUrl = hostProxyUrlForVm(vm)
  if (!fetchImpl && !proxyUrl && !isLocalEgressProxy(vm.proxy)) return { status: 0, error: 'proxy_required' }
  const doFetch = fetchImpl || makeProxyFetch(proxyUrl, timeoutMs, { maxMs: timeoutMs })
  const creds = searchCredentials(projectRoot, vm)
  // The upstream checks that originator matches the User-Agent prefix, so a panel override
  // brings its own originator/version; a User-Agent without a product token keeps the defaults.
  const custom = userAgent ? codexIdentityFromUserAgent(userAgent) : null
  const send = async (access) => {
    const headers = {
      authorization: `Bearer ${access}`,
      'content-type': 'application/json',
      accept: 'application/json',
      originator: custom?.originator || CODEX_CATALOG_ORIGINATOR,
      'user-agent': userAgent || CODEX_USER_AGENT,
      version: custom?.version || CODEX_APP_VERSION,
    }
    if (creds.accountId) headers['chatgpt-account-id'] = creds.accountId
    if (turnMetadata) headers['x-codex-turn-metadata'] = turnMetadata
    Object.assign(headers, extraHeaders)
    try {
      const res = await doFetch(url, { method: 'POST', headers, body: JSON.stringify(body) })
      return {
        status: Number(res?.status) || 0,
        text: await res.text(),
        headers: plainHeaders(res?.headers),
        accountId: creds.accountId,
      }
    } catch (e) {
      return { status: 0, error: /abort/i.test(`${e?.name} ${e?.message}`) ? 'upstream_timeout' : 'upstream_transport' }
    }
  }
  if (!creds.access && !creds.refresh) return { status: 0, error: 'no_oauth_token' }
  let out = creds.access ? await send(creds.access) : { status: 401 }
  if (out.status === 401 || out.status === 403) {
    const preCls = classifyCodexFailure(
      { status: out.status, body: parseJson(out.text), error: out.error },
      { allow402Failover: true, failoverAny5xx: true },
    )
    if (preCls?.grantDead) return { ...out, grantDead: true }
    if (preCls?.organizationDisabled || preCls?.refusal || preCls?.proxyEdgeForbidden) return out
    const access = await refreshSearchAccess(projectRoot, vm, creds.access, { proxyUrl, fetchImpl, refresh, userAgent })
    if (typeof access === 'string' && access.startsWith('grant-dead:')) {
      try {
        persistCodexCredentialState(projectRoot, vm.id, { error: 'oauth_revoked' })
        markCodexGrantDead(projectRoot, vm.id, { description: 'token endpoint answered revocation', status: 401 })
      } catch {}
      return { status: 401, error: 'oauth_revoked', grantDead: true, accountId: creds.accountId }
    }
    if (access) out = await send(access)
  }
  return out
}

function postCodexSearch(args) {
  return postCodexJson({ ...args, url: CODEX_SEARCH_URL, timeoutMs: CODEX_SEARCH_TIMEOUT_MS })
}

async function trySharedCodexAccountOp({
  projectRoot,
  vm,
  op,
  body,
  headers = {},
  timeoutMs,
  routing = {},
  ops = {},
  signal,
}) {
  const hasExplicitDirectSeam = Boolean(ops.fetchImpl || ops.postCodexSearch || ops.postCodexJson || ops.refresh)
  const hasExplicitSharedSeam = Boolean(ops.callCodexAccountOp || ops.ensureCodexKernel || ops.upsertSharedCodexAccount)
  if (hasExplicitDirectSeam && !hasExplicitSharedSeam) return null
  if (!hasExplicitSharedSeam && getCodexKernelMode() !== 'shared') return null
  const localExit = isLocalEgressProxy(vm?.proxy)
  const slotProxyUrl = localExit && !vmNodeId(vm) ? '' : hostProxyUrlForVm(vm)
  if (!hasExplicitSharedSeam && !slotProxyUrl && !localExit) return null
  const codexIdentity = resolveCodexSlotIdentity(projectRoot, vm)
  const ensureFn = ops.ensureCodexKernel || ensureCodexKernel
  const ready = await ensureFn(execFor(projectRoot, vm), {
    projectRoot,
    routing,
    proxyUrl: slotProxyUrl,
    proxyRequired: !localExit || !!slotProxyUrl,
    codexIdentity,
  })
  if (!ready?.ok || ready.mode !== 'shared' || !(Number(ready.envGeneration) >= 1) || !ready.socketPath) {
    return null
  }
  const opFn = ops.callCodexAccountOp || callCodexAccountOp
  const target = {
    mode: 'shared',
    socketPath: ready.socketPath,
    tokenPath: ready.tokenPath,
    token: ready.token,
  }
  const ref = ready.accountRef || vm.id
  let envGeneration = Number(ready.envGeneration)
  const callOnce = (gen) =>
    opFn(target, ref, op, body, {
      env_generation: gen,
      headers,
      timeoutMs,
      signal,
    })
  let opRes = await callOnce(envGeneration)
  if (
    !opRes.ok &&
    Number(opRes.status) === 409 &&
    String(opRes.code || opRes.body?.error?.code || '') === 'account_generation_mismatch' &&
    String(opRes.upstreamSent || '') === '0' &&
    !signal?.aborted
  ) {
    const upsertFn = ops.upsertSharedCodexAccount || upsertSharedCodexAccount
    const synced = await upsertFn(vm, {
      projectRoot,
      routing,
      proxyUrl: slotProxyUrl,
      proxyRequired: !localExit || !!slotProxyUrl,
      codexIdentity,
      force: true,
    })
    if (synced?.ok && Number(synced.envGeneration) >= 1) {
      envGeneration = Number(synced.envGeneration)
      opRes = await callOnce(envGeneration)
    }
  }
  const creds = searchCredentials(projectRoot, vm)
  const text = Buffer.isBuffer(opRes.rawBody)
    ? opRes.rawBody.toString('utf8')
    : typeof opRes.body === 'string'
      ? opRes.body
      : opRes.body != null
        ? JSON.stringify(opRes.body)
        : ''
  const reauth =
    opRes.reauthRequired === true ||
    (Number(opRes.status) === 401 && String(opRes.code || opRes.body?.error?.code || '') === 'reauth_required')
  return {
    status: Number(opRes.status) || 0,
    text,
    headers: plainHeaders(opRes.headers),
    accountId: creds.accountId,
    ...(opRes.upstreamSent ? { upstreamSent: opRes.upstreamSent } : {}),
    ...(reauth ? { grantDead: true, error: 'oauth_revoked' } : {}),
    ...(!opRes.ok && !opRes.status ? { error: opRes.code || 'upstream_transport' } : {}),
  }
}

function isSearchFailover(out) {
  return Boolean(
    classifyCodexFailure(
      {
        ok: Number(out?.status) >= 200 && Number(out?.status) < 300,
        status: out?.status,
        body: out?.body ?? parseJson(out?.text),
        headers: out?.headers,
        error: out?.error,
        grantDead: out?.grantDead,
      },
      { allow402Failover: true, failoverAny5xx: true },
    )?.failoverable,
  )
}

export function parkCodexGrantDeadIfHit(projectRoot, vmId, last, schedulerRuntime = null) {
  const status = Number(last?.status) || 0
  const parsed = last?.body && typeof last.body === 'object' ? last.body : parseJson(last?.text)
  const result = {
    ok: status >= 200 && status < 300,
    status,
    body: parsed || null,
    error: last?.error,
    grantDead: last?.grantDead,
  }
  const cls = classifyCodexFailure(result, { allow402Failover: true, failoverAny5xx: true })
  if (cls?.grantDead || cls?.organizationDisabled) {
    persistCodexSlotFailure(projectRoot, vmId, result, cls, schedulerRuntime)
  }
  return cls
}

async function sendCodexEndpointResponse({
  req,
  res,
  json,
  reject,
  stats,
  logBag,
  gone,
  redaction,
  recordFinal400,
  last,
  routeLabel,
}) {
  if (!last || !last.status) {
    logBag.final_state = 'upstream_error'
    return reject(502, 'api_error', last?.error || 'upstream_transport', `Codex ${routeLabel} upstream request failed`)
  }
  const payload = parseJson(last.text)
  const cls = classifyCodexFailure(
    {
      ok: last.status < 400,
      status: last.status,
      body: payload ?? last.text,
      error: last.error,
      grantDead: last.grantDead,
    },
    { allow402Failover: true, failoverAny5xx: true },
  )
  if ((last.status === 400 || cls?.refusal) && !gone.signal.aborted) {
    recordFinal400?.({
      ok: false,
      status: last.status,
      upstreamStatus: last.status,
      body: payload ?? last.text,
    })
  }
  const panelDiagnostics = isCodexPanelDiagnostics(req)
  if (payload === undefined) {
    if (last.status === 503) {
      stats.errors++
      logBag.final_state = 'upstream_error'
      logBag.error_code = 'upstream_503'
      return sendCodexError(
        res,
        json,
        503,
        {
          error: {
            type: 'api_error',
            code: 'upstream_503',
            message: String(last.text || 'Upstream service unavailable').slice(0, 300),
          },
        },
        { panelDiagnostics, retryAfterSec: parseRetryAfterSec(last.headers) },
      )
    }
    logBag.final_state = 'upstream_error'
    return reject(
      502,
      'api_error',
      'upstream_invalid_body',
      `Codex ${routeLabel} upstream answered ${last.status} without JSON`,
    )
  }
  logBag.final_state = last.status < 300 ? 'verified' : 'upstream_error'
  if (last.status >= 400) {
    stats.errors++
    logBag.error_code = payload?.error?.code || cls?.reason || `upstream_${last.status}`
  } else if (routeLabel === 'images' && payload?.usage && typeof payload.usage === 'object') {
    logBag.image_usage = payload.usage
  }
  const responseBody = redaction ? await restoreJsonValue(payload, redaction) : payload
  return sendCodexError(res, json, last.status, responseBody, {
    panelDiagnostics,
    retryAfterSec: parseRetryAfterSec(last.headers),
  })
}

function parseJson(text) {
  try {
    return JSON.parse(text)
  } catch {
    return undefined
  }
}

export async function handleCodexSearch({
  req,
  res,
  body,
  logBag,
  stats,
  json,
  routing = {},
  projectRoot,
  ops = {},
  keyScope = null,
  ownerScope = null,
  poolAccess = null,
  originPoolId = null,
  schedulerRuntime = null,
  recordFinal400 = null,
  requestLog = null,
  lifecycleTracker = null,
  slotRegistry = null,
  deps = null,
}) {
  const effectiveLifecycleTracker = lifecycleTracker || deps?.lifecycleTracker || null
  const effectiveSlotRegistry = slotRegistry || deps?.slotRegistry || null
  const effectiveRequestLog = requestLog || deps?.requestLog || null
  logBag.via = 'codex-search'
  const reject = (status, type, code, message) => {
    stats.errors++
    logBag.error_code = code
    return json(res, status, { error: { type, code, message } })
  }
  const codex = normalizeCodexRouting(routing.codex)
  if (!codex.enabled) return reject(400, 'invalid_request_error', 'codex_disabled', 'Codex routing is disabled')
  const restriction = restrictCodexClient(req.headers, body, { codex }, 'openai.search')
  if (!restriction.ok) return reject(403, 'permission_error', restriction.code, restriction.message)
  if (!body || typeof body !== 'object' || typeof body.model !== 'string' || !body.model.trim()) {
    return reject(400, 'invalid_request_error', 'model_required', 'model is required')
  }
  const preCheck = validateCodexPreconditions({
    projectRoot,
    req,
    keyScope,
    ownerScope,
    pinVmId: null,
    model: body.model,
    res,
    json,
    stats,
    logBag,
  })
  if (!preCheck.ok) return

  const rt = schedulerRuntime || req?._schedulerRuntime || null
  if (!rt) {
    return respondCodexSchedulerError({
      res,
      json,
      stats,
      logBag,
      err: new SchedulerUnavailableError('Rust scheduler runtime is unavailable for Codex search', {
        reason: 'runtime_missing',
      }),
    })
  }

  const outbound = { ...body }
  for (const key of CODEX_SEARCH_DROP_FIELDS) delete outbound[key]
  const turnMetadata = headerString(req.headers, 'x-codex-turn-metadata')
  const redactionState = await ensureRedaction(routing, { projectRoot })
  const redaction = redactionState.enabled
    ? {
        maxBodyBytes: redactionState.maxBodyBytes,
        principal: req.apiKeyRecord?.id || (req.apiKeyKind === 'master' ? 'master' : ''),
        session: String(req.headers?.['x-session-id'] || ''),
      }
    : null
  if (redaction) Object.assign(outbound, await maskJson(outbound, redaction))

  const post = ops.postCodexSearch || postCodexSearch
  const effectivePoolAccess = poolAccess || req?._poolAccess || null
  const isSearchManagedPool = Boolean(effectivePoolAccess && effectivePoolAccess.legacy === false)
  const baseAcquireParams = {
    requestId: crypto.randomUUID(),
    originPoolId:
      originPoolId ||
      effectivePoolAccess?.originPool?.id ||
      effectivePoolAccess?.effectivePool?.id ||
      preCheck.scope?.vm_pool_id ||
      VIRTUAL_POOL_IDS.codex,
    apiKeyRecord: req.apiKeyRecord || null,
    apiKeyKind: req.apiKeyKind || null,
    poolAccess: effectivePoolAccess,
    ownerScope: preCheck.owner,
    allowedNodeKeys:
      !isSearchManagedPool && Array.isArray(preCheck.scope?.allowed_vms) && preCheck.scope.allowed_vms.length > 0
        ? preCheck.scope.allowed_vms.map((id) => formatNodeKey('codex_vm', id))
        : undefined,
    nodeTypes: ['codex_vm'],
    model: outbound.model,
    modelFamily: 'openai',
    protocol: 'openai.search',
    sessionId: crypto.randomUUID(),
    isEphemeralProbe: true,
    noQueue: !queueAllowedByHeaders(req.headers),
  }

  logBag.scheduler_session_id = baseAcquireParams.sessionId

  const excludedNodeKeys = new Set()
  const gone = clientGoneSignal(req, res)
  let activeLeaseId = null
  let activeVmId = null
  let last = null
  let attempts = 0
  const maxSwitches = codexFailoverBudget(routing).maxSwitches

  const releaseActiveLeaseNow = async (payload) => {
    const lid = activeLeaseId
    activeLeaseId = null
    if (!lid) return
    try {
      await rt.releaseLease(lid, payload)
    } catch {}
  }

  try {
    let acquired
    try {
      acquired = await rt.acquireNode(
        { ...baseAcquireParams, attemptNo: 1, excludeNodes: [...excludedNodeKeys] },
        { signal: gone.signal },
      )
    } catch (err) {
      if (isAbortErr(err, gone.signal)) {
        logBag.final_state = 'cancelled'
        return
      }
      return respondCodexSchedulerError({ res, json, stats, logBag, err })
    }
    activeLeaseId = acquired.lease_id
    activeVmId = String(acquired.selected_node?.node_id || '')

    for (;;) {
      const vm = getVm(projectRoot, activeVmId)
      excludedNodeKeys.add(formatNodeKey('codex_vm', activeVmId))
      if (!vm || !isCodexVm(vm)) {
        const prev = activeLeaseId
        activeLeaseId = null
        try {
          const sw = await rt.switchNode(
            {
              release_lease_id: prev,
              failure: { http_status: 503, error_class: 'server5xx', error_signature: 'codex_vm_missing' },
              next_attempt: { ...baseAcquireParams, attemptNo: attempts + 1, excludeNodes: [...excludedNodeKeys] },
            },
            { signal: gone.signal },
          )
          activeLeaseId = sw.lease_id
          activeVmId = String(sw.selected_node?.node_id || '')
          continue
        } catch (err) {
          if (isAbortErr(err, gone.signal)) {
            logBag.final_state = 'cancelled'
            return
          }
          if (err instanceof SchedulerUnavailableError || err?.code === 'scheduler_unavailable') {
            return respondCodexSchedulerError({ res, json, stats, logBag, err })
          }
          if (last) break
          return respondCodexSchedulerError({ res, json, stats, logBag, err })
        }
      }

      if (!attempts) {
        stats.requests++
        stats.by_route['openai.search'] = (stats.by_route['openai.search'] || 0) + 1
      }
      attempts += 1
      const searchIdent = resolveCodexAccountIdentity(projectRoot, vm, effectiveSlotRegistry)
      logBag.vm_id = vm.id
      logBag.account_id = searchIdent.accountId
      logBag.final_account_id = searchIdent.accountId
      if (searchIdent.email) logBag.email = searchIdent.email
      logBag.attempt_count = attempts
      emitCodexLivePhase({
        requestLog: effectiveRequestLog,
        requestId: res?._kinRequestId || req?._kinRequestId || null,
        patch: {
          phase: attempts > 1 ? 'retrying' : 'upstream',
          attempt_count: attempts,
          vm_id: vm.id,
          account_id: searchIdent.accountId,
          ...(searchIdent.slotCode ? { active_provider: searchIdent.slotCode } : {}),
        },
      })
      const releaseSearchObs = beginCodexHopObservability(vm.id)
      try {
        const sharedSearch = await trySharedCodexAccountOp({
          projectRoot,
          vm,
          op: 'search',
          body: outbound,
          headers: turnMetadata ? { 'x-codex-turn-metadata': turnMetadata } : {},
          timeoutMs: CODEX_SEARCH_TIMEOUT_MS,
          routing,
          ops,
          signal: gone.signal,
        })
        last =
          sharedSearch ||
          (await post({
            projectRoot,
            vm,
            body: outbound,
            turnMetadata,
            fetchImpl: ops.fetchImpl,
            refresh: ops.refresh,
            userAgent: codexUserAgentOverride(routing) || undefined,
          }))
      } finally {
        releaseSearchObs()
      }
      logBag.usage_account_id = openaiUsageAccountId(last.accountId) || searchIdent.usageAccountId
      logBag.upstream_status = last.status || null
      const parsedBody = parseJson(last.text)
      const attemptResult = {
        ok: last.status >= 200 && last.status < 300,
        status: last.status,
        headers: last.headers || {},
        body: parsedBody,
        error: last.error,
        grantDead: last.grantDead,
        ...(last.upstreamSent ? { upstreamSent: last.upstreamSent } : {}),
      }
      ingestCodexHop(projectRoot, vm.id, attemptResult, Date.now(), normalizeCodexRouting(routing.codex).quota, rt)
      const searchCls = parkCodexGrantDeadIfHit(projectRoot, vm.id, attemptResult, rt)

      if (upstreamSentOf(attemptResult) === 'unknown') {
        const unknownReport = buildCodexFailureReport(attemptResult, {
          allow402Failover: true,
          failoverAny5xx: true,
        })
        await releaseActiveLeaseNow({
          outcome: unknownReport.error_class === 'timeout' ? 'timeout' : 'error',
          http_status: unknownReport.http_status || undefined,
          error_class: unknownReport.error_class,
          error_signature: unknownReport.error_signature,
          error_message: unknownReport.error_message,
        })
        break
      }

      if (!searchCls?.failoverable) {
        await rt.commitLease(activeLeaseId).catch(() => {})
        await releaseActiveLeaseNow({ outcome: 'ok', http_status: last.status || 200 })
        break
      }

      const failureReport = buildCodexFailureReport(attemptResult, {
        allow402Failover: true,
        failoverAny5xx: true,
      })
      if (attempts > maxSwitches) {
        await releaseActiveLeaseNow({
          outcome: failureReport.error_class === 'timeout' ? 'timeout' : 'error',
          http_status: failureReport.http_status || undefined,
          error_class: failureReport.error_class,
          error_signature: failureReport.error_signature,
          error_message: failureReport.error_message,
          retry_after_sec: failureReport.retry_after_sec,
        })
        break
      }

      const prevLeaseId = activeLeaseId
      activeLeaseId = null
      try {
        const sw = await rt.switchNode(
          {
            release_lease_id: prevLeaseId,
            failure: failureReport,
            next_attempt: {
              ...baseAcquireParams,
              attemptNo: attempts + 1,
              excludeNodes: [...excludedNodeKeys],
            },
          },
          { signal: gone.signal },
        )
        recordCodexAttemptError(effectiveLifecycleTracker, vm.id, failureReport?.http_status || last?.status || 0)
        activeLeaseId = sw.lease_id
        activeVmId = String(sw.selected_node?.node_id || '')
      } catch (switchErr) {
        if (isAbortErr(switchErr, gone.signal)) {
          logBag.final_state = 'cancelled'
          return
        }
        if (
          switchErr instanceof SchedulerUnavailableError ||
          switchErr?.code === 'scheduler_unavailable' ||
          (switchErr instanceof SchedulerApiError && (switchErr.code === 'poison_abort' || switchErr.status === 422))
        ) {
          return respondCodexSchedulerError({ res, json, stats, logBag, err: switchErr })
        }
        break
      }
    }
  } finally {
    if (activeLeaseId) {
      await releaseActiveLeaseNow({ outcome: gone.signal.aborted ? 'aborted' : 'error' })
    }
    gone.settle()
  }

  return sendCodexEndpointResponse({
    req,
    res,
    json,
    reject,
    stats,
    logBag,
    gone,
    redaction,
    recordFinal400,
    last,
    routeLabel: 'search',
  })
}

const CODEX_IMAGES_TIMEOUT_MS = 600000
const CODEX_IMAGES_URLS = Object.freeze({
  generations: CODEX_IMAGE_GENERATIONS_URL,
  edits: CODEX_IMAGE_EDITS_URL,
})

function isFreePlanSlot(projectRoot, vm) {
  const rt = vm?.id ? getActiveCodexRuntimeStore()?.get?.(vm.id) : null
  const plan =
    rt?.plan_type ||
    rt?.chatgpt_plan_type ||
    vm?.codex?.plan_type ||
    vm?.plan_type ||
    vm?.chatgpt_plan_type ||
    readCodexAccounts(projectRoot, vm.id)[0]?.chatgpt_plan_type ||
    ''
  return String(plan).trim().toLowerCase() === 'free'
}

export async function handleCodexImages({
  req,
  res,
  kind,
  body,
  logBag,
  stats,
  json,
  routing = {},
  projectRoot,
  ops = {},
  keyScope = null,
  ownerScope = null,
  poolAccess = null,
  originPoolId = null,
  schedulerRuntime = null,
  recordFinal400 = null,
  requestLog = null,
  lifecycleTracker = null,
  slotRegistry = null,
  deps = null,
}) {
  const effectiveLifecycleTracker = lifecycleTracker || deps?.lifecycleTracker || null
  const effectiveSlotRegistry = slotRegistry || deps?.slotRegistry || null
  const effectiveRequestLog = requestLog || deps?.requestLog || null
  logBag.via = 'codex-images'
  const reject = (status, type, code, message) => {
    stats.errors++
    logBag.error_code = code
    return json(res, status, { error: { type, code, message } })
  }
  const codex = normalizeCodexRouting(routing.codex)
  if (!codex.enabled) return reject(400, 'invalid_request_error', 'codex_disabled', 'Codex routing is disabled')
  const restriction = restrictCodexClient(req.headers, body, { codex }, 'openai.images')
  if (!restriction.ok) return reject(403, 'permission_error', restriction.code, restriction.message)
  if (!body || typeof body !== 'object' || Array.isArray(body)) {
    return reject(400, 'invalid_request_error', 'invalid_request', 'Images request body must be a JSON object')
  }
  const model = typeof body.model === 'string' ? body.model.trim() : ''
  if (model) {
    logBag.image_model = canonicalImageToolModel(model) || model
    if (isImageToolModelEnabled(model) === false) {
      return reject(
        400,
        'invalid_request_error',
        'model_disabled',
        `image model '${model}' is disabled by gateway GPT model policy`,
      )
    }
  }
  const preCheck = validateCodexPreconditions({
    projectRoot,
    req,
    keyScope,
    ownerScope,
    pinVmId: null,
    model,
    res,
    json,
    stats,
    logBag,
  })
  if (!preCheck.ok) return

  const effectivePoolAccess = poolAccess || req?._poolAccess || null
  const isImageManagedPool = Boolean(effectivePoolAccess && effectivePoolAccess.legacy === false)
  const hasFallbackPool = Boolean(isImageManagedPool && effectivePoolAccess?.effectivePool?.fallback_pool_id)
  const excludedNodeKeys = new Set()
  let usable = 0
  let freeExcluded = 0
  for (const item of listVms(projectRoot)) {
    if (!isCodexVm(item)) continue
    if (preCheck.owner && !vmMatchesOwnerScope(item, preCheck.owner)) continue
    const inOriginScope = keyAllowsVm(preCheck.scope, item)
    if (isFreePlanSlot(projectRoot, getVm(projectRoot, item.id) || item)) {
      // Exclude Free-plan slots globally across origin and any Stage 4 fallback pools.
      excludedNodeKeys.add(formatNodeKey('codex_vm', item.id))
      if (inOriginScope) freeExcluded += 1
    } else if (inOriginScope) {
      usable += 1
    }
  }
  if (!usable && freeExcluded > 0 && !hasFallbackPool) {
    return reject(
      403,
      'permission_error',
      'image_generation_unavailable',
      'Image generation is not available on Free-plan GPT slots',
    )
  }

  const rt = schedulerRuntime || req?._schedulerRuntime || null
  if (!rt) {
    return respondCodexSchedulerError({
      res,
      json,
      stats,
      logBag,
      err: new SchedulerUnavailableError('Rust scheduler runtime is unavailable for Codex images', {
        reason: 'runtime_missing',
      }),
    })
  }

  const turnMetadata = headerString(req.headers, 'x-codex-turn-metadata')
  const imageTurnId = headerString(req.headers, 'x-codex-image-turn-id')
  const extraHeaders = imageTurnId ? { 'x-codex-image-turn-id': imageTurnId } : {}
  const redactionState = await ensureRedaction(routing, { projectRoot })
  const redaction = redactionState.enabled
    ? {
        maxBodyBytes: redactionState.maxBodyBytes,
        principal: req.apiKeyRecord?.id || (req.apiKeyKind === 'master' ? 'master' : ''),
        session: String(req.headers?.['x-session-id'] || ''),
      }
    : null
  const outboundBody = redaction ? await maskJson(body, redaction) : body
  const post = ops.postCodexJson || postCodexJson

  const baseAcquireParams = {
    requestId: crypto.randomUUID(),
    originPoolId:
      originPoolId ||
      effectivePoolAccess?.originPool?.id ||
      effectivePoolAccess?.effectivePool?.id ||
      preCheck.scope?.vm_pool_id ||
      VIRTUAL_POOL_IDS.codex,
    apiKeyRecord: req.apiKeyRecord || null,
    apiKeyKind: req.apiKeyKind || null,
    poolAccess: effectivePoolAccess,
    ownerScope: preCheck.owner,
    allowedNodeKeys:
      !isImageManagedPool && Array.isArray(preCheck.scope?.allowed_vms) && preCheck.scope.allowed_vms.length > 0
        ? preCheck.scope.allowed_vms.map((id) => formatNodeKey('codex_vm', id))
        : undefined,
    nodeTypes: ['codex_vm'],
    model: model || '',
    modelFamily: 'openai',
    protocol: 'openai.images',
    sessionId: imageTurnId ? deterministicUuidFromSeed(`codex-image-turn:${imageTurnId}`) : crypto.randomUUID(),
    isEphemeralProbe: !imageTurnId,
    noQueue: !queueAllowedByHeaders(req.headers),
  }

  logBag.scheduler_session_id = baseAcquireParams.sessionId
  const gone = clientGoneSignal(req, res)
  let activeLeaseId = null
  let activeVmId = null
  let last = null
  let attempts = 0
  const maxSwitches = codexFailoverBudget(routing).maxSwitches

  const releaseActiveLeaseNow = async (payload) => {
    const lid = activeLeaseId
    activeLeaseId = null
    if (!lid) return
    try {
      await rt.releaseLease(lid, payload)
    } catch {}
  }

  try {
    let acquired
    try {
      acquired = await rt.acquireNode(
        { ...baseAcquireParams, attemptNo: 1, excludeNodes: [...excludedNodeKeys] },
        { signal: gone.signal },
      )
    } catch (err) {
      if (isAbortErr(err, gone.signal)) {
        logBag.final_state = 'cancelled'
        return
      }
      return respondCodexSchedulerError({ res, json, stats, logBag, err })
    }
    activeLeaseId = acquired.lease_id
    activeVmId = String(acquired.selected_node?.node_id || '')

    for (;;) {
      const vm = getVm(projectRoot, activeVmId)
      excludedNodeKeys.add(formatNodeKey('codex_vm', activeVmId))
      if (!vm || !isCodexVm(vm)) {
        const prev = activeLeaseId
        activeLeaseId = null
        try {
          const sw = await rt.switchNode(
            {
              release_lease_id: prev,
              failure: { http_status: 503, error_class: 'server5xx', error_signature: 'codex_vm_missing' },
              next_attempt: { ...baseAcquireParams, attemptNo: attempts + 1, excludeNodes: [...excludedNodeKeys] },
            },
            { signal: gone.signal },
          )
          activeLeaseId = sw.lease_id
          activeVmId = String(sw.selected_node?.node_id || '')
          continue
        } catch (err) {
          if (isAbortErr(err, gone.signal)) {
            logBag.final_state = 'cancelled'
            return
          }
          if (err instanceof SchedulerUnavailableError || err?.code === 'scheduler_unavailable') {
            return respondCodexSchedulerError({ res, json, stats, logBag, err })
          }
          if (last) break
          return respondCodexSchedulerError({ res, json, stats, logBag, err })
        }
      }

      if (!attempts) {
        stats.requests++
        stats.by_route['openai.images'] = (stats.by_route['openai.images'] || 0) + 1
      }
      attempts += 1
      const imageIdent = resolveCodexAccountIdentity(projectRoot, vm, effectiveSlotRegistry)
      logBag.vm_id = vm.id
      logBag.account_id = imageIdent.accountId
      logBag.final_account_id = imageIdent.accountId
      if (imageIdent.email) logBag.email = imageIdent.email
      logBag.attempt_count = attempts
      emitCodexLivePhase({
        requestLog: effectiveRequestLog,
        requestId: res?._kinRequestId || req?._kinRequestId || null,
        patch: {
          phase: attempts > 1 ? 'retrying' : 'upstream',
          attempt_count: attempts,
          vm_id: vm.id,
          account_id: imageIdent.accountId,
          ...(imageIdent.slotCode ? { active_provider: imageIdent.slotCode } : {}),
        },
      })
      const releaseImagesObs = beginCodexHopObservability(vm.id)
      try {
        const imageOp = kind === 'edits' ? 'images_edit' : 'images_generate'
        const imageOpHeaders = {
          ...(turnMetadata ? { 'x-codex-turn-metadata': turnMetadata } : {}),
          ...extraHeaders,
        }
        const sharedImages = await trySharedCodexAccountOp({
          projectRoot,
          vm,
          op: imageOp,
          body: outboundBody,
          headers: imageOpHeaders,
          timeoutMs: CODEX_IMAGES_TIMEOUT_MS,
          routing,
          ops,
          signal: gone.signal,
        })
        last =
          sharedImages ||
          (await post({
            url: CODEX_IMAGES_URLS[kind] || CODEX_IMAGE_GENERATIONS_URL,
            timeoutMs: CODEX_IMAGES_TIMEOUT_MS,
            projectRoot,
            vm,
            body: outboundBody,
            turnMetadata,
            extraHeaders,
            fetchImpl: ops.fetchImpl,
            refresh: ops.refresh,
            userAgent: codexUserAgentOverride(routing) || undefined,
          }))
      } finally {
        releaseImagesObs()
      }
      logBag.usage_account_id = openaiUsageAccountId(last.accountId) || imageIdent.usageAccountId
      logBag.upstream_status = last.status || null
      const parsedBody = parseJson(last.text)
      const attemptResult = {
        ok: last.status >= 200 && last.status < 300,
        status: last.status,
        headers: last.headers || {},
        body: parsedBody,
        error: last.error,
        grantDead: last.grantDead,
        ...(last.upstreamSent ? { upstreamSent: last.upstreamSent } : {}),
      }
      ingestCodexHop(projectRoot, vm.id, attemptResult, Date.now(), normalizeCodexRouting(routing.codex).quota, rt)
      const imageCls = parkCodexGrantDeadIfHit(projectRoot, vm.id, attemptResult, rt)

      if (upstreamSentOf(attemptResult) === 'unknown') {
        const unknownReport = buildCodexFailureReport(attemptResult, {
          allow402Failover: true,
          failoverAny5xx: true,
        })
        await releaseActiveLeaseNow({
          outcome: unknownReport.error_class === 'timeout' ? 'timeout' : 'error',
          http_status: unknownReport.http_status || undefined,
          error_class: unknownReport.error_class,
          error_signature: unknownReport.error_signature,
          error_message: unknownReport.error_message,
        })
        break
      }

      if (!imageCls?.failoverable) {
        await rt.commitLease(activeLeaseId).catch(() => {})
        await releaseActiveLeaseNow({ outcome: 'ok', http_status: last.status || 200 })
        break
      }

      const failureReport = buildCodexFailureReport(attemptResult, {
        allow402Failover: true,
        failoverAny5xx: true,
      })
      if (attempts > maxSwitches) {
        await releaseActiveLeaseNow({
          outcome: failureReport.error_class === 'timeout' ? 'timeout' : 'error',
          http_status: failureReport.http_status || undefined,
          error_class: failureReport.error_class,
          error_signature: failureReport.error_signature,
          error_message: failureReport.error_message,
          retry_after_sec: failureReport.retry_after_sec,
        })
        break
      }

      const prevLeaseId = activeLeaseId
      activeLeaseId = null
      try {
        const sw = await rt.switchNode(
          {
            release_lease_id: prevLeaseId,
            failure: failureReport,
            next_attempt: {
              ...baseAcquireParams,
              attemptNo: attempts + 1,
              excludeNodes: [...excludedNodeKeys],
            },
          },
          { signal: gone.signal },
        )
        recordCodexAttemptError(effectiveLifecycleTracker, vm.id, failureReport?.http_status || last?.status || 0)
        activeLeaseId = sw.lease_id
        activeVmId = String(sw.selected_node?.node_id || '')
      } catch (switchErr) {
        if (isAbortErr(switchErr, gone.signal)) {
          logBag.final_state = 'cancelled'
          return
        }
        if (
          switchErr instanceof SchedulerUnavailableError ||
          switchErr?.code === 'scheduler_unavailable' ||
          (switchErr instanceof SchedulerApiError && (switchErr.code === 'poison_abort' || switchErr.status === 422))
        ) {
          return respondCodexSchedulerError({ res, json, stats, logBag, err: switchErr })
        }
        break
      }
    }
  } finally {
    if (activeLeaseId) {
      await releaseActiveLeaseNow({ outcome: gone.signal.aborted ? 'aborted' : 'error' })
    }
    gone.settle()
  }

  return sendCodexEndpointResponse({
    req,
    res,
    json,
    reject,
    stats,
    logBag,
    gone,
    redaction,
    recordFinal400,
    last,
    routeLabel: 'images',
  })
}
