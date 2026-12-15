import { createResponsesOutputCollector } from './responses-output.mjs'
import {
  DEFAULT_GEMINI_IMAGE_MODEL,
  canonicalizeGeminiImageModel,
  isGeminiDedicatedImageModel,
  normalizeGeminiImageOutboundBody,
} from './handle-images.mjs'
import {
  createGeminiInferenceEvidence,
  inferenceEvidenceBinding,
  completedInferenceEvidence,
} from './inference-evidence.mjs'
import { apiKeyGateDetails } from '../admin/api-keys.mjs'
import { getCacheRuntime } from '../cache/index.mjs'
import crypto from 'node:crypto'
import { setTimeout as sleep } from 'node:timers/promises'
import {
  FULL_GEMINI_CAPABILITIES,
  NATIVE_TUI_CAPABILITIES,
  buildGeminiRequest,
  createGeminiCollector,
  createGeminiEventDecoder,
  createGeminiRestoreTransform,
  createSseFrameSplitter,
  diagnosticToolName,
  geminiToolNameFromCall,
  mergeRawUsage,
  normalizeGeminiUsage,
  parseGeminiSseFrame,
  parseInboundToGemini,
  restoreAgyBridgeToolArgs,
  validateAntigravityTargetAdmission,
} from '../protocol/gemini-convert.mjs'
import {
  materializeGeminiInboundRemoteImages,
  normalizeInlineImageDataUrl,
} from '../protocol/remote-image-materialize.mjs'
import { resolveEffectiveAgyAcpPolicy } from './agy-acp-spec.mjs'
import {
  canonicalizeInboundForAntigravity,
  clientDeclaredAgyBridgeParam,
  normalizeCragGeminiPersonaPreset,
  normalizeGeminiOutboundPrompt,
  responsesToolIdentity,
} from './prompt-normalizer.mjs'
import { confirmSanitizerPrefix } from '../protocol/sanitizer-prefix-cache.mjs'
import {
  createToolIdOwnerTracker,
  deriveAccountToolIdKey,
  unmapToolUseIdFromAccount,
} from '../identity/tool-id-mapping.mjs'
import {
  hasForeignMultiProtocolToolIds,
  resetInboundRequestFeaturesForFailover,
  unmapMultiProtocolSseFrame,
} from '../identity/session-switch-purify.mjs'
import { createStreamTiming } from '../protocol/stream-timing.mjs'
import {
  buildGeminiPublicModelEntry,
  clampEffortToSupported,
  getGeminiModelPolicy,
  getGeminiPolicyAliasMap,
  isAntigravityPolicyModelId,
  isGeminiCatalogModelEnabled,
  isGeminiModelEnabled,
  resolveGeminiDefaultEffort,
  resolveGeminiModelFormatProfile,
  resolveGeminiPolicyEntry,
  thinkingBudgetFromEffort,
} from '../protocol/gemini-model-policy.mjs'
import {
  classifyAntigravityModel,
  collapseAntigravityModels,
  indexAccountModelCatalog,
  isBlockedUpstreamGeminiModel,
  quotaGroupForModel,
  resolveGeminiModelAlias,
  resolveUpstreamModel,
  sortEfforts,
} from './model-catalog.mjs'
import {
  SESSION_CONFLICT_WORKER_CODES,
  classifyUpstream403,
  createDirectCragClient,
  extractCragErrorFields,
  mapCragWorkerError,
  prepareDirectNativeTurnBody,
  resolveTargetAcpCapabilities,
  targetSupportsAcpAdmission,
  targetSupportsAcpCustomAgent,
  targetSupportsCleanAcpText,
  targetSupportsProviderResult,
  targetSupportsWireProtocol,
} from './direct-client.mjs'
import { TRANSIENT_HOST_CONNECT_CODES } from './host-client.mjs'
import { projectGeminiQuotaAccount } from './quota-admission.mjs'
import { callGeminiHost, callGeminiHostStream } from './routes.mjs'
import { DEFAULT_GEMINI_ROUTING, normalizeGeminiRouting, resolveMaterializeRemoteImages } from './routing-config.mjs'
import {
  DEFAULT_GEMINI_WEIGHT,
  geminiAccountBlockingErrorReason,
  isTransientUnschedulableReason,
  normalizeGoogleUpstreamReason,
  safeGoogleAppealUrl,
  safeGoogleValidationUrl,
} from './slot-prefs.mjs'
import {
  GEMINI_HOST_RESOURCE_MESSAGES,
  GEMINI_LICENSE_MESSAGES,
  RECOVERABLE_GEMINI_SEAT_CODES,
} from './subscription.mjs'
import { PLATFORM_SCOPE, geminiEnvMatchesOwnerScope } from '../admin/resource-owner.mjs'
import { CLIENT_POOL_BUSY_MESSAGE, sanitizeErrorDetailsForLog } from '../core/errors.mjs'
import { AttemptCoordinator } from '../pool/unit-decision.mjs'
import {
  FAILOVER_ERRORS,
  NON_RETRYABLE_GEMINI_CODES,
  buildGeminiFailureReport,
  classifyGeminiFailure,
  isGeminiContextOverflowFailure,
  isGeminiMaintenanceRecoveryFailure,
  isIndividualQuotaReachedFailure,
  isLocalBridgeDisconnectFailure,
  isLocalGeminiFailure,
  isLocalToolContractFailure,
  isTargetedGeminiQuotaPauseFailure,
  isTransientSameAccountRetryable,
  resolveGeminiCooldownScope,
  resolveGeminiErrorScope,
  shouldContinue,
  shouldInvalidateGeminiCatalog,
} from './error-policy.mjs'
import { createRepeatRateLimitGuard, isUpstreamResourceExhausted, repeatRateLimitKey } from './repeat-rate-limit.mjs'
import { createTurnGuard } from './turn-lease.mjs'
import {
  estimateGeminiInputTokens,
  isRequestScopedGeminiTimeout,
  toRequestScopedFailureReport,
  withAdaptiveFirstByteTimeout,
} from './timeout-scope.mjs'
import {
  SchedulerApiError,
  SchedulerUnavailableError,
  VIRTUAL_POOL_IDS,
  buildGeminiModelGroupQuotas,
  formatNodeKey,
  inferModelFamily,
} from '../scheduler/scheduler-runtime.mjs'
import {
  applyAutoStopPending,
  isTerminalAccountDeathReason,
  normalizeDeadSlotReapConfig,
  normalizeDeathReason,
  sanitizeAutoStop,
} from '../vm/dead-slot-reaper.mjs'

const ID = /^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$/
const MODEL = /^[a-z0-9][a-z0-9._-]{0,99}$/
const CONV_ID = /^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$/
const MAX_CONCURRENCY = 64
const DEFAULT_CONCURRENCY = 20
const STREAM_TURN_MS = 300_000
const THINKING_COMMIT_GRACE_MS = 250
const MAX_THINKING_COMMIT_GRACE_MS = 60_000
const STREAM_SILENCE_GRACE_MS = 15_000
const TOOL_CONTINUATION_TTL_MS = 30 * 60_000
const TOOL_CONTINUATION_MAX = 2048
const MAX_TRACKED_CONVERSATION_IDS = 32
const CONV_MEMORY_TTL_MS = 1800 * 1000
const CONV_MEMORY_MAX = 4096
const RESPONSE_ID_BINDING_TTL_MS = 1800 * 1000
const RESPONSE_ID_BINDING_MAX = 4096

const EFFORT_NONE_VALUES = new Set(['none', 'off', 'disabled', '0'])

function isThinkingDisabledInput(rawBody, parsedIr = null, explicitThinkingDisabled = null) {
  if (
    explicitThinkingDisabled === true ||
    parsedIr?.thinkingDisabled === true ||
    parsedIr?.thinking?.disabled === true
  ) {
    return true
  }
  if (!rawBody || typeof rawBody !== 'object') return false
  const thinkingType = typeof rawBody.thinking?.type === 'string' ? rawBody.thinking.type.trim().toLowerCase() : ''
  if (thinkingType === 'disabled') return true
  for (const val of [rawBody.output_config?.effort, rawBody.reasoning_effort, rawBody.reasoning?.effort]) {
    if (typeof val === 'string' && EFFORT_NONE_VALUES.has(val.trim().toLowerCase())) return true
  }
  const tc =
    rawBody.generationConfig?.thinkingConfig ||
    rawBody.extra_body?.google?.thinking_config ||
    rawBody.extra_body?.google?.thinkingConfig
  if (tc && typeof tc === 'object') {
    const budget = tc.thinkingBudget ?? tc.thinking_budget
    if (budget === 0) return true
    const level = tc.thinkingLevel ?? tc.thinking_level
    if (typeof level === 'string' && EFFORT_NONE_VALUES.has(level.trim().toLowerCase())) return true
  }
  return false
}

export function shouldUseGeminiWireForImageOutput({
  target,
  supportsGeminiWire,
  inboundProtocol,
  passthroughInput,
  resolved,
  parsedIr,
}) {
  if (target !== 'antigravity' || !supportsGeminiWire) return false
  if (inboundProtocol !== 'openai-responses' && inboundProtocol !== 'openai-chat') return false
  if (isGeminiDedicatedImageModel(resolved?.upstreamModel) || isGeminiDedicatedImageModel(resolved?.publicId)) {
    return true
  }
  if (
    Array.isArray(passthroughInput?.tools) &&
    passthroughInput.tools.some((t) => t && typeof t === 'object' && t.type === 'image_generation')
  ) {
    return true
  }
  if (
    Array.isArray(parsedIr?.generationConfig?.responseModalities) &&
    parsedIr.generationConfig.responseModalities.some((m) => String(m || '').toUpperCase() === 'IMAGE')
  ) {
    return true
  }
  return false
}

function hasBodyExplicitThinkingOrEffort(outboundBody, wireProtocol, parsedIr = null) {
  const body = outboundBody && typeof outboundBody === 'object' ? outboundBody : null
  if (!body) return false
  if (wireProtocol === 'anthropic') {
    if (typeof body.output_config?.effort === 'string' && body.output_config.effort.trim()) return true
    const thinking = body.thinking
    if (thinking && typeof thinking === 'object') {
      const type = String(thinking.type || '')
        .trim()
        .toLowerCase()
      const budget = Number(thinking.budget_tokens ?? thinking.budgetTokens)
      if (type && type !== 'adaptive') return true
      if (Number.isFinite(budget) && budget > 0) return true
      // Bare `{ type: 'adaptive' }` without `output_config.effort` allows injecting default effort.
      return false
    }
    return false
  }
  if (wireProtocol === 'openai-chat') {
    if (typeof body.reasoning_effort === 'string' && body.reasoning_effort.trim()) return true
    if (typeof body.reasoning?.effort === 'string' && body.reasoning.effort.trim()) return true
    if (typeof body.output_config?.effort === 'string' && body.output_config.effort.trim()) return true
    const rawGoogleTc = body.extra_body?.google?.thinking_config ?? body.extra_body?.google?.thinkingConfig
    if (rawGoogleTc && typeof rawGoogleTc === 'object') {
      if (
        (rawGoogleTc.thinking_level ?? rawGoogleTc.thinkingLevel) != null ||
        (rawGoogleTc.thinking_budget ?? rawGoogleTc.thinkingBudget) != null ||
        rawGoogleTc.include_thoughts === false ||
        rawGoogleTc.includeThoughts === false
      ) {
        return true
      }
    }
    const thinking = body.thinking
    if (thinking && typeof thinking === 'object') {
      const type = String(thinking.type || '')
        .trim()
        .toLowerCase()
      const budget = Number(thinking.budget_tokens ?? thinking.budgetTokens)
      if ((type && type !== 'adaptive') || (Number.isFinite(budget) && budget > 0)) return true
    }
    return false
  }
  if (wireProtocol === 'openai-responses') {
    if (typeof body.reasoning?.effort === 'string' && body.reasoning.effort.trim()) return true
    if (typeof body.reasoning_effort === 'string' && body.reasoning_effort.trim()) return true
    if (typeof body.output_config?.effort === 'string' && body.output_config.effort.trim()) return true
    return false
  }
  if (wireProtocol === 'gemini') {
    const tc = body.generationConfig?.thinkingConfig
    if (tc && typeof tc === 'object') {
      if (tc.thinkingLevel != null && String(tc.thinkingLevel).trim() !== '') return true
      if (tc.thinkingBudget != null) return true
      if (tc.includeThoughts === false) return true
    }
    if (
      parsedIr?.thinking &&
      (parsedIr.thinking.effort || parsedIr.thinking.budgetTokens != null || parsedIr.thinking.disabled)
    ) {
      return true
    }
    return false
  }
  return false
}

function injectUntieredDefaultEffort(
  outboundBody,
  { wireProtocol, resolved, thinkingDisabled = false, parsedIr = null, policy = null },
) {
  if (!outboundBody || typeof outboundBody !== 'object' || Array.isArray(outboundBody)) return outboundBody
  if (!wireProtocol || !resolved || resolved.upstreamIsTiered) return outboundBody
  const effort = typeof resolved.resolvedEffort === 'string' ? resolved.resolvedEffort.trim().toLowerCase() : ''
  if (!effort || effort === 'off' || effort === 'none' || thinkingDisabled) return outboundBody
  const profile = resolveGeminiModelFormatProfile(resolved.publicId || resolved.upstreamModel, {
    target: 'antigravity',
    policy,
  })
  if (!profile.thinking.supported) return outboundBody
  if (hasBodyExplicitThinkingOrEffort(outboundBody, wireProtocol, parsedIr)) return outboundBody

  if (wireProtocol === 'anthropic') {
    if (!profile.thinking.supports_adaptive) {
      if (!profile.thinking.supports_enabled) return outboundBody
      const budget = thinkingBudgetFromEffort(effort, {
        minBudget: Math.max(1024, profile.thinking.budget_range?.min ?? 1024),
        maxBudget: profile.thinking.budget_range?.max ?? 64000,
      })
      const prevOc =
        outboundBody.output_config &&
        typeof outboundBody.output_config === 'object' &&
        !Array.isArray(outboundBody.output_config)
          ? outboundBody.output_config
          : null
      return {
        ...outboundBody,
        ...(outboundBody.thinking === undefined ? { thinking: { type: 'enabled', budget_tokens: budget } } : {}),
        ...(profile.thinking.supports_effort ? { output_config: { ...(prevOc || {}), effort } } : {}),
      }
    }
    const prevOc =
      outboundBody.output_config &&
      typeof outboundBody.output_config === 'object' &&
      !Array.isArray(outboundBody.output_config)
        ? outboundBody.output_config
        : null
    return {
      ...outboundBody,
      ...(outboundBody.thinking === undefined ? { thinking: { type: 'adaptive' } } : {}),
      output_config: { ...(prevOc || {}), effort },
    }
  }
  if (wireProtocol === 'openai-chat') {
    return {
      ...outboundBody,
      reasoning_effort: effort,
    }
  }
  if (wireProtocol === 'openai-responses') {
    const prevReasoning =
      outboundBody.reasoning && typeof outboundBody.reasoning === 'object' && !Array.isArray(outboundBody.reasoning)
        ? outboundBody.reasoning
        : null
    return {
      ...outboundBody,
      reasoning: { ...(prevReasoning || {}), effort },
    }
  }
  if (wireProtocol === 'gemini') {
    const prevGen =
      outboundBody.generationConfig &&
      typeof outboundBody.generationConfig === 'object' &&
      !Array.isArray(outboundBody.generationConfig)
        ? outboundBody.generationConfig
        : null
    const prevTc =
      prevGen?.thinkingConfig && typeof prevGen.thinkingConfig === 'object' && !Array.isArray(prevGen.thinkingConfig)
        ? prevGen.thinkingConfig
        : null
    const tcPatch =
      profile.thinking.mode === 'budget'
        ? {
            thinkingBudget: thinkingBudgetFromEffort(effort, {
              minBudget: profile.thinking.budget_range?.min ?? 0,
              maxBudget: profile.thinking.budget_range?.max ?? 24576,
            }),
          }
        : {
            thinkingLevel:
              (profile.thinking.allowed_levels.length
                ? clampEffortToSupported(effort, profile.thinking.allowed_levels)
                : effort) || effort,
          }
    return {
      ...outboundBody,
      generationConfig: {
        ...(prevGen || {}),
        thinkingConfig: { ...(prevTc || {}), ...tcPatch },
      },
    }
  }
  return outboundBody
}

function ownerScopeKey(ownerScope) {
  if (!ownerScope || typeof ownerScope !== 'object') return 'platform'
  if (ownerScope.type === 'user' && ownerScope.userId != null) {
    const uid = String(ownerScope.userId).trim()
    if (uid) return `user:${uid}`
  }
  if (typeof ownerScope.type === 'string' && ownerScope.type) return ownerScope.type
  return 'platform'
}

function scopedConversationId({ ownerScope = null, poolId = '', apiKeyId = '', accountId = '', sessionId = '' } = {}) {
  const seed = typeof sessionId === 'string' && sessionId.trim() ? sessionId.trim() : crypto.randomUUID()
  const acct = typeof accountId === 'string' ? accountId.trim() : ''
  const scope = acct
    ? `${ownerScopeKey(ownerScope)}|${String(poolId || '')}|${String(apiKeyId || '')}|acct:${acct}|${seed}`
    : `${ownerScopeKey(ownerScope)}|${String(poolId || '')}|${String(apiKeyId || '')}|${seed}`
  return `cs_${crypto.createHash('sha256').update(scope).digest('hex').slice(0, 24)}`
}

function randomConversationId(avoidSet = null) {
  for (let i = 0; i < 8; i += 1) {
    const candidate = `cs_${crypto.randomBytes(12).toString('hex')}`
    if (!avoidSet || !avoidSet.has(candidate)) return candidate
  }
  return `cs_${crypto.randomBytes(12).toString('hex')}`
}

function nextRecoveryConversationId(baseScopedId, avoidSet = null, startEpoch = 1) {
  const base =
    typeof baseScopedId === 'string' && CONV_ID.test(baseScopedId)
      ? baseScopedId.slice(0, 116)
      : scopedConversationId({ sessionId: baseScopedId })
  let epoch = Math.max(1, Number(startEpoch) || 1)
  for (let i = 0; i < 64; i += 1) {
    const suffix = `_r${epoch}`
    const candidate = `${base.slice(0, Math.max(1, 128 - suffix.length))}${suffix}`
    if (!avoidSet || !avoidSet.has(candidate)) {
      return { conversationId: candidate, epoch }
    }
    epoch += 1
  }
  const fallback = randomConversationId(avoidSet)
  return { conversationId: fallback, epoch }
}

function normalizeConcurrency(value, fallback = DEFAULT_CONCURRENCY) {
  if (Number.isSafeInteger(value) && value >= 1 && value <= MAX_CONCURRENCY) return value
  return Number.isSafeInteger(fallback) && fallback >= 1 && fallback <= MAX_CONCURRENCY ? fallback : DEFAULT_CONCURRENCY
}

export function resolveThinkingCommitGraceMs(explicitValue) {
  if (typeof explicitValue === 'number' && Number.isFinite(explicitValue)) {
    return explicitValue < 0 ? -1 : Math.min(MAX_THINKING_COMMIT_GRACE_MS, Math.round(explicitValue))
  }
  const envRaw = process.env.KIN_GEMINI_THINKING_COMMIT_GRACE_MS
  if (typeof envRaw === 'string' && envRaw.trim() !== '') {
    const parsed = Number(envRaw.trim())
    if (Number.isFinite(parsed) && parsed >= 0) {
      return Math.min(MAX_THINKING_COMMIT_GRACE_MS, Math.round(parsed))
    }
  }
  return THINKING_COMMIT_GRACE_MS
}

const FAILURES = {
  gemini_host_unavailable: [503, 'Gemini host is not available.'],
  gemini_host_protocol_error: [502, 'Gemini host returned an unusable response.'],
  gemini_no_account: [429, CLIENT_POOL_BUSY_MESSAGE],
  gemini_pool_overloaded: [429, CLIENT_POOL_BUSY_MESSAGE],
  gemini_upstream_unavailable: [503, 'Gemini upstream service temporarily unavailable.'],
  gemini_model_unavailable: [404, 'This Gemini model is not available on an authorized account.'],
  gemini_proxy_unavailable: [503, 'The selected Gemini account has no usable proxy.'],
  gemini_proxy_calibration_mismatch: [409, 'Bound Gemini proxy calibration digest mismatch.'],
  gemini_operation_busy: [503, 'Gemini accounts are busy. Retry shortly.'],
  gemini_maintenance_draining: [503, 'Gemini host is restarting for maintenance; retry shortly.'],
  gemini_turn_state_unavailable: [503, 'Shared turn ownership could not be confirmed.'],
  gemini_cancellation_unconfirmed: [503, 'The previous turn cancellation could not be confirmed.'],
  gemini_waf_required: [503, 'Antigravity requests require prompt sanitization.'],
  gemini_oauth_required: [503, 'The selected Gemini account needs authorization again.'],
  gemini_api_key_invalid: [503, 'The selected Gemini API key is not valid.'],
  gemini_location_unsupported: [
    403,
    'Google rejected Antigravity access (403). The account may be disabled or the egress region may be unsupported; eligibility checks can still look normal—confirm with an actual conversation.',
  ],
  gemini_account_verification_required: [
    403,
    'Google requires browser account verification before this account can use Antigravity.',
  ],
  gemini_client_unsupported: [
    403,
    'Google rejected the current Antigravity client version or metadata (UNSUPPORTED_CLIENT).',
  ],
  gemini_account_ineligible: [
    403,
    'Google rejected this account as ineligible or it may be disabled (403). If upstream reason is TOS_VIOLATION, appeal with Google or use a different account; eligibility checks can still look normal—confirm with an actual conversation.',
  ],
  gemini_account_suspended: [403, 'Google suspended or disabled Antigravity access on this account (403).'],
  gemini_auth_failed: [403, 'Google rejected authentication credentials for this account (403).'],
  gemini_proxy_error: [502, 'The bound Gemini proxy could not reach Google.'],
  gemini_quota_exhausted: [429, 'The selected Gemini account quota is exhausted.'],
  gemini_content_rejected: [
    429,
    'The request prompt was rejected by upstream content filtering (429); account quota was not exhausted.',
  ],
  gemini_inference_timeout: [504, 'The Gemini turn timed out.'],
  gemini_inference_invalid_output: [502, 'Gemini returned an unreadable response.'],
  gemini_tool_call_required: [
    502,
    'Upstream completed without a required function call (functionCallingConfig.mode=ANY / tool_choice required).',
  ],
  gemini_inference_start_failed: [503, 'Gemini could not start the turn.'],
  gemini_inference_cancelled: [499, 'The Gemini turn was cancelled.'],
  gemini_inference_output_limit: [502, 'The Gemini response exceeded the text limit.'],
  gemini_inference_tool_blocked: [400, 'This Gemini route accepts one plain-text turn and no tools.'],
  gemini_session_conflict: [
    409,
    'The outbound session cannot continue after appended input while a tool turn is still suspended.',
  ],
  gemini_inference_failed: [502, 'Upstream request failed.'],
  gemini_unsupported_turn: [
    400,
    'The selected Gemini environment does not support the requested tools, history, parameters, or media.',
  ],
  gemini_invalid_request: [400, 'Invalid Gemini request payload.'],
  conversation_not_found: [404, 'Conversation session not found or expired; resend full input history.'],
  gemini_native_tty_unavailable: [503, 'No free Linux virtual console is available for CRAGGemini.'],
  gemini_native_worker_unavailable: [503, 'The CRAGGemini native worker is unavailable.'],
  gemini_native_config_invalid: [
    503,
    'CRAGGemini rejected the host-generated worker configuration; align the host script and signed payload versions.',
  ],
  gemini_native_bridge_timeout: [503, 'The CRAGGemini TUI did not connect to its native worker in time.'],
  gemini_egress_unavailable: [503, 'Gemini egress is not available.'],
  gemini_oauth_tools_missing: [503, 'Gemini OAuth runtime tools are missing.'],
  gemini_ipv4_forwarding_unavailable: [503, 'Gemini IPv4 forwarding is not available.'],
  gemini_sandbox_apparmor_restricted: [
    503,
    'The host AppArmor policy blocks Gemini unprivileged sandboxes; run prepare-gemini or open Gemini maintenance.',
  ],
  gemini_sandbox_unavailable: [
    503,
    'The host unprivileged bwrap sandbox is unavailable; inspect Gemini maintenance and host service logs.',
  ],
  gemini_host_resource_exhausted: [503, GEMINI_HOST_RESOURCE_MESSAGES.gemini_host_resource_exhausted],
  license_required: [403, GEMINI_LICENSE_MESSAGES.license_required],
  license_expired: [403, GEMINI_LICENSE_MESSAGES.license_expired],
  license_not_yet_valid: [403, GEMINI_LICENSE_MESSAGES.license_not_yet_valid],
  license_invalid: [403, GEMINI_LICENSE_MESSAGES.license_invalid],
  license_binding_mismatch: [403, GEMINI_LICENSE_MESSAGES.license_binding_mismatch],
  license_payload_key_mismatch: [403, GEMINI_LICENSE_MESSAGES.license_payload_key_mismatch],
  license_unconfigured: [403, GEMINI_LICENSE_MESSAGES.license_unconfigured],
  gemini_subscription_sync_pending: [503, GEMINI_LICENSE_MESSAGES.gemini_subscription_sync_pending],
}

const CONTENT_OUTPUT_EVENTS = new Set(['text', 'tool_call', 'image', 'search'])

const ABNORMAL_FINISH_REASONS = new Set([
  'MALFORMED_FUNCTION_CALL',
  'UNEXPECTED_TOOL_CALL',
  'TOO_MANY_TOOL_CALLS',
  'OTHER',
])

const MAX_LOCAL_BRIDGE_DISCONNECT_ATTEMPTS = 2
const LOCAL_SOCKET_RESET_CODES = new Set(['ECONNRESET', 'EPIPE'])

/** A raw socket reset on the local host/kernel socket (no HTTP status, no error body) -> local bridge failure. */
export function localSocketResetFailure(error) {
  if (!error || typeof error !== 'object' || !LOCAL_SOCKET_RESET_CODES.has(error.code)) return null
  if (Number.isInteger(error.status) || Number.isInteger(error.upstreamStatus) || error.body != null) return null
  const err = fail(502, 'gemini_inference_failed', 'The local Gemini bridge closed the stream before it finished.')
  err.bridgeDisconnected = true
  err.localSocketReset = true
  err.localError = true
  err.workerCode = 'local_socket_reset'
  if (error.usage) err.usage = error.usage
  if (error.timing) err.timing = error.timing
  return err
}
const DEFAULT_RETRY_DEADLINE_MS = 120_000
const DEFAULT_SAME_ACCOUNT_RETRY_DELAY_MS = 500
const DEFAULT_SAME_ACCOUNT_RETRY_MAX_HOP_MS = 10_000
const DEFAULT_MAINTENANCE_RETRY_WINDOW_MS = 18_000
const DEFAULT_MAINTENANCE_RETRY_DELAYS_MS = Object.freeze([300, 500, 800, 1200, 1500])
const MAX_MAINTENANCE_RETRIES = 30

function resolveMaintenanceRetryWindowMs(explicitValue) {
  if (typeof explicitValue === 'number' && Number.isFinite(explicitValue)) {
    return Math.max(0, Math.min(30_000, Math.round(explicitValue)))
  }
  const raw = String(process.env.KIN_GEMINI_MAINTENANCE_RETRY_WINDOW_MS ?? '').trim()
  if (raw) {
    const parsed = Number(raw)
    if (Number.isFinite(parsed) && parsed >= 0) {
      return Math.max(0, Math.min(30_000, Math.round(parsed)))
    }
  }
  return DEFAULT_MAINTENANCE_RETRY_WINDOW_MS
}

function resolveInferFailureCode(errBody, statusCode) {
  const extracted = extractCragErrorFields(errBody)
  const rawCode = extracted.code
  const effectiveStatus = extracted.upstreamStatus ?? statusCode
  if (rawCode && Object.hasOwn(FAILURES, rawCode)) {
    if (
      rawCode === 'gemini_quota_exhausted' &&
      (extracted.contentRejected || parseUpstreamQuotaMeta(errBody).contentRejected)
    ) {
      return 'gemini_content_rejected'
    }
    return rawCode
  }
  const mapped = mapCragWorkerError(effectiveStatus, errBody)
  if (mapped.code === 'gemini_quota_exhausted' && parseUpstreamQuotaMeta(errBody).contentRejected) {
    return 'gemini_content_rejected'
  }
  return Object.hasOwn(FAILURES, mapped.code) ? mapped.code : 'gemini_inference_failed'
}

function buildMappedInferFailure(errBody, statusCode, headers = null) {
  const extracted = extractCragErrorFields(errBody)
  const quotaMeta = parseUpstreamQuotaMeta(errBody)
  const mapped = mapCragWorkerError(statusCode, errBody)
  if (isGeminiContextOverflowFailure(mapped)) {
    // The host may already have flattened it to a known code (gemini_inference_failed) with a 5xx
    // upstream status; keep the mapped 400 so it neither fails over nor feeds the poison guard.
    const err = fail(400, mapped.code, mapped.message)
    err.upstreamStatus = 400
    err.details = { ...mapped.details }
    if (mapped.workerCode) err.workerCode = mapped.workerCode
    err.retryable = false
    err.failoverable = false
    err.tripCircuit = false
    err.localError = true
    return err
  }
  const errCode = resolveInferFailureCode(errBody, statusCode)
  const effectiveErrStatus = extracted.upstreamStatus ?? mapped.upstreamStatus ?? statusCode
  const errMsg =
    extracted.message ||
    (typeof errBody?.message === 'string' && errBody.message) ||
    (typeof errBody?.error === 'string' && errBody.error) ||
    mapped.message ||
    FAILURES[errCode][1]
  const finalStatus =
    errCode === 'gemini_proxy_error' && effectiveErrStatus === 403
      ? 502
      : Number.isInteger(mapped.status)
        ? mapped.status
        : effectiveErrStatus || FAILURES[errCode][0]
  const err = fail(finalStatus, errCode, errMsg)
  if (mapped.workerCode) err.workerCode = mapped.workerCode
  if (mapped.details) err.details = mapped.details
  if (typeof mapped.retryable === 'boolean') err.retryable = mapped.retryable
  if (typeof mapped.failoverable === 'boolean') err.failoverable = mapped.failoverable
  if (mapped.tripCircuit === false) err.tripCircuit = false
  if (mapped.maintenanceDraining === true) err.maintenanceDraining = true
  if (mapped.proxyEdgeForbidden || (errCode === 'gemini_proxy_error' && effectiveErrStatus === 403)) {
    err.proxyEdgeForbidden = true
  }
  if (mapped.bridgeDisconnected || (errBody?.code === 'bridge_disconnected' && errBody?.upstream_status == null)) {
    err.bridgeDisconnected = true
  }
  if (mapped.cooldownFastFail === true || extracted.cooldownFastFail === true) {
    err.cooldownFastFail = true
    err.localError = true
  }
  if (
    mapped.localError === true ||
    isLocalGeminiFailure(
      {
        code: errCode,
        workerCode: mapped.workerCode,
        bridgeDisconnected: err.bridgeDisconnected,
        proxyEdgeForbidden: err.proxyEdgeForbidden,
      },
      errCode,
      effectiveErrStatus,
    )
  ) {
    err.localError = true
  }
  if (Number.isInteger(effectiveErrStatus)) err.upstreamStatus = effectiveErrStatus
  if (quotaMeta.upstreamReason || mapped.upstreamReason || extracted.upstreamReason) {
    err.upstreamReason = quotaMeta.upstreamReason || mapped.upstreamReason || extracted.upstreamReason
  }
  if (mapped.validationUrl || extracted.validationUrl) {
    err.validationUrl = mapped.validationUrl || extracted.validationUrl
  }
  if (mapped.appealUrl || extracted.appealUrl) {
    err.appealUrl = mapped.appealUrl || extracted.appealUrl
  }
  if (quotaMeta.contentRejected || extracted.contentRejected || errCode === 'gemini_content_rejected') {
    err.contentRejected = true
    err.retryable = false
    err.failoverable = false
    err.tripCircuit = false
  }
  const retryAfterMs = parseRetryAfterMs(errBody, headers) ?? mapped.retryAfterMs ?? null
  if (retryAfterMs != null) {
    err.retryAfterMs = retryAfterMs
    err.retryAfter = Math.ceil(retryAfterMs / 1000)
  }
  return err
}

function buildAttemptRequestId(baseId, attempts, hopSuffix = '') {
  const raw = String(baseId || '').trim() || `gem_${crypto.randomBytes(12).toString('hex')}`
  const attemptPart = attempts > 1 ? `_a${attempts}` : ''
  const hopPart = hopSuffix ? `_${hopSuffix}` : ''
  const suffix = `${attemptPart}${hopPart}`
  if (!suffix) return raw.slice(0, 128)
  return `${raw.slice(0, Math.max(0, 128 - suffix.length))}${suffix}`
}

const INBOUND_FEATURE_HEADER_NAMES = new Set([
  'x-request-id',
  'x-client-request-id',
  'x-session-id',
  'session_id',
  'session-id',
  'conversation_id',
  'conversation-id',
  'x-conversation-id',
  'x-thread-id',
  'x-client-name',
  'user-agent',
  'traceparent',
  'tracestate',
  'baggage',
  'x-real-ip',
  'anthropic-beta',
])

const INBOUND_FEATURE_HEADER_PREFIXES = ['x-codex-', 'x-claude-', 'x-anthropic-', 'x-stainless-', 'x-forwarded-']

function stripInboundFeatureHeaders(headers) {
  if (!headers || typeof headers !== 'object') return {}
  const out = {}
  for (const [k, v] of Object.entries(headers)) {
    const lower = String(k).toLowerCase()
    if (INBOUND_FEATURE_HEADER_NAMES.has(lower)) continue
    if (INBOUND_FEATURE_HEADER_PREFIXES.some((prefix) => lower.startsWith(prefix))) continue
    out[k] = v
  }
  return out
}

function mapStreamFailure(streamError, fallbackHttpStatus = null) {
  if (streamError?.localError === true) {
    const localCode = Object.hasOwn(FAILURES, streamError.code) ? streamError.code : 'gemini_inference_invalid_output'
    const err = fail(streamError.status || FAILURES[localCode][0], localCode, streamError.message)
    err.localError = true
    if (Number.isInteger(fallbackHttpStatus)) err.upstreamStatus = fallbackHttpStatus
    if (streamError.reason) err.upstreamReason = streamError.reason
    if (streamError.code) err.upstreamCode = streamError.code
    return err
  }
  const preferredCode =
    typeof streamError?.reason === 'string' && Object.hasOwn(FAILURES, streamError.reason)
      ? streamError.reason
      : typeof streamError?.code === 'string' && streamError.code
        ? streamError.code
        : undefined
  const basePayload =
    streamError?.rawPayload && typeof streamError.rawPayload === 'object' && !Array.isArray(streamError.rawPayload)
      ? {
          ...streamError.rawPayload,
          ...(preferredCode && Object.hasOwn(FAILURES, preferredCode) ? { code: preferredCode } : {}),
          ...(typeof streamError?.retryable === 'boolean' ? { retryable: streamError.retryable } : {}),
          ...(typeof streamError?.failoverable === 'boolean' ? { failoverable: streamError.failoverable } : {}),
          ...(typeof streamError?.worker_code === 'string' ? { worker_code: streamError.worker_code } : {}),
          ...(Number.isInteger(streamError?.upstream_status) ? { upstream_status: streamError.upstream_status } : {}),
          ...(streamError?.content_rejected === true ? { content_rejected: true } : {}),
          ...(Number.isInteger(streamError?.retry_after_ms) ? { retry_after_ms: streamError.retry_after_ms } : {}),
        }
      : {
          ...(preferredCode ? { code: preferredCode } : {}),
          ...(typeof streamError?.reason === 'string' && streamError.reason
            ? { upstream_reason: streamError.reason }
            : {}),
          ...(typeof streamError?.message === 'string' && streamError.message ? { message: streamError.message } : {}),
          ...(Number.isInteger(streamError?.upstream_status) ? { upstream_status: streamError.upstream_status } : {}),
          ...(typeof streamError?.worker_code === 'string' ? { worker_code: streamError.worker_code } : {}),
          ...(typeof streamError?.retryable === 'boolean' ? { retryable: streamError.retryable } : {}),
          ...(typeof streamError?.failoverable === 'boolean' ? { failoverable: streamError.failoverable } : {}),
          ...(streamError?.content_rejected === true ? { content_rejected: true } : {}),
          ...(Number.isInteger(streamError?.retry_after_ms) ? { retry_after_ms: streamError.retry_after_ms } : {}),
        }
  const err = buildMappedInferFailure(basePayload, streamError?.status)
  if (!Number.isInteger(err.upstreamStatus) && Number.isInteger(streamError?.status)) {
    err.upstreamStatus = streamError.status
  }
  if (!err.upstreamReason && streamError?.reason) err.upstreamReason = streamError.reason
  if (streamError?.code) err.upstreamCode = streamError.code
  return err
}

function createStreamSilenceWatchdog(response, pool = DEFAULT_GEMINI_ROUTING.pool, graceMs = STREAM_SILENCE_GRACE_MS) {
  const firstByteMs = pool?.first_byte_timeout_ms ?? DEFAULT_GEMINI_ROUTING.pool.first_byte_timeout_ms
  const idleMs = pool?.idle_timeout_ms ?? DEFAULT_GEMINI_ROUTING.pool.idle_timeout_ms
  let timer
  const arm = (timeoutMs) => {
    clearTimeout(timer)
    // Leave time for the payload to report its own deadline through the same
    // error mapper. Only silence is bounded; active streams have no time limit.
    timer = setTimeout(() => {
      response.destroy(
        mapStreamFailure({
          status: 504,
          code: 'idle_timeout',
          reason: 'idle_timeout',
          message: FAILURES.gemini_inference_timeout[1],
        }),
      )
    }, timeoutMs + graceMs)
  }
  arm(Math.max(firstByteMs, idleMs))
  return {
    activity: () => arm(idleMs),
    clear: () => clearTimeout(timer),
  }
}

function parseGoDurationMs(raw) {
  if (typeof raw !== 'string') return null
  const text = raw.trim()
  if (!text || text.length > 64) return null
  let totalMs = 0
  let pos = 0
  const re = /(\d+(?:\.\d+)?)(ms|s|m|h)/g
  for (const match of text.matchAll(re)) {
    if (match.index !== pos) return null
    pos = match.index + match[0].length
    const val = Number(match[1])
    if (!Number.isFinite(val) || val < 0) return null
    const unit = match[2]
    const factor = unit === 'ms' ? 1 : unit === 's' ? 1_000 : unit === 'm' ? 60_000 : 3_600_000
    totalMs += val * factor
  }
  if (pos !== text.length || !Number.isFinite(totalMs) || totalMs <= 0) return null
  return Math.min(3_600_000, Math.max(1, Math.ceil(totalMs)))
}

function parseUpstreamQuotaMeta(rawBody) {
  let upstreamReason =
    typeof rawBody?.upstream_reason === 'string' && rawBody.upstream_reason ? rawBody.upstream_reason : null
  const errObj = rawBody?.error && typeof rawBody.error === 'object' ? rawBody.error : rawBody
  const details = Array.isArray(errObj?.details) ? errObj.details : []
  for (const item of details) {
    if (!item || typeof item !== 'object') continue
    if (!upstreamReason && typeof item.reason === 'string' && item.reason) {
      upstreamReason = item.reason
    }
  }
  const explicitContentRejected = rawBody?.content_rejected === true || rawBody?.code === 'gemini_content_rejected'
  return { upstreamReason, contentRejected: explicitContentRejected }
}

function parseRetryAfterMs(rawBody, headers) {
  const bodyMs = Number(rawBody?.retry_after_ms ?? rawBody?.retryAfterMs)
  if (Number.isFinite(bodyMs) && bodyMs > 0) {
    return Math.min(3_600_000, Math.max(1_000, Math.round(bodyMs)))
  }
  const bodySec = Number(rawBody?.retry_after ?? rawBody?.retryAfter)
  if (Number.isFinite(bodySec) && bodySec > 0) {
    return Math.min(3_600_000, Math.max(1_000, Math.round(bodySec * 1000)))
  }
  const errObj = rawBody?.error && typeof rawBody.error === 'object' ? rawBody.error : rawBody
  const details = Array.isArray(errObj?.details) ? errObj.details : []
  let googleMs = null
  for (const item of details) {
    if (!item || typeof item !== 'object') continue
    const rd = parseGoDurationMs(item.retryDelay)
    if (rd != null) googleMs = Math.max(googleMs || 0, rd)
    const meta = item.metadata && typeof item.metadata === 'object' ? item.metadata : null
    if (meta) {
      const qd = parseGoDurationMs(meta.quotaResetDelay)
      if (qd != null) googleMs = Math.max(googleMs || 0, qd)
      if (typeof meta.quotaResetTimeStamp === 'string' && meta.quotaResetTimeStamp.trim()) {
        const parsedTs = Date.parse(meta.quotaResetTimeStamp.trim())
        if (Number.isFinite(parsedTs)) {
          const delta = parsedTs - Date.now()
          if (delta > 0) googleMs = Math.max(googleMs || 0, Math.min(3_600_000, Math.round(delta)))
        }
      }
    }
  }
  if (googleMs != null && googleMs > 0) {
    return Math.min(3_600_000, Math.max(1_000, googleMs))
  }
  const headerVal = headers?.['retry-after'] ?? headers?.['Retry-After']
  if (headerVal != null && headerVal !== '') {
    const asNum = Number(headerVal)
    if (Number.isFinite(asNum) && asNum > 0) {
      return Math.min(3_600_000, Math.max(1_000, Math.round(asNum * 1000)))
    }
    const asDur = parseGoDurationMs(String(headerVal))
    if (asDur != null) {
      return Math.min(3_600_000, Math.max(1_000, asDur))
    }
    const asDate = Date.parse(String(headerVal))
    if (Number.isFinite(asDate)) {
      const delta = asDate - Date.now()
      if (delta > 0) return Math.min(3_600_000, Math.max(1_000, Math.round(delta)))
    }
  }
  return null
}

function fail(status, code, message = FAILURES[code]?.[1] || code) {
  const error = new Error(message)
  error.status = status
  error.code = code
  return error
}

function known(error) {
  const code = error?.code
  if (typeof code === 'string' && Object.hasOwn(FAILURES, code)) {
    const [status, message] = FAILURES[code]
    const out = fail(Number.isInteger(error.status) ? error.status : status, code, error.message || message)
    if (Number.isInteger(error.upstreamStatus)) out.upstreamStatus = error.upstreamStatus
    if (Number.isFinite(error.retryAfterMs) && error.retryAfterMs > 0) out.retryAfterMs = error.retryAfterMs
    if (error.retryAfter != null) out.retryAfter = error.retryAfter
    if (typeof error.upstreamReason === 'string' && error.upstreamReason) out.upstreamReason = error.upstreamReason
    if (typeof error.validationUrl === 'string' && error.validationUrl) out.validationUrl = error.validationUrl
    if (typeof error.appealUrl === 'string' && error.appealUrl) out.appealUrl = error.appealUrl
    if (error.explain) out.explain = error.explain
    if (error.localError === true) out.localError = true
    if (error.cooldownFastFail === true) out.cooldownFastFail = true
    if (error.contentRejected === true) out.contentRejected = true
    if (typeof error.workerCode === 'string' && error.workerCode) out.workerCode = error.workerCode
    if (typeof error.upstreamCode === 'string' && error.upstreamCode) out.upstreamCode = error.upstreamCode
    if (error.bridgeDisconnected === true) out.bridgeDisconnected = true
    if (error.proxyEdgeForbidden === true) out.proxyEdgeForbidden = true
    if (typeof error.retryable === 'boolean') out.retryable = error.retryable
    if (typeof error.failoverable === 'boolean') out.failoverable = error.failoverable
    if (typeof error.tripCircuit === 'boolean') out.tripCircuit = error.tripCircuit
    if (error.timing) out.timing = error.timing
    if (error.usage) out.usage = error.usage
    if (error.details) out.details = error.details
    return out
  }
  return null
}

function accountCapabilities(environment) {
  if (Array.isArray(environment.capabilities) && environment.capabilities.length) {
    const caps = new Set(environment.capabilities.filter((cap) => typeof cap === 'string' && cap))
    if (caps.has('full_gemini_api')) {
      for (const cap of FULL_GEMINI_CAPABILITIES) caps.add(cap)
    }
    return caps
  }
  return new Set(environment.auth_method === 'api_key' ? FULL_GEMINI_CAPABILITIES : NATIVE_TUI_CAPABILITIES)
}

function parseProviderResultHeader(headers) {
  const raw = headers?.['x-kin-provider-result'] ?? headers?.['X-Kin-Provider-Result']
  if (typeof raw !== 'string' || !raw.trim() || raw.length > 16 * 1024) return null
  try {
    const parsed = JSON.parse(raw)
    return parsed && typeof parsed === 'object' && !Array.isArray(parsed) ? parsed : null
  } catch {
    return null
  }
}

// Provider metadata can arrive in the header and in multiple body frames.
// Once the worker reports failure, a later partial/success record cannot erase it.
function mergeStreamProviderResult(previous, next) {
  if (!previous) return next
  if (!next) return previous
  const merged = { ...previous, ...next }
  if (ABNORMAL_FINISH_REASONS.has(String(previous.finish_reason || '').toUpperCase())) {
    merged.finish_reason = previous.finish_reason
  }
  if (previous.usage && next.usage) merged.usage = { ...previous.usage, ...next.usage }
  for (const key of ['provider_complete', 'visible_output']) {
    if (previous[key] === false || next[key] === false) merged[key] = false
  }
  return merged
}

function providerModelFromResult(result) {
  for (const value of [result?.model, result?.reported_model, result?.model_version]) {
    if (typeof value === 'string' && value.trim()) return value.trim()
  }
  return null
}

function assertStreamCompleted({ protocolEnded, protocolInvalid = false, providerResult, localStop, timing, usage }) {
  if (
    !protocolInvalid &&
    providerResult?.provider_complete !== false &&
    (localStop || protocolEnded || providerResult?.provider_complete === true)
  )
    return
  const err = fail(
    502,
    'gemini_inference_invalid_output',
    protocolInvalid
      ? 'Upstream returned a contradictory completion marker.'
      : providerResult?.provider_complete === false
        ? 'Upstream reported an incomplete response.'
        : 'Upstream stream ended without a completion marker.',
  )
  err.upstreamReason = 'incomplete_stream'
  err.timing = timing.snapshot()
  err.usage = usage
  throw err
}

function mergePassthroughUsage(previous, incoming) {
  if (!incoming || typeof incoming !== 'object') return previous
  const merged = mergeRawUsage(previous, incoming)
  if (!merged) return previous
  if (merged.cache_read_tokens != null || merged.cache_read_input_tokens != null) {
    const cacheRead = Math.max(merged.cache_read_tokens || 0, merged.cache_read_input_tokens || 0)
    merged.cache_read_tokens = cacheRead
    merged.cache_read_input_tokens = cacheRead
  }
  merged.total_tokens =
    (merged.input_tokens || 0) +
    (merged.cache_read_tokens || 0) +
    (merged.cache_creation_input_tokens || 0) +
    (merged.output_tokens || 0)
  return merged
}

// Provider usage records may be sparse; absent counters are not zero deltas.
function overlayProviderUsage(previous, providerResult) {
  const normalized = usageFromProviderResult(providerResult)
  if (!normalized) return previous
  if (!previous) return normalized
  const raw = providerResult.usage
  const incoming = {}
  for (const key of ['input_tokens', 'output_tokens']) {
    if (raw[key] != null) incoming[key] = normalized[key]
  }
  if (raw.cache_read_input_tokens != null) {
    incoming.cache_read_tokens = normalized.cache_read_tokens
    incoming.cache_read_input_tokens = normalized.cache_read_input_tokens
  }
  if (
    (raw.cache_creation_input_tokens ??
      raw.cache_creation_tokens ??
      raw.cached_write_tokens ??
      raw.cachedWriteTokens) != null
  ) {
    incoming.cache_creation_input_tokens = normalized.cache_creation_input_tokens
  }
  if (raw.thinking_tokens != null) incoming.reasoning_tokens = normalized.reasoning_tokens
  return mergePassthroughUsage(previous, incoming)
}

function usageFromProviderResult(pr) {
  const u = pr?.usage
  if (!u || typeof u !== 'object') return null
  const input = Number.isFinite(Number(u.input_tokens)) ? Math.max(0, Number(u.input_tokens)) : 0
  const output = Number.isFinite(Number(u.output_tokens)) ? Math.max(0, Number(u.output_tokens)) : 0
  const cacheRead = Number.isFinite(Number(u.cache_read_input_tokens))
    ? Math.max(0, Number(u.cache_read_input_tokens))
    : 0
  const rawCacheWrite =
    u.cache_creation_input_tokens ?? u.cache_creation_tokens ?? u.cached_write_tokens ?? u.cachedWriteTokens
  const cacheWrite = Number.isFinite(Number(rawCacheWrite)) ? Math.max(0, Number(rawCacheWrite)) : 0
  const thinking = Number.isFinite(Number(u.thinking_tokens)) ? Math.max(0, Number(u.thinking_tokens)) : 0
  if (input === 0 && output === 0 && cacheRead === 0 && cacheWrite === 0 && thinking === 0) return null
  return {
    input_tokens: input,
    output_tokens: output,
    total_tokens: input + cacheRead + cacheWrite + output,
    cache_read_tokens: cacheRead,
    cache_read_input_tokens: cacheRead,
    cache_creation_input_tokens: cacheWrite,
    reasoning_tokens: thinking,
  }
}

function parseRawSseFrameMeta(frame) {
  const normalized = String(frame || '').replace(/\r\n/g, '\n')
  let eventName = ''
  const dataLines = []
  for (const line of normalized.split('\n')) {
    if (!line || line.startsWith(':')) continue
    const colon = line.indexOf(':')
    if (colon < 0) continue
    const field = line.slice(0, colon)
    const rawVal = line.slice(colon + 1)
    const value = rawVal.startsWith(' ') ? rawVal.slice(1) : rawVal
    if (field === 'event') eventName = value.trim()
    else if (field === 'data') dataLines.push(value)
  }
  return { eventName, dataText: dataLines.join('\n').trim() }
}

// The private provider result can arrive after message_stop. Enrich only the
// buffered final delta, never the billed output total or an upstream breakdown.
function fillAnthropicThinkingUsage(frames, thinkingTokens) {
  if (!Number.isSafeInteger(thinkingTokens) || thinkingTokens < 0) return
  for (let i = frames.length - 1; i >= 0; i--) {
    const { eventName, dataText } = parseRawSseFrameMeta(frames[i])
    if (eventName && eventName !== 'message_delta') continue
    const payload = JSON.parse(dataText)
    if ((eventName || payload.type) !== 'message_delta') continue
    const usage = payload.usage
    if (!Number.isSafeInteger(usage?.output_tokens) || thinkingTokens > usage.output_tokens) return
    if (usage.output_tokens_details?.thinking_tokens != null) return
    usage.output_tokens_details = { ...usage.output_tokens_details, thinking_tokens: thinkingTokens }

    // Keep event, id, retry and comment lines, including for multi-line JSON.
    const lines = frames[i].split('\n')
    const first = lines.findIndex((line) => line.startsWith('data:'))
    lines[first] = `data: ${JSON.stringify(payload)}`
    frames[i] = lines.filter((line, index) => index === first || !line.startsWith('data:')).join('\n')
    return
  }
}

// Native wire names are already final. Validate only this turn's declarations;
// history and normalized IR aliases must not authorize additional native calls.
function nativeToolContract(body, protocol) {
  const tools = Array.isArray(body?.tools) ? body.tools : []
  if (protocol === 'anthropic') {
    const declared = new Set()
    const addAnthropicName = (tool) => {
      if (!tool || typeof tool !== 'object' || Array.isArray(tool)) return
      const typeLower = typeof tool.type === 'string' ? tool.type.trim().toLowerCase() : ''
      if (typeLower.startsWith('advisor') || typeLower.startsWith('web_search') || typeLower.startsWith('web_fetch')) {
        return
      }
      const nm =
        typeLower === 'function' && tool.function && typeof tool.function === 'object'
          ? tool.function.name
          : tool.name ||
            (typeLower.startsWith('bash_')
              ? 'bash'
              : typeLower.startsWith('text_editor_') || typeLower === 'str_replace_editor'
                ? 'str_replace_based_edit_tool'
                : typeLower.startsWith('memory_')
                  ? 'memory'
                  : typeLower.startsWith('computer_')
                    ? 'computer'
                    : '')
      if (typeof nm === 'string' && nm) declared.add(nm)
    }
    for (const tool of tools) addAnthropicName(tool)
    if (Array.isArray(body?.messages)) {
      for (const msg of body.messages) {
        if (!msg || !Array.isArray(msg.content)) continue
        for (const block of msg.content) {
          if (!block || typeof block !== 'object') continue
          if (block.type === 'tool_addition') {
            const added = Array.isArray(block.tools)
              ? block.tools
              : block.tool_definition && typeof block.tool_definition === 'object'
                ? [block.tool_definition]
                : block.tool && typeof block.tool === 'object'
                  ? [block.tool]
                  : typeof block.name === 'string' && block.name
                    ? [block]
                    : []
            for (const t of added) addAnthropicName(t)
          } else if (block.type === 'tool_removal') {
            const removeList = [
              ...(typeof block.name === 'string' ? [block.name] : []),
              ...(typeof block.tool_name === 'string' ? [block.tool_name] : []),
              ...(Array.isArray(block.names) ? block.names : []),
              ...(Array.isArray(block.tool_names) ? block.tool_names : []),
              ...(Array.isArray(block.tools) ? block.tools.map((t) => (typeof t === 'string' ? t : t?.name)) : []),
            ]
            for (const nm of removeList) {
              if (typeof nm === 'string' && nm) declared.delete(nm)
            }
          }
        }
      }
    }
    const choice = body?.tool_choice || {}
    return {
      declared,
      allowed: choice.type === 'tool' ? new Set([choice.name]) : null,
      disabled: choice.type === 'none',
      required: declared.size > 0 && (choice.type === 'any' || choice.type === 'tool'),
    }
  }
  if (protocol === 'openai-responses') {
    const declared = new Set()
    const addResponsesTool = (tool, ns = '') => {
      if (!tool || typeof tool !== 'object' || Array.isArray(tool)) return
      if (tool.type === 'namespace' && typeof tool.name === 'string' && Array.isArray(tool.tools)) {
        const nsName = tool.name.trim()
        for (const child of tool.tools) addResponsesTool(child, nsName)
        return
      }
      if (typeof tool.type === 'string' && (tool.type.startsWith('web_search') || tool.type === 'image_generation')) {
        return
      }
      if (tool.type === 'computer_use_preview' || tool.type === 'computer') {
        declared.add('computer')
        return
      }
      if (['local_shell', 'shell', 'apply_patch', 'tool_search'].includes(tool.type)) {
        declared.add(tool.type)
        return
      }
      const rawName =
        tool.type === 'custom'
          ? String(tool.name || tool.custom?.name || '').trim()
          : String(
              (tool.type === 'function' && tool.function && typeof tool.function === 'object'
                ? tool.function.name
                : tool.name) || '',
            ).trim()
      if (!rawName) return
      declared.add(responsesToolIdentity(rawName, ns))
    }
    for (const tool of tools) addResponsesTool(tool)
    const tc = body?.tool_choice
    if (typeof tc === 'string') {
      const lower = tc.toLowerCase()
      return {
        declared,
        allowed: null,
        disabled: lower === 'none',
        required: declared.size > 0 && lower === 'required',
      }
    }
    if (tc && typeof tc === 'object' && !Array.isArray(tc)) {
      if (tc.type === 'allowed_tools') {
        const mode = String(tc.mode || 'auto').toLowerCase()
        const allowed = new Set()
        for (const item of Array.isArray(tc.tools) ? tc.tools : []) {
          if (item?.type === 'computer_use_preview') allowed.add('computer')
          else if (['local_shell', 'shell', 'apply_patch', 'computer', 'tool_search'].includes(item?.type)) {
            allowed.add(item.type)
          } else {
            const ns =
              typeof item?.namespace === 'string' && item.namespace && item.namespace !== 'functions'
                ? item.namespace
                : ''
            const nm = item?.name || item?.function?.name || item?.custom?.name || ''
            if (nm) {
              allowed.add(responsesToolIdentity(nm, ns))
            }
          }
        }
        return {
          declared,
          allowed: allowed.size > 0 ? allowed : null,
          disabled: mode === 'none',
          required: declared.size > 0 && mode === 'required',
        }
      }
      if (tc.type === 'computer_use_preview') {
        return { declared, allowed: new Set(['computer']), disabled: false, required: declared.size > 0 }
      }
      if (['local_shell', 'shell', 'apply_patch', 'computer', 'tool_search'].includes(tc.type)) {
        return { declared, allowed: new Set([tc.type]), disabled: false, required: declared.size > 0 }
      }
      const ns = typeof tc.namespace === 'string' && tc.namespace && tc.namespace !== 'functions' ? tc.namespace : ''
      const nm = tc.name || tc.function?.name || tc.custom?.name || ''
      if (nm) {
        const allowed = new Set([responsesToolIdentity(nm, ns)])
        return { declared, allowed, disabled: false, required: declared.size > 0 }
      }
      if (tc.type === 'none' || tc.type === 'required') {
        return {
          declared,
          allowed: null,
          disabled: tc.type === 'none',
          required: declared.size > 0 && tc.type === 'required',
        }
      }
    }
    return { declared, allowed: null, disabled: false, required: false }
  }
  if (protocol === 'openai-chat') {
    const declared = new Set()
    const rawList = tools.length ? tools : Array.isArray(body?.functions) ? body.functions : []
    for (const tool of rawList) {
      if (!tool || typeof tool !== 'object' || Array.isArray(tool)) continue
      if (typeof tool.type === 'string' && tool.type.startsWith('web_search')) continue
      const nm = tool.function?.name || tool.custom?.name || tool.name || ''
      if (typeof nm === 'string' && nm.trim()) declared.add(nm.trim())
    }
    const tc = body?.tool_choice ?? body?.function_call
    if (typeof tc === 'string') {
      const lower = tc.toLowerCase()
      return {
        declared,
        allowed: null,
        disabled: lower === 'none',
        required: declared.size > 0 && lower === 'required',
      }
    }
    if (tc && typeof tc === 'object' && !Array.isArray(tc)) {
      if (tc.type === 'allowed_tools') {
        const cfg = tc.allowed_tools && typeof tc.allowed_tools === 'object' ? tc.allowed_tools : tc
        const mode = String(cfg.mode || 'auto').toLowerCase()
        const allowed = new Set()
        for (const item of Array.isArray(cfg.tools) ? cfg.tools : []) {
          const nm = item?.function?.name || item?.custom?.name || item?.name || ''
          if (nm) allowed.add(nm)
        }
        return {
          declared,
          allowed: allowed.size > 0 ? allowed : null,
          disabled: mode === 'none',
          required: declared.size > 0 && mode === 'required',
        }
      }
      const nm = tc.function?.name || tc.custom?.name || tc.name || ''
      if (nm) {
        return { declared, allowed: new Set([nm]), disabled: false, required: declared.size > 0 }
      }
      if (tc.type === 'none' || tc.type === 'required' || tc.type === 'any') {
        return {
          declared,
          allowed: null,
          disabled: tc.type === 'none',
          required: declared.size > 0 && (tc.type === 'required' || tc.type === 'any'),
        }
      }
    }
    return { declared, allowed: null, disabled: false, required: false }
  }
  const declarations = tools.flatMap((tool) => {
    const functions = tool?.functionDeclarations || tool?.function_declarations
    return Array.isArray(functions) ? functions : []
  })
  const declared = new Set(declarations.map((tool) => tool?.name).filter((name) => typeof name === 'string' && name))
  const config = body?.toolConfig || body?.tool_config || {}
  const choice = config.functionCallingConfig || config.function_calling_config || {}
  const names = choice.allowedFunctionNames || choice.allowed_function_names
  return {
    declared,
    allowed: Array.isArray(names) ? new Set(names) : null,
    disabled: String(choice.mode).toUpperCase() === 'NONE',
    required: declared.size > 0 && String(choice.mode).toUpperCase() === 'ANY',
  }
}

// Native protocol completion is stricter than response normalization. Keep this
// evidence-only state private so it cannot leak through returned result spreads.
const nativeProtocolCompletion = new WeakMap()

function isLocalCancelEcho(err) {
  if (!err || typeof err !== 'object') return false
  const status = Number(err.status)
  return (
    status === 409 ||
    status === 499 ||
    /cancel/i.test(String(err.code || '')) ||
    /\bcancell?ed\b/i.test(String(err.message || ''))
  )
}

async function consumePassthroughStreamResponse(
  response,
  {
    wireProtocol,
    toolContract,
    model,
    restoreContext = null,
    toolSchemasByName = null,
    accountToolSeed = null,
    onEarlyStop = null,
    wantStream = true,
    onRawSseFrame = null,
    onLocalToolDrain = null,
    onCommit = null,
    signal,
    startedAt = null,
    now = () => Date.now(),
    thinkingCommitGraceMs = undefined,
    streamPoolPolicy,
    streamSilenceGraceMs,
  },
) {
  const timing = createStreamTiming(Number.isFinite(startedAt) ? startedAt : now())
  const headerProviderResult = parseProviderResultHeader(response.headers)
  if (response?.headers && typeof response.headers === 'object') {
    delete response.headers['x-kin-provider-result']
    delete response.headers['X-Kin-Provider-Result']
  }
  let providerResult = headerProviderResult
  let meta = headerProviderResult
    ? {
        conversationId:
          typeof headerProviderResult.conversation_id === 'string' ? headerProviderResult.conversation_id : '',
        awaitingToolResults: headerProviderResult.awaiting_tool_results === true,
        localToolDrain: headerProviderResult.local_tool_drain === true,
      }
    : null
  if (meta?.localToolDrain) onLocalToolDrain?.()
  let usage = usageFromProviderResult(headerProviderResult)
  let mergedGeminiRawUsage = null
  let providerResponseId =
    typeof headerProviderResult?.response_id === 'string' && headerProviderResult.response_id.trim()
      ? headerProviderResult.response_id.trim()
      : null
  let reportedModel = null
  // Formatted protocol frames echo the requested model even for local tool drains.
  let providerModelVersion = providerModelFromResult(headerProviderResult)
  let stopReason = 'stop'
  let finishReason = ''
  let sawFinish = false
  let protocolComplete = false
  let protocolIncomplete = false
  let anthropicStopReason = ''
  let anthropicMessageStop = false
  let anthropicStopFrame = null
  let responsesDone = false
  let chatDone = false
  let chatFinishSeen = false
  let responsesTerminal = false
  let protocolInvalid = false
  let wireAbnormalFinish = null
  let sawChunk = false
  let committed = false
  const effectiveThinkingCommitGraceMs = resolveThinkingCommitGraceMs(thinkingCommitGraceMs)
  let firstThinkingAt = null
  let thinkingFlushTimer = null
  let streamClosed = false
  let streamError = null
  let sawVisibleText = false
  let sawImage = false
  let collectedText = ''
  let collectedThinking = ''
  const toolCalls = []
  const images = []
  const pendingFrames = []
  const terminalFrames = []
  const anthropicBlocks = new Map()
  const anthropicClosedBlocks = new Set()
  let anthropicMessageId = `msg_${crypto.randomBytes(10).toString('hex')}`
  const geminiParts = []
  let geminiResponseId = `resp_${crypto.randomBytes(10).toString('hex')}`
  let responsesId = `resp_${crypto.randomBytes(10).toString('hex')}`
  let responsesObject = null
  const responsesSeenToolKeys = new Set()
  const responsesSuppressedOutputIndices = new Set()
  const responsesToolsByIdx = new Map()
  const responsesToolsById = new Map()
  const responsesToolsByCallId = new Map()
  const responsesArgumentBuffers = new Map()
  // Visible text actually forwarded per output/content index, used to complete done frames that arrive empty.
  const responsesSentText = new Map()
  const responsesTextKey = (outIdx, contentIdx) =>
    `${Number.isInteger(outIdx) ? outIdx : 0}:${Number.isInteger(contentIdx) ? contentIdx : 0}`
  const responsesOutputItems = []
  const responsesOutputCollector = createResponsesOutputCollector()
  let chatId = `chatcmpl_${crypto.randomBytes(10).toString('hex')}`
  let chatCreated = null
  const chatToolCallsByIdx = new Map()
  const chatSuppressedToolIndices = new Set()
  let chatLegacyFunction = null

  const toolSchemaFor = (toolName, namespace) => {
    if (wireProtocol === 'openai-responses') {
      const key = responsesToolIdentity(toolName, namespace)
      if (toolSchemasByName) return toolSchemasByName.get(key) || null
      for (const tool of restoreContext?.toolMap?.values() || []) {
        if (responsesToolIdentity(tool.origName || tool.name, tool.namespace) === key) return tool.schema
      }
      return null
    }
    return toolSchemasByName?.get(toolName) || restoreContext?.toolMap?.get(toolName)?.schema || null
  }
  const restoreArgs = (toolName, rawArgs, namespace) => {
    if (!rawArgs || typeof rawArgs !== 'object' || Array.isArray(rawArgs)) return rawArgs
    return restoreAgyBridgeToolArgs(rawArgs, toolSchemaFor(toolName, namespace))
  }
  const restoreJsonStr = (toolName, rawStr, namespace) => {
    if (typeof rawStr !== 'string' || !rawStr.trim()) return rawStr
    try {
      const parsed = JSON.parse(rawStr)
      if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) {
        const restored = restoreArgs(toolName, parsed, namespace)
        if (restored !== parsed) return JSON.stringify(restored)
      }
    } catch {}
    return rawStr
  }
  const stopSeqs = Array.isArray(restoreContext?.stopSequences)
    ? restoreContext.stopSequences.filter((s) => typeof s === 'string' && s.length > 0)
    : []
  const maxOutBudgetChars =
    Number.isInteger(restoreContext?.maxOutputTokens) && restoreContext.maxOutputTokens > 0
      ? restoreContext.maxOutputTokens * 4
      : 0
  const hideThinking = Boolean(restoreContext?.hideThinking)
  const thinkingDisplay = restoreContext?.thinkingDisplay || null
  const disableParallelTools = Boolean(restoreContext?.disableParallelTools)
  const includeUsage = restoreContext?.includeUsage
  const includeEncryptedReasoning = Boolean(restoreContext?.includeEncryptedReasoning)
  let enforcedStopSequence = false
  let matchedStopSeq = null
  let contentTruncated = false
  let acceptedToolCount = 0
  let sawChatUsageChunk = false
  let sawGeminiUsage = false

  const clipVisiblePiece = (piece) => {
    if (contentTruncated || !piece) return ''
    let next = piece
    if (maxOutBudgetChars > 0) {
      const remaining = maxOutBudgetChars - collectedText.length
      if (remaining <= 0) {
        contentTruncated = true
        stopReason = 'length'
        finishReason = 'MAX_TOKENS'
        onEarlyStop?.()
        return ''
      }
      if (next.length > remaining) {
        next = next.slice(0, remaining)
        contentTruncated = true
        stopReason = 'length'
        finishReason = 'MAX_TOKENS'
        onEarlyStop?.()
      }
    }
    if (stopSeqs.length > 0) {
      const combined = collectedText + next
      let bestIdx = -1
      let bestSeq = null
      for (const seq of stopSeqs) {
        const idx = combined.indexOf(seq)
        if (idx >= 0 && (bestIdx < 0 || idx < bestIdx)) {
          bestIdx = idx
          bestSeq = seq
        }
      }
      if (bestIdx >= 0) {
        const keepLen = Math.max(0, bestIdx - collectedText.length)
        next = next.slice(0, keepLen)
        contentTruncated = true
        enforcedStopSequence = true
        matchedStopSeq = bestSeq
        stopReason = 'stop_sequence'
        finishReason = 'STOP'
        onEarlyStop?.()
      }
    }
    return next
  }

  const toolFailure = (code, message, reason = null) => {
    const err = fail(502, code, message)
    err.localError = true
    if (Number.isInteger(response.statusCode)) err.upstreamStatus = response.statusCode
    if (reason) err.upstreamReason = reason
    err.timing = timing.snapshot()
    err.usage = usage
    return err
  }
  const validateToolCall = (name, rawToolName = name) => {
    const undeclared = !toolContract.declared.has(name)
    if (undeclared || toolContract.disabled || (toolContract.allowed && !toolContract.allowed.has(name))) {
      const rawName = String(rawToolName ?? '')
      const cleanName = geminiToolNameFromCall(rawName)
      const diag =
        cleanName && cleanName !== rawName
          ? `rawName=${diagnosticToolName(rawName)}, cleanName=${diagnosticToolName(cleanName)}`
          : `rawName=${diagnosticToolName(rawName)}`
      throw toolFailure(
        'gemini_inference_invalid_output',
        `Upstream returned a function call outside the current tool contract. ${diag}`,
        undeclared ? 'undeclared_tool_call' : 'disallowed_tool_call',
      )
    }
  }

  const clearThinkingFlushTimer = () => {
    if (thinkingFlushTimer !== null) {
      clearTimeout(thinkingFlushTimer)
      thinkingFlushTimer = null
    }
  }

  const flushCommit = () => {
    clearThinkingFlushTimer()
    if (!wantStream) return
    if (!committed) {
      committed = true
      const frames = pendingFrames.splice(0, pendingFrames.length)
      for (const f of frames) onRawSseFrame?.(f)
      onCommit?.()
    }
  }

  const armThinkingFlushTimer = (delayMs) => {
    if (thinkingFlushTimer !== null || streamClosed || committed || streamError || sawFinish || signal?.aborted) return
    // Keep ref-ed (never .unref()) so Node 22 never drops an active thinking flush wait;
    // deterministically cleared on commit, error, terminal frame, abort, and stream exit.
    thinkingFlushTimer = setTimeout(() => {
      thinkingFlushTimer = null
      if (streamClosed || committed || streamError || sawFinish || signal?.aborted) return
      try {
        flushCommit()
      } catch (err) {
        try {
          response.destroy(err)
        } catch {}
      }
    }, delayMs)
  }

  const pushDownstreamFrame = (frameText, { isTerminal = false, substantive = false, isThinking = false } = {}) => {
    if (!wantStream || !frameText) return
    if (isTerminal) {
      clearThinkingFlushTimer()
      terminalFrames.push(frameText)
      return
    }
    if (committed) {
      onRawSseFrame?.(frameText)
      return
    }
    pendingFrames.push(frameText)
    if (substantive) {
      flushCommit()
      return
    }
    if (isThinking && effectiveThinkingCommitGraceMs >= 0) {
      const ts = now()
      if (firstThinkingAt === null) firstThinkingAt = ts
      const elapsed = Math.max(0, ts - firstThinkingAt)
      if (elapsed >= effectiveThinkingCommitGraceMs) {
        flushCommit()
      } else {
        armThinkingFlushTimer(effectiveThinkingCommitGraceMs - elapsed)
      }
    }
  }

  const trackResponsesOutput = (action) => {
    try {
      return action()
    } catch {
      streamError ||= {
        status: 502,
        code: 'gemini_inference_invalid_output',
        message: 'Inconsistent Responses output item.',
      }
      return null
    }
  }

  const responsesToolFor = (item, outputIndex) => {
    const id = item?.id ?? item?.item_id
    const identified = responsesToolsById.get(id)
    const called = responsesToolsByCallId.get(item?.call_id)
    const indexed = responsesToolsByIdx.get(outputIndex)
    // Stream indices are stable within the stream. Terminal output is grouped
    // independently by CRAGGemini and calls this helper without an index.
    for (const expected of [identified, called, indexed]) {
      if (!expected) continue
      const conflictingId = id !== undefined && expected.id !== undefined && id !== expected.id
      const conflictingField = ['type', 'call_id', 'name'].some(
        (key) => item?.[key] !== undefined && expected[key] !== undefined && item[key] !== expected[key],
      )
      const conflictingNamespace =
        item?.namespace !== undefined &&
        responsesToolIdentity('', item.namespace) !== responsesToolIdentity('', expected.namespace)
      if (conflictingId || conflictingField || conflictingNamespace) {
        throw toolFailure('gemini_inference_invalid_output', 'Inconsistent Responses tool identity.')
      }
    }
    const known = identified || called || indexed
    if (!known) return item
    const merged = { ...item }
    let changed = false
    const fields = ['type', 'id', 'call_id']
    // Builtin call types have no function name/namespace on the wire. Their
    // synthetic contract names are only used for validation and bookkeeping.
    if (known.type === 'function_call' || known.type === 'custom_tool_call') fields.push('name', 'namespace')
    for (const key of fields) {
      if (merged[key] === undefined && known[key] !== undefined) {
        merged[key] = known[key]
        changed = true
      }
    }
    return changed ? merged : item
  }
  const responsesArgumentKey = (item, outputIndex) =>
    item?.id ? `id:${item.id}` : item?.call_id ? `call:${item.call_id}` : `index:${outputIndex}`
  const flushResponsesArguments = (item, outputIndex) => {
    item = responsesToolFor(item, outputIndex)
    const key = responsesArgumentKey(item, outputIndex)
    const buffered = responsesArgumentBuffers.get(key)
    if (!buffered) return
    responsesArgumentBuffers.delete(key)
    const rawArgs = typeof item?.arguments === 'string' ? item.arguments : buffered.arguments
    const delta = restoreJsonStr(buffered.tool.name, rawArgs, buffered.tool.namespace)
    const payload = { ...buffered.payload, delta }
    pushDownstreamFrame(
      `${buffered.eventName ? `event: ${buffered.eventName}\n` : ''}data: ${JSON.stringify(payload)}\n\n`,
      { substantive: true },
    )
  }

  const parseNativePayload = (dataText) => {
    try {
      const payload = JSON.parse(dataText)
      if (payload && typeof payload === 'object' && !Array.isArray(payload)) return payload
    } catch {}
    // Retain the first explicit failure and never expose malformed upstream data.
    streamError ||= {
      status: 502,
      code: 'gemini_inference_invalid_output',
      message: 'Invalid JSON object in upstream SSE frame.',
    }
    return null
  }

  const handleFrame = (rawFrame) => {
    const restoredRawFrame = accountToolSeed
      ? unmapMultiProtocolSseFrame(rawFrame, wireProtocol, accountToolSeed)
      : rawFrame
    const trimmedFrame = String(restoredRawFrame || '')
    if (!trimmedFrame.trim()) return
    const { eventName, dataText } = parseRawSseFrameMeta(trimmedFrame)
    if (eventName === 'kin_provider_result') {
      const parsed = parseNativePayload(dataText)
      if (!parsed) return
      providerResult = mergeStreamProviderResult(providerResult, parsed)
      providerModelVersion = providerModelFromResult(parsed) || providerModelVersion
      if (typeof parsed.response_id === 'string' && parsed.response_id.trim()) {
        providerResponseId = parsed.response_id.trim()
      }
      meta = {
        conversationId:
          typeof parsed.conversation_id === 'string' ? parsed.conversation_id : meta?.conversationId || '',
        awaitingToolResults: parsed.awaiting_tool_results === true || meta?.awaitingToolResults === true,
        localToolDrain: parsed.local_tool_drain === true || meta?.localToolDrain === true,
      }
      if (meta.localToolDrain) onLocalToolDrain?.()
      usage = overlayProviderUsage(usage, parsed)
      return
    }

    if ((!dataText || dataText === '[DONE]') && (eventName === 'error' || eventName === 'response.failed')) {
      parseNativePayload(dataText)
      return
    }

    if (wireProtocol === 'anthropic') {
      if (!dataText || dataText === '[DONE]') return
      const payload = parseNativePayload(dataText)
      if (!payload) return
      const evType = eventName || String(payload?.type || '')
      if (evType === 'error') {
        if (!streamError) {
          const extracted = extractCragErrorFields(payload)
          streamError = {
            status: extracted.upstreamStatus ?? (Number.isInteger(payload?.status) ? payload.status : 502),
            code: extracted.code || payload?.error?.code || payload?.error?.type || 'gemini_inference_failed',
            reason: extracted.upstreamReason || undefined,
            message:
              extracted.message || payload?.error?.message || payload?.message || 'Upstream Anthropic stream error',
            rawPayload: payload,
          }
        }
        return
      }
      const formatAnthFrame = (ev, obj) => `event: ${ev}\ndata: ${JSON.stringify(obj)}\n\n`
      const wireFrame = `${trimmedFrame.replace(/\r\n/g, '\n').replace(/\n*$/, '')}\n\n`
      if (evType === 'message_start') {
        timing.observe({ type: 'message_start' }, now())
        if (typeof payload?.message?.id === 'string' && payload.message.id) anthropicMessageId = payload.message.id
        if (typeof payload?.message?.model === 'string' && payload.message.model) reportedModel = payload.message.model
        if (payload?.message?.usage && typeof payload.message.usage === 'object') {
          const u = payload.message.usage
          const inTok = Number(u.input_tokens || 0)
          const outTok = Number(u.output_tokens || 0)
          const cacheTok = Number(u.cache_read_input_tokens || 0)
          const rawCacheCreate = u.cache_creation_input_tokens ?? u.cache_creation_tokens
          const cacheCreateTok =
            rawCacheCreate != null && Number.isFinite(Number(rawCacheCreate))
              ? Math.max(0, Number(rawCacheCreate))
              : null
          usage = mergePassthroughUsage(usage, {
            input_tokens: inTok,
            output_tokens: outTok,
            cache_read_tokens: cacheTok,
            cache_read_input_tokens: cacheTok,
            ...(cacheCreateTok != null ? { cache_creation_input_tokens: cacheCreateTok } : {}),
          })
        }
        pushDownstreamFrame(wireFrame)
        return
      }
      if (evType === 'content_block_start') {
        const idx = Number(payload?.index ?? 0)
        const block = payload?.content_block || {}
        if (block.type === 'tool_use') {
          validateToolCall(block.name)
          if (contentTruncated || (disableParallelTools && acceptedToolCount >= 1)) {
            anthropicBlocks.set(idx, { type: 'suppressed' })
            return
          }
          acceptedToolCount += 1
          timing.observe({ type: 'content_block_delta', delta: { type: 'text_delta', text: 'x' } }, now())
          const restoredInitial =
            block.input && typeof block.input === 'object' ? restoreArgs(block.name, block.input) : {}
          const tc = {
            kind: 'tool_call',
            id: typeof block.id === 'string' ? block.id : '',
            signedId: typeof block.id === 'string' ? block.id : '',
            name: typeof block.name === 'string' ? block.name : '',
            args: { ...restoredInitial },
            _partialJson: '',
            _bufferedDeltas: false,
          }
          toolCalls.push(tc)
          anthropicBlocks.set(idx, { type: 'tool_use', tc })
          const frameToSend =
            restoredInitial !== block.input && block.input && typeof block.input === 'object'
              ? formatAnthFrame('content_block_start', {
                  ...payload,
                  content_block: { ...block, input: restoredInitial },
                })
              : wireFrame
          pushDownstreamFrame(frameToSend, { substantive: true })
          return
        }
        if (block.type === 'thinking') {
          if (hideThinking && thinkingDisplay !== 'omitted') {
            anthropicBlocks.set(idx, { type: 'suppressed' })
            return
          }
          const initialThinking = hideThinking ? '' : String(block.thinking || '')
          anthropicBlocks.set(idx, { type: 'thinking', thinking: initialThinking, signature: '' })
          const frameToSend =
            hideThinking && block.thinking
              ? formatAnthFrame('content_block_start', {
                  ...payload,
                  content_block: { ...block, thinking: '' },
                })
              : wireFrame
          pushDownstreamFrame(frameToSend, { isThinking: true })
          return
        }
        if (block.type === 'text') {
          if (contentTruncated) {
            anthropicBlocks.set(idx, { type: 'suppressed' })
            return
          }
          const rawInitial = String(block.text || '')
          const initialText = rawInitial ? clipVisiblePiece(rawInitial) : ''
          anthropicBlocks.set(idx, { type: 'text', text: initialText })
          const frameToSend =
            initialText !== rawInitial
              ? formatAnthFrame('content_block_start', {
                  ...payload,
                  content_block: { ...block, text: initialText },
                })
              : wireFrame
          if (initialText.trim()) {
            sawVisibleText = true
            collectedText += initialText
            timing.observe({ type: 'content_block_delta', delta: { type: 'text_delta', text: 'x' } }, now())
            pushDownstreamFrame(frameToSend, { substantive: true })
          } else {
            if (initialText) collectedText += initialText
            pushDownstreamFrame(frameToSend)
          }
          return
        }
        if (block.type === 'server_tool_use' || block.type === 'web_search_tool_result') {
          anthropicBlocks.set(idx, { type: 'raw', block: { ...block }, _partialJson: '' })
          pushDownstreamFrame(wireFrame)
          return
        }
        pushDownstreamFrame(wireFrame)
        return
      }
      if (evType === 'content_block_delta') {
        const idx = Number(payload?.index ?? 0)
        const delta = payload?.delta || {}
        const tracked = anthropicBlocks.get(idx)
        if (tracked?.type === 'suppressed') return
        if (delta.type === 'text_delta' && typeof delta.text === 'string') {
          if (contentTruncated) return
          const piece = clipVisiblePiece(delta.text)
          if (!piece) return
          if (tracked && tracked.type === 'text') tracked.text += piece
          collectedText += piece
          const substantive = piece.trim().length > 0
          if (substantive) {
            sawVisibleText = true
            timing.observe({ type: 'content_block_delta', delta: { type: 'text_delta', text: 'x' } }, now())
          }
          const frameToSend =
            piece !== delta.text
              ? formatAnthFrame('content_block_delta', { ...payload, delta: { ...delta, text: piece } })
              : wireFrame
          pushDownstreamFrame(frameToSend, { substantive })
          return
        }
        if (delta.type === 'input_json_delta' && typeof delta.partial_json === 'string') {
          if (tracked?.tc) {
            tracked.tc._partialJson += delta.partial_json
            let completeParsed = null
            try {
              const p = JSON.parse(delta.partial_json)
              if (p && typeof p === 'object' && !Array.isArray(p)) completeParsed = p
            } catch {}
            if (completeParsed && !tracked.tc._bufferedDeltas) {
              const restored = restoreArgs(tracked.tc.name, completeParsed)
              if (restored !== completeParsed) {
                const newJson = JSON.stringify(restored)
                tracked.tc._partialJson = newJson
                tracked.tc.args = restored
                pushDownstreamFrame(
                  formatAnthFrame('content_block_delta', {
                    ...payload,
                    delta: { ...delta, partial_json: newJson },
                  }),
                  { substantive: true },
                )
                return
              }
            } else if (
              tracked.tc._bufferedDeltas ||
              tracked.tc._partialJson.includes('toolSummary') ||
              tracked.tc._partialJson.includes('_client_')
            ) {
              tracked.tc._bufferedDeltas = true
              return
            }
          } else if (tracked?.type === 'raw') {
            tracked._partialJson += delta.partial_json
          }
          pushDownstreamFrame(wireFrame, { substantive: Boolean(tracked?.tc) })
          return
        }
        if (delta.type === 'thinking_delta' && typeof delta.thinking === 'string') {
          collectedThinking += delta.thinking
          if (hideThinking) return
          if (tracked && tracked.type === 'thinking') tracked.thinking += delta.thinking
          timing.observe({ type: 'content_block_delta', delta: { type: 'text_delta', text: 'x' } }, now())
          pushDownstreamFrame(wireFrame, { isThinking: true })
          return
        }
        if (delta.type === 'signature_delta' && typeof delta.signature === 'string') {
          if (hideThinking && thinkingDisplay !== 'omitted') return
          if (tracked && tracked.type === 'thinking') tracked.signature += delta.signature
          pushDownstreamFrame(wireFrame, { isThinking: true })
          return
        }
        pushDownstreamFrame(wireFrame)
        return
      }
      if (evType === 'content_block_stop') {
        const idx = Number(payload?.index ?? 0)
        anthropicClosedBlocks.add(idx)
        const tracked = anthropicBlocks.get(idx)
        if (tracked?.type === 'suppressed') return
        if (tracked?.tc && tracked.tc._partialJson) {
          try {
            const parsedArgs = JSON.parse(tracked.tc._partialJson)
            if (parsedArgs && typeof parsedArgs === 'object') {
              const restored = restoreArgs(tracked.tc.name, parsedArgs)
              tracked.tc.args = restored
              if (tracked.tc._bufferedDeltas) {
                pushDownstreamFrame(
                  formatAnthFrame('content_block_delta', {
                    type: 'content_block_delta',
                    index: idx,
                    delta: { type: 'input_json_delta', partial_json: JSON.stringify(restored) },
                  }),
                  { substantive: true },
                )
              }
            }
          } catch {}
        } else if (tracked?.type === 'raw' && tracked._partialJson && tracked.block?.type === 'server_tool_use') {
          try {
            const parsedInput = JSON.parse(tracked._partialJson)
            if (parsedInput && typeof parsedInput === 'object') tracked.block.input = parsedInput
          } catch {}
        }
        pushDownstreamFrame(wireFrame)
        return
      }
      if (evType === 'message_delta') {
        let sr = payload?.delta?.stop_reason
        let frameToSend = wireFrame
        if (enforcedStopSequence) {
          sr = 'stop_sequence'
          frameToSend = formatAnthFrame('message_delta', {
            ...payload,
            delta: { ...(payload?.delta || {}), stop_reason: 'stop_sequence', stop_sequence: matchedStopSeq },
          })
        } else if (contentTruncated && stopReason === 'length') {
          sr = 'max_tokens'
          frameToSend = formatAnthFrame('message_delta', {
            ...payload,
            delta: { ...(payload?.delta || {}), stop_reason: 'max_tokens', stop_sequence: null },
          })
        }
        if (typeof sr === 'string' && sr) {
          anthropicStopReason = sr
          sawFinish = true
          stopReason =
            sr === 'tool_use'
              ? 'tool'
              : sr === 'max_tokens'
                ? 'length'
                : sr === 'refusal'
                  ? 'filter'
                  : sr === 'stop_sequence'
                    ? 'stop_sequence'
                    : 'stop'
          timing.observe({ type: 'message_delta', delta: { stop_reason: sr } }, now())
        }
        if (payload?.usage && typeof payload.usage === 'object') {
          const u = payload.usage
          const incoming = {
            output_tokens: Number(u.output_tokens || 0),
          }
          if (u.input_tokens != null) incoming.input_tokens = Number(u.input_tokens || 0)
          else if (usage?.input_tokens == null) incoming.input_tokens = 0
          if (u.cache_read_input_tokens != null) {
            const cacheTok = Number(u.cache_read_input_tokens || 0)
            incoming.cache_read_tokens = cacheTok
            incoming.cache_read_input_tokens = cacheTok
          } else if (usage?.cache_read_input_tokens == null) {
            incoming.cache_read_tokens = 0
            incoming.cache_read_input_tokens = 0
          }
          const rawCacheCreate = u.cache_creation_input_tokens ?? u.cache_creation_tokens
          if (rawCacheCreate != null && Number.isFinite(Number(rawCacheCreate))) {
            incoming.cache_creation_input_tokens = Math.max(0, Number(rawCacheCreate))
          }
          usage = mergePassthroughUsage(usage, incoming)
        }
        pushDownstreamFrame(frameToSend, { isTerminal: true })
        return
      }
      if (evType === 'message_stop') {
        anthropicMessageStop = true
        anthropicStopFrame = wireFrame
        sawFinish = true
        return
      }
      pushDownstreamFrame(wireFrame)
      return
    }

    if (wireProtocol === 'openai-responses') {
      if (!dataText) return
      if (dataText === '[DONE]') {
        responsesDone = true
        sawFinish = true
        return
      }
      const payload = parseNativePayload(dataText)
      if (!payload) return
      const evType = eventName || String(payload?.type || '')
      if (evType === 'error' || evType === 'response.failed') {
        if (!streamError) {
          const extracted = extractCragErrorFields(payload)
          const errObj = payload?.error || payload?.response?.error || {}
          streamError = {
            status: extracted.upstreamStatus ?? (Number.isInteger(payload?.status) ? payload.status : 502),
            code: extracted.code || errObj?.code || errObj?.type || 'gemini_inference_failed',
            reason: extracted.upstreamReason || undefined,
            message:
              extracted.message || errObj?.message || payload?.message || 'Upstream OpenAI Responses stream error',
            rawPayload: payload,
          }
        }
        return
      }
      const formatRespFrame = (ev, obj) =>
        eventName ? `event: ${ev}\ndata: ${JSON.stringify(obj)}\n\n` : `data: ${JSON.stringify(obj)}\n\n`
      const wireFrame = `${trimmedFrame.replace(/\r\n/g, '\n').replace(/\n*$/, '')}\n\n`
      const sanitizeResponsesItem = (item, fallbackIdx = null) => {
        if (!item || typeof item !== 'object') return { kind: 'other', item }
        item = responsesToolFor(item, fallbackIdx)
        const type = String(item.type || '')
        if (type === 'reasoning') {
          if (hideThinking && !includeEncryptedReasoning) return { kind: 'suppressed', item: null }
          if (hideThinking && includeEncryptedReasoning) {
            return { kind: 'reasoning', item: { ...item, summary: [] } }
          }
          return { kind: 'reasoning', item }
        }
        if (type === 'image_generation_call') {
          return { kind: 'image', item }
        }
        let toolName = ''
        if (type === 'function_call' || type === 'custom_tool_call') {
          toolName = typeof item.name === 'string' ? item.name : ''
        } else if (type === 'apply_patch_call') {
          toolName = 'apply_patch'
        } else if (type === 'local_shell_call') {
          toolName = 'local_shell'
        } else if (type === 'shell_call') {
          toolName = 'shell'
        } else if (type === 'computer_call') {
          toolName = 'computer'
        } else if (type === 'tool_search_call') {
          toolName = 'tool_search'
        } else {
          return { kind: 'other', item }
        }
        if (toolName) {
          const isFunc = type === 'function_call' || type === 'custom_tool_call'
          const contractName = isFunc ? responsesToolIdentity(toolName, item.namespace) : toolName
          const displayName =
            isFunc && item.namespace && item.namespace !== 'functions' ? `${item.namespace}.${toolName}` : toolName
          validateToolCall(contractName, displayName)
        }
        const dedupeKey =
          (typeof item.call_id === 'string' && item.call_id) ||
          (typeof item.id === 'string' && item.id) ||
          `${type}:${fallbackIdx ?? toolCalls.length}`
        const isNew = !responsesSeenToolKeys.has(dedupeKey)
        if (isNew && (contentTruncated || (disableParallelTools && acceptedToolCount >= 1))) {
          if (Number.isInteger(fallbackIdx)) responsesSuppressedOutputIndices.add(fallbackIdx)
          return { kind: 'suppressed', item: null }
        }
        if (Number.isInteger(fallbackIdx) && responsesSuppressedOutputIndices.has(fallbackIdx)) {
          return { kind: 'suppressed', item: null }
        }
        if (toolName) {
          const identity = {
            type,
            id: item.id,
            call_id: item.call_id,
            name: toolName,
            namespace: item.namespace,
          }
          if (Number.isInteger(fallbackIdx)) responsesToolsByIdx.set(fallbackIdx, identity)
          if (item.id) responsesToolsById.set(item.id, identity)
          if (item.call_id) responsesToolsByCallId.set(item.call_id, identity)
        }
        let nextItem = item
        let parsedArgs = {}
        if (typeof item.arguments === 'string' && item.arguments.trim()) {
          const restoredStr = restoreJsonStr(toolName, item.arguments, item.namespace)
          if (restoredStr !== item.arguments) nextItem = { ...nextItem, arguments: restoredStr }
          try {
            const parsed = JSON.parse(restoredStr)
            if (parsed && typeof parsed === 'object') parsedArgs = parsed
          } catch {}
        } else if (item.operation && typeof item.operation === 'object') {
          parsedArgs = item.operation
        } else if (item.action && typeof item.action === 'object') {
          parsedArgs = item.action
        } else if (typeof item.input === 'string') {
          parsedArgs = { input: item.input }
        }
        if (isNew) {
          responsesSeenToolKeys.add(dedupeKey)
          acceptedToolCount += 1
          toolCalls.push({
            kind: 'tool_call',
            id: typeof item.call_id === 'string' ? item.call_id : typeof item.id === 'string' ? item.id : '',
            signedId: typeof item.call_id === 'string' ? item.call_id : typeof item.id === 'string' ? item.id : '',
            name: toolName,
            ...(item.namespace ? { namespace: item.namespace } : {}),
            args: parsedArgs,
          })
        } else {
          const existing = toolCalls.find((tc) => tc.id === (item.call_id || item.id))
          if (existing && Object.keys(parsedArgs).length > 0) existing.args = parsedArgs
        }
        return { kind: 'tool', item: nextItem }
      }

      if (evType === 'response.created' || evType === 'response.in_progress') {
        timing.observe({ type: 'message_start' }, now())
        if (typeof payload?.response?.id === 'string' && payload.response.id) responsesId = payload.response.id
        if (typeof payload?.response?.model === 'string' && payload.response.model) {
          reportedModel = payload.response.model
        }
        pushDownstreamFrame(wireFrame)
        return
      }
      if (evType === 'response.output_text.delta') {
        if (contentTruncated) return
        const rawDelta = typeof payload?.delta === 'string' ? payload.delta : ''
        const delta = clipVisiblePiece(rawDelta)
        if (!delta) return
        collectedText += delta
        const textKey = responsesTextKey(payload?.output_index, payload?.content_index)
        responsesSentText.set(textKey, (responsesSentText.get(textKey) || '') + delta)
        trackResponsesOutput(() => responsesOutputCollector.text(payload, delta))
        const substantive = delta.trim().length > 0
        if (substantive) {
          sawVisibleText = true
          timing.observe({ type: 'content_block_delta', delta: { type: 'text_delta', text: 'x' } }, now())
        }
        const frameToSend = delta !== rawDelta ? formatRespFrame(evType, { ...payload, delta }) : wireFrame
        pushDownstreamFrame(frameToSend, { substantive })
        return
      }
      if (evType === 'response.output_text.done') {
        const rawDone = typeof payload?.text === 'string' ? payload.text : ''
        const doneText = contentTruncated ? collectedText : rawDone
        if (doneText) responsesSentText.set(responsesTextKey(payload?.output_index, payload?.content_index), doneText)
        trackResponsesOutput(() => responsesOutputCollector.text(payload, doneText, true))
        if (doneText.trim()) {
          sawVisibleText = true
          if (!collectedText) collectedText = doneText
          timing.observe({ type: 'content_block_delta', delta: { type: 'text_delta', text: 'x' } }, now())
        }
        const frameToSend = doneText !== rawDone ? formatRespFrame(evType, { ...payload, text: doneText }) : wireFrame
        pushDownstreamFrame(frameToSend, { substantive: doneText.trim().length > 0 })
        return
      }
      if (evType === 'response.content_part.done') {
        // A done frame that carries no text for a part we already streamed would make clients that
        // trust it overwrite the visible reply with an empty string.
        const sentText = responsesSentText.get(responsesTextKey(payload?.output_index, payload?.content_index))
        const part = payload?.part
        const partIsText =
          part == null || (typeof part === 'object' && (part.type == null || part.type === 'output_text'))
        if (sentText && partIsText && !(typeof part?.text === 'string' && part.text !== '')) {
          const filled = {
            annotations: [],
            ...(part && typeof part === 'object' ? part : {}),
            type: 'output_text',
            text: sentText,
          }
          pushDownstreamFrame(formatRespFrame(evType, { ...payload, part: filled }))
          return
        }
        pushDownstreamFrame(wireFrame)
        return
      }
      if (
        evType === 'response.reasoning_summary_text.delta' ||
        evType === 'response.reasoning_text.delta' ||
        evType === 'response.reasoning_summary_text.done' ||
        evType === 'response.reasoning_text.done' ||
        evType === 'response.reasoning_summary_part.added' ||
        evType === 'response.reasoning_summary_part.done'
      ) {
        if (typeof payload?.delta === 'string') collectedThinking += payload.delta
        if (hideThinking) return
        timing.observe({ type: 'content_block_delta', delta: { type: 'text_delta', text: 'x' } }, now())
        pushDownstreamFrame(wireFrame, { isThinking: true })
        return
      }
      if (
        evType === 'response.function_call_arguments.delta' ||
        evType === 'response.function_call_arguments.done' ||
        evType === 'response.custom_tool_call_input.delta' ||
        evType === 'response.custom_tool_call_input.done'
      ) {
        const outIdx = payload?.output_index
        if (Number.isInteger(outIdx) && responsesSuppressedOutputIndices.has(outIdx)) return
        let frameToSend = wireFrame
        const field = evType.startsWith('response.function_call_arguments') ? 'arguments' : 'input'
        const done = evType.endsWith('.done')
        const piece = done ? payload?.[field] : payload?.delta
        let tracked = null
        if (typeof piece === 'string') {
          tracked = trackResponsesOutput(() => responsesOutputCollector.arguments(payload, field, piece, done))
          if (tracked) sanitizeResponsesItem(tracked, outIdx)
        }
        const tool = tracked || (Number.isInteger(outIdx) ? responsesToolsByIdx.get(outIdx) : null)
        if (
          field === 'arguments' &&
          !done &&
          typeof piece === 'string' &&
          tool?.name &&
          clientDeclaredAgyBridgeParam(toolSchemaFor(tool.name, tool.namespace), 'toolSummary')
        ) {
          // A property name can span arbitrary SSE fragments. Keep the complete
          // tool identity and restore once before emitting any argument bytes.
          const key = responsesArgumentKey(tool, outIdx)
          const previous = responsesArgumentBuffers.get(key)
          responsesArgumentBuffers.set(key, {
            tool,
            arguments: tracked?.arguments ?? (previous?.arguments || '') + piece,
            outputIndex: outIdx,
            payload: previous?.payload || payload,
            eventName: previous?.eventName ?? eventName,
          })
          timing.observe({ type: 'content_block_delta', delta: { type: 'text_delta', text: 'x' } }, now())
          return
        }
        if (
          evType === 'response.function_call_arguments.done' &&
          typeof payload?.arguments === 'string' &&
          tool?.name
        ) {
          flushResponsesArguments({ ...tool, arguments: payload.arguments }, outIdx)
          const restoredArgs = restoreJsonStr(tool.name, payload.arguments, tool.namespace)
          if (restoredArgs !== payload.arguments) {
            frameToSend = formatRespFrame(evType, { ...payload, arguments: restoredArgs })
          }
        } else if (
          evType === 'response.function_call_arguments.delta' &&
          typeof payload?.delta === 'string' &&
          tool?.name
        ) {
          const restoredDelta = restoreJsonStr(tool.name, payload.delta, tool.namespace)
          if (restoredDelta !== payload.delta) {
            frameToSend = formatRespFrame(evType, { ...payload, delta: restoredDelta })
          }
        }
        timing.observe({ type: 'content_block_delta', delta: { type: 'text_delta', text: 'x' } }, now())
        pushDownstreamFrame(frameToSend, { substantive: true })
        return
      }
      if (evType === 'response.output_item.added') {
        const outIdx = Number.isInteger(payload?.output_index) ? payload.output_index : null
        const res = sanitizeResponsesItem(payload?.item, outIdx)
        if (res.kind === 'suppressed') return
        if (contentTruncated && payload?.item?.type === 'message') {
          if (outIdx != null) responsesSuppressedOutputIndices.add(outIdx)
          return
        }
        trackResponsesOutput(() => responsesOutputCollector.record(res.item, outIdx))
        const frameToSend =
          res.item !== payload?.item ? formatRespFrame(evType, { ...payload, item: res.item }) : wireFrame
        if (res.kind === 'reasoning') {
          pushDownstreamFrame(frameToSend, { isThinking: true })
          return
        }
        if (res.kind === 'tool') {
          timing.observe({ type: 'content_block_delta', delta: { type: 'text_delta', text: 'x' } }, now())
          pushDownstreamFrame(frameToSend, { substantive: true })
          return
        }
        if (res.kind === 'image') {
          const hasResult = typeof res.item?.result === 'string' && res.item.result.trim().length > 0
          if (hasResult) {
            sawImage = true
            timing.observe({ type: 'content_block_delta', delta: { type: 'text_delta', text: 'x' } }, now())
          }
          pushDownstreamFrame(frameToSend, { substantive: hasResult })
          return
        }
        pushDownstreamFrame(frameToSend)
        return
      }
      if (evType === 'response.output_item.done') {
        const outIdx = Number.isInteger(payload?.output_index) ? payload.output_index : null
        if (outIdx != null && responsesSuppressedOutputIndices.has(outIdx)) return
        flushResponsesArguments(payload?.item, outIdx)
        const res = sanitizeResponsesItem(payload?.item, outIdx)
        if (res.kind === 'suppressed') return
        let item = res.item
        if (contentTruncated && item?.type === 'message' && Array.isArray(item.content)) {
          item = {
            ...item,
            content: item.content.map((p) => (typeof p?.text === 'string' ? { ...p, text: collectedText } : p)),
          }
        }
        if (item?.type === 'message' && outIdx != null) {
          const content = Array.isArray(item.content) ? item.content : []
          let nextContent = content
          for (const [key, sentText] of responsesSentText) {
            const [keyOut, keyContent] = key.split(':').map(Number)
            if (keyOut !== outIdx || !sentText) continue
            const existing = nextContent[keyContent]
            const existingIsText =
              existing == null ||
              (typeof existing === 'object' && (existing.type == null || existing.type === 'output_text'))
            if (!existingIsText || (typeof existing?.text === 'string' && existing.text !== '')) continue
            if (nextContent === content) nextContent = content.slice()
            while (nextContent.length < keyContent) nextContent.push(undefined)
            nextContent[keyContent] = { annotations: [], ...(existing || {}), type: 'output_text', text: sentText }
          }
          if (nextContent !== content)
            item = {
              ...item,
              content: nextContent.map((part) => part ?? { type: 'output_text', text: '', annotations: [] }),
            }
        }
        if (
          item &&
          typeof item === 'object' &&
          trackResponsesOutput(() => responsesOutputCollector.record(item, outIdx, true)) === false
        )
          responsesOutputItems.push(item)
        const frameToSend = item !== payload?.item ? formatRespFrame(evType, { ...payload, item }) : wireFrame
        if (res.kind === 'reasoning') {
          pushDownstreamFrame(frameToSend, { isThinking: true })
          return
        }
        if (res.kind === 'tool') {
          timing.observe({ type: 'content_block_delta', delta: { type: 'text_delta', text: 'x' } }, now())
          pushDownstreamFrame(frameToSend, { substantive: true })
          return
        }
        if (res.kind === 'image') {
          const hasResult = typeof item?.result === 'string' && item.result.trim().length > 0
          if (hasResult) {
            sawImage = true
            timing.observe({ type: 'content_block_delta', delta: { type: 'text_delta', text: 'x' } }, now())
          }
          pushDownstreamFrame(frameToSend, { substantive: hasResult })
          return
        }
        let itemHasText = false
        if (item?.type === 'message' && Array.isArray(item.content)) {
          for (const part of item.content) {
            if (typeof part?.text === 'string' && part.text.trim()) {
              itemHasText = true
              sawVisibleText = true
              if (!collectedText) collectedText += part.text
            }
          }
        }
        pushDownstreamFrame(frameToSend, { substantive: itemHasText })
        return
      }
      if (evType === 'response.completed' || evType === 'response.incomplete') {
        sawFinish = true
        let resp = payload?.response
        const validTerminal =
          (evType === 'response.completed' && resp?.status === 'completed') ||
          (evType === 'response.incomplete' && resp?.status === 'incomplete')
        protocolInvalid ||= !validTerminal
        let terminalEvent = evType
        let frameToSend = wireFrame
        if (resp && typeof resp === 'object') {
          let respChanged = false
          if (validTerminal && contentTruncated) {
            if (enforcedStopSequence) {
              terminalEvent = 'response.completed'
              resp = { ...resp, status: 'completed', incomplete_details: null }
            } else if (stopReason === 'length') {
              terminalEvent = 'response.incomplete'
              resp = { ...resp, status: 'incomplete', incomplete_details: { reason: 'max_output_tokens' } }
            }
            respChanged = true
          }
          if (Array.isArray(resp.output)) {
            const nextOut = []
            for (let i = 0; i < resp.output.length; i += 1) {
              const rawIt = resp.output[i]
              // Final output positions need not equal streamed output_index:
              // text is grouped before tools, and hidden reasoning can appear
              // only here. Match stable item/call IDs without reusing indices.
              flushResponsesArguments(rawIt, null)
              const res = sanitizeResponsesItem(rawIt)
              if (res.kind === 'suppressed') {
                respChanged = true
                continue
              }
              let it = res.item
              if (it !== rawIt) respChanged = true
              if (it?.type === 'image_generation_call' && typeof it.result === 'string' && it.result.trim()) {
                sawImage = true
              }
              if (it?.type === 'message' && Array.isArray(it.content)) {
                if (contentTruncated) {
                  it = {
                    ...it,
                    content: it.content.map((p) => (typeof p?.text === 'string' ? { ...p, text: collectedText } : p)),
                  }
                  respChanged = true
                }
                for (const part of it.content) {
                  if (typeof part?.text === 'string' && part.text.trim()) {
                    sawVisibleText = true
                    if (!collectedText) collectedText += part.text
                  }
                }
              }
              nextOut.push(it)
            }
            if (respChanged) resp = { ...resp, output: nextOut }
          }
          if (contentTruncated && typeof resp.output_text === 'string' && resp.output_text !== collectedText) {
            resp = { ...resp, output_text: collectedText }
            respChanged = true
          }
          if (respChanged) {
            frameToSend = formatRespFrame(terminalEvent, { ...payload, type: terminalEvent, response: resp })
          }
          responsesObject = resp
          if (typeof resp.id === 'string' && resp.id) responsesId = resp.id
          if (typeof resp.model === 'string' && resp.model) reportedModel = resp.model
          if (resp.usage && typeof resp.usage === 'object') {
            const u = resp.usage
            const rawIn = Number(u.input_tokens || 0)
            const cached = Number(u.input_tokens_details?.cached_tokens ?? u.cache_read_input_tokens ?? 0)
            const rawCacheWrite =
              u.input_tokens_details?.cache_write_tokens ??
              u.input_tokens_details?.cache_creation_tokens ??
              u.cache_write_tokens ??
              u.cache_creation_tokens ??
              u.cache_creation_input_tokens
            const cacheWrite =
              rawCacheWrite != null && Number.isFinite(Number(rawCacheWrite))
                ? Math.max(0, Number(rawCacheWrite))
                : null
            const hasInclusiveInput =
              u.cache_creation_input_tokens == null &&
              u.cache_read_input_tokens == null &&
              (u.input_tokens_details != null || u.cache_write_tokens != null || u.cache_creation_tokens != null)
            const uncachedIn = hasInclusiveInput
              ? Math.max(0, rawIn - cached - (cacheWrite ?? 0))
              : u.input_tokens_details?.cached_tokens != null
                ? Math.max(0, rawIn - cached)
                : rawIn
            const outTok = Number(u.output_tokens || 0)
            const thinkTok = Number(u.output_tokens_details?.reasoning_tokens ?? 0)
            usage = mergePassthroughUsage(usage, {
              input_tokens: uncachedIn,
              output_tokens: outTok,
              cache_read_tokens: cached,
              cache_read_input_tokens: cached,
              ...(cacheWrite != null ? { cache_creation_input_tokens: cacheWrite } : {}),
              reasoning_tokens: thinkTok,
            })
          }
          const incReason = String(resp.incomplete_details?.reason || '').toLowerCase()
          if (!enforcedStopSequence && contentTruncated && stopReason === 'length') {
            finishReason = 'MAX_TOKENS'
          } else if (terminalEvent === 'response.incomplete' && incReason === 'max_output_tokens') {
            stopReason = 'length'
            finishReason = 'MAX_TOKENS'
          } else if (terminalEvent === 'response.incomplete' && incReason === 'content_filter') {
            stopReason = 'filter'
            finishReason = 'SAFETY'
          } else if (!enforcedStopSequence) {
            stopReason = toolCalls.length > 0 ? 'tool' : 'stop'
            finishReason = 'STOP'
          }
          timing.observe({ type: 'message_delta', delta: { stop_reason: stopReason } }, now())
        }
        responsesTerminal =
          (terminalEvent === 'response.completed' && resp?.status === 'completed') ||
          (terminalEvent === 'response.incomplete' && resp?.status === 'incomplete')
        protocolComplete = terminalEvent === 'response.completed' && resp?.status === 'completed'
        protocolIncomplete ||= !protocolComplete
        pushDownstreamFrame(frameToSend, { isTerminal: true })
        return
      }
      pushDownstreamFrame(wireFrame)
      return
    }

    if (wireProtocol === 'openai-chat') {
      if (!dataText) return
      if (dataText === '[DONE]') {
        chatDone = true
        sawFinish = true
        if (includeUsage === true && !sawChatUsageChunk && usage) {
          const pTok = (usage.input_tokens || 0) + (usage.cache_read_tokens || 0)
          const cTok = usage.output_tokens || 0
          const synthUsageChunk = {
            id: chatId,
            object: 'chat.completion.chunk',
            created: chatCreated || Math.floor(now() / 1000),
            model: reportedModel || model,
            choices: [],
            usage: {
              prompt_tokens: pTok,
              completion_tokens: cTok,
              total_tokens: pTok + cTok,
              ...(usage.cache_read_tokens ? { prompt_tokens_details: { cached_tokens: usage.cache_read_tokens } } : {}),
              ...(usage.reasoning_tokens
                ? { completion_tokens_details: { reasoning_tokens: usage.reasoning_tokens } }
                : {}),
            },
          }
          sawChatUsageChunk = true
          pushDownstreamFrame(`data: ${JSON.stringify(synthUsageChunk)}\n\n`, { isTerminal: true })
        }
        return
      }
      const payload = parseNativePayload(dataText)
      if (!payload) return
      const evType = eventName || String(payload?.type || '')
      if (evType === 'error' || (payload?.error && typeof payload.error === 'object')) {
        if (!streamError) {
          const extracted = extractCragErrorFields(payload)
          const errObj = payload?.error || {}
          streamError = {
            status: extracted.upstreamStatus ?? (Number.isInteger(payload?.status) ? payload.status : 502),
            code: extracted.code || errObj?.code || errObj?.type || 'gemini_inference_failed',
            reason: extracted.upstreamReason || undefined,
            message: extracted.message || errObj?.message || payload?.message || 'Upstream OpenAI Chat stream error',
            rawPayload: payload,
          }
        }
        return
      }
      let wireFrame = `${trimmedFrame.replace(/\r\n/g, '\n').replace(/\n*$/, '')}\n\n`
      if (typeof payload?.id === 'string' && payload.id) chatId = payload.id
      if (typeof payload?.model === 'string' && payload.model) reportedModel = payload.model
      if (Number.isInteger(payload?.created)) chatCreated = payload.created
      if (payload?.usage && typeof payload.usage === 'object') {
        const u = payload.usage
        const rawPrompt = Number(u.prompt_tokens ?? u.input_tokens ?? 0)
        const cached = Number(u.prompt_tokens_details?.cached_tokens ?? u.cache_read_input_tokens ?? 0)
        const rawCacheWrite =
          u.prompt_tokens_details?.cache_write_tokens ??
          u.prompt_tokens_details?.cache_creation_tokens ??
          u.cache_write_tokens ??
          u.cache_creation_tokens ??
          u.cache_creation_input_tokens
        const cacheWrite =
          rawCacheWrite != null && Number.isFinite(Number(rawCacheWrite)) ? Math.max(0, Number(rawCacheWrite)) : null
        const hasInclusivePrompt = u.cache_creation_input_tokens == null && u.cache_read_input_tokens == null
        const uncachedIn = Math.max(0, rawPrompt - cached - (hasInclusivePrompt ? (cacheWrite ?? 0) : 0))
        const outTok = Number(u.completion_tokens ?? u.output_tokens ?? 0)
        const thinkTok = Number(u.completion_tokens_details?.reasoning_tokens ?? 0)
        usage = mergePassthroughUsage(usage, {
          input_tokens: uncachedIn,
          output_tokens: outTok,
          cache_read_tokens: cached,
          cache_read_input_tokens: cached,
          ...(cacheWrite != null ? { cache_creation_input_tokens: cacheWrite } : {}),
          reasoning_tokens: thinkTok,
        })
      }
      const choices = Array.isArray(payload?.choices) ? payload.choices : []
      if (choices.length === 0 && payload?.usage) {
        if (includeUsage === false) return
        sawChatUsageChunk = true
        pushDownstreamFrame(wireFrame, { isTerminal: sawFinish })
        return
      }

      let chunkSubstantive = false
      let chunkThinking = false
      let chunkHasFinish = false
      let payloadMutated = false
      const nextChoices = []

      for (const choice of choices) {
        let nextChoice = choice
        const rawDelta = choice?.delta || choice?.message || {}
        let nextDelta = rawDelta
        let deltaMutated = false

        const reasoningText =
          typeof rawDelta.reasoning_content === 'string'
            ? rawDelta.reasoning_content
            : typeof rawDelta.reasoning === 'string'
              ? rawDelta.reasoning
              : ''
        if (reasoningText) {
          collectedThinking += reasoningText
          if (hideThinking) {
            nextDelta = { ...nextDelta }
            delete nextDelta.reasoning_content
            delete nextDelta.reasoning
            deltaMutated = true
          } else {
            chunkThinking = true
            timing.observe({ type: 'content_block_delta', delta: { type: 'text_delta', text: 'x' } }, now())
          }
        }
        if (typeof rawDelta.content === 'string' && rawDelta.content) {
          const clipped = contentTruncated ? '' : clipVisiblePiece(rawDelta.content)
          if (clipped !== rawDelta.content) {
            nextDelta = { ...nextDelta }
            if (clipped) nextDelta.content = clipped
            else delete nextDelta.content
            deltaMutated = true
          }
          if (clipped) {
            collectedText += clipped
            if (clipped.trim()) {
              sawVisibleText = true
              chunkSubstantive = true
              timing.observe({ type: 'content_block_delta', delta: { type: 'text_delta', text: 'x' } }, now())
            }
          }
        }
        if (rawDelta.function_call && typeof rawDelta.function_call === 'object') {
          const fn = rawDelta.function_call
          if (typeof fn.name === 'string' && fn.name) {
            validateToolCall(fn.name)
            if (chatLegacyFunction && chatLegacyFunction.name !== fn.name) {
              throw toolFailure(
                'gemini_inference_invalid_output',
                'Upstream changed the legacy function name.',
                'disallowed_tool_call',
              )
            }
            if (!chatLegacyFunction) {
              acceptedToolCount += 1
              chatLegacyFunction = {
                kind: 'tool_call',
                id: '',
                signedId: '',
                name: fn.name,
                args: {},
                _partialJson: '',
              }
              toolCalls.push(chatLegacyFunction)
            }
          }
          if (typeof fn.arguments === 'string' && fn.arguments) {
            if (!chatLegacyFunction) {
              throw toolFailure(
                'gemini_inference_invalid_output',
                'Upstream returned legacy function arguments before its name.',
                'undeclared_tool_call',
              )
            }
            const restoredPiece = restoreJsonStr(chatLegacyFunction.name, fn.arguments)
            if (restoredPiece !== fn.arguments) {
              nextDelta = { ...nextDelta, function_call: { ...fn, arguments: restoredPiece } }
              deltaMutated = true
            }
            chatLegacyFunction._partialJson += restoredPiece
            try {
              const args = JSON.parse(chatLegacyFunction._partialJson)
              if (args && typeof args === 'object') {
                chatLegacyFunction.args = restoreArgs(chatLegacyFunction.name, args)
              }
            } catch {}
          }
          if (chatLegacyFunction) {
            chunkSubstantive = true
            timing.observe({ type: 'content_block_delta', delta: { type: 'text_delta', text: 'x' } }, now())
          }
        }
        if (Array.isArray(rawDelta.tool_calls)) {
          const keptTcs = []
          let tcArrayMutated = false
          for (const tcDelta of rawDelta.tool_calls) {
            if (!tcDelta || typeof tcDelta !== 'object') continue
            const tcIdx = Number.isInteger(tcDelta.index) ? tcDelta.index : chatToolCallsByIdx.size
            if (chatSuppressedToolIndices.has(tcIdx)) {
              tcArrayMutated = true
              continue
            }
            let entry = chatToolCallsByIdx.get(tcIdx)
            if (!entry) {
              if (contentTruncated || (disableParallelTools && acceptedToolCount >= 1)) {
                const fnNameCheck = tcDelta.function?.name || tcDelta.custom?.name || ''
                if (fnNameCheck) validateToolCall(fnNameCheck)
                chatSuppressedToolIndices.add(tcIdx)
                tcArrayMutated = true
                continue
              }
              entry = {
                kind: 'tool_call',
                id: '',
                signedId: '',
                name: '',
                args: {},
                _partialJson: '',
              }
              chatToolCallsByIdx.set(tcIdx, entry)
            }
            if (typeof tcDelta.id === 'string' && tcDelta.id) {
              entry.id = tcDelta.id
              entry.signedId = tcDelta.id
            }
            const fnName = tcDelta.function?.name || tcDelta.custom?.name || ''
            if (typeof fnName === 'string' && fnName && !entry.name) {
              validateToolCall(fnName)
              acceptedToolCount += 1
              entry.name = fnName
              toolCalls.push(entry)
            }
            let nextTcDelta = tcDelta
            const argPiece = tcDelta.function?.arguments ?? tcDelta.custom?.input ?? ''
            if (typeof argPiece === 'string' && argPiece) {
              const restoredArgPiece =
                tcDelta.function?.arguments && entry.name ? restoreJsonStr(entry.name, argPiece) : argPiece
              if (restoredArgPiece !== argPiece && tcDelta.function) {
                nextTcDelta = { ...tcDelta, function: { ...tcDelta.function, arguments: restoredArgPiece } }
                tcArrayMutated = true
              }
              entry._partialJson += restoredArgPiece
              try {
                const parsedArgs = JSON.parse(entry._partialJson)
                if (parsedArgs && typeof parsedArgs === 'object') entry.args = restoreArgs(entry.name, parsedArgs)
              } catch {}
            }
            keptTcs.push(nextTcDelta)
            chunkSubstantive = true
            timing.observe({ type: 'content_block_delta', delta: { type: 'text_delta', text: 'x' } }, now())
          }
          if (tcArrayMutated) {
            nextDelta = { ...nextDelta }
            if (keptTcs.length) nextDelta.tool_calls = keptTcs
            else delete nextDelta.tool_calls
            deltaMutated = true
          }
        }

        let effectiveChoiceFinish = choice?.finish_reason
        if (typeof effectiveChoiceFinish === 'string' && effectiveChoiceFinish) {
          chatFinishSeen = true
          if (enforcedStopSequence) {
            effectiveChoiceFinish = 'stop'
          } else if (contentTruncated && stopReason === 'length') {
            effectiveChoiceFinish = 'length'
          }
          if (effectiveChoiceFinish !== choice.finish_reason) {
            nextChoice = { ...nextChoice, finish_reason: effectiveChoiceFinish }
            payloadMutated = true
          }
          sawFinish = true
          chunkHasFinish = true
          finishReason = effectiveChoiceFinish
          const fr = effectiveChoiceFinish.toLowerCase()
          protocolComplete = ['stop', 'tool_calls', 'function_call'].includes(fr)
          protocolIncomplete ||= !protocolComplete
          if (!enforcedStopSequence) {
            stopReason =
              fr === 'tool_calls' || fr === 'function_call'
                ? 'tool'
                : fr === 'length'
                  ? 'length'
                  : fr === 'content_filter'
                    ? 'filter'
                    : 'stop'
          }
          timing.observe({ type: 'message_delta', delta: { stop_reason: stopReason } }, now())
        }

        if (deltaMutated) {
          nextChoice = choice?.delta ? { ...nextChoice, delta: nextDelta } : { ...nextChoice, message: nextDelta }
          payloadMutated = true
        }
        const deltaKeys = Object.keys(nextDelta || {}).filter((k) => k !== 'role' || chunkSubstantive || chunkThinking)
        if (deltaMutated && deltaKeys.length === 0 && !effectiveChoiceFinish && !rawDelta.role) {
          continue
        }
        nextChoices.push(nextChoice)
      }

      if (nextChoices.length === 0 && choices.length > 0 && !payload?.usage) {
        return
      }
      if (payloadMutated) {
        const nextPayload = { ...payload, choices: nextChoices }
        if (includeUsage === false && nextPayload.usage) delete nextPayload.usage
        wireFrame = `data: ${JSON.stringify(nextPayload)}\n\n`
      } else if (includeUsage === false && payload?.usage) {
        const nextPayload = { ...payload }
        delete nextPayload.usage
        wireFrame = `data: ${JSON.stringify(nextPayload)}\n\n`
      } else if (payload?.usage) {
        sawChatUsageChunk = true
      }

      pushDownstreamFrame(wireFrame, {
        isTerminal: chunkHasFinish || (sawFinish && choices.length === 0),
        substantive: chunkSubstantive,
        isThinking: chunkThinking,
      })
      return
    }

    // wireProtocol === 'gemini': lossless native Gemini SSE relay (strips craggeminiMeta & kin_provider_result)
    const parsed = parseGeminiSseFrame(trimmedFrame)
    if (parsed.kind === 'error') {
      if (!streamError) streamError = parsed
      return
    }
    if (parsed.kind === 'invalid') {
      if (!streamError) {
        streamError = { status: 502, code: 'gemini_inference_invalid_output', message: parsed.message }
      }
      return
    }
    if (parsed.kind !== 'chunk') return
    const chunk = parsed.chunk
    if (parsed.meta) {
      meta = {
        conversationId:
          typeof parsed.meta.conversation_id === 'string' ? parsed.meta.conversation_id : meta?.conversationId || '',
        awaitingToolResults: parsed.meta.awaiting_tool_results === true || meta?.awaitingToolResults === true,
        localToolDrain: parsed.meta.local_tool_drain === true || meta?.localToolDrain === true,
      }
      if (meta.localToolDrain) onLocalToolDrain?.()
    }
    if (typeof chunk.responseId === 'string' && chunk.responseId) geminiResponseId = chunk.responseId
    if (typeof chunk.modelVersion === 'string' && chunk.modelVersion.trim()) {
      reportedModel = chunk.modelVersion.trim()
      providerModelVersion = reportedModel
    }
    const rawUsage = chunk.usageMetadata ?? chunk.usage_metadata
    if (rawUsage && typeof rawUsage === 'object') {
      sawGeminiUsage = true
      mergedGeminiRawUsage = mergeRawUsage(mergedGeminiRawUsage, rawUsage)
      const normalized = normalizeGeminiUsage(mergedGeminiRawUsage)
      if (normalized) {
        usage = mergePassthroughUsage(usage, {
          ...normalized,
          cache_read_input_tokens: normalized.cache_read_tokens,
        })
      }
    }
    let chunkSubstantive = false
    let chunkThinking = false
    let chunkHasFinish = false
    let geminiCandidatesMutated = false
    const candidates = Array.isArray(chunk.candidates) ? chunk.candidates : []
    const nextCandidates = []
    for (const cand of candidates) {
      const parts = Array.isArray(cand?.content?.parts) ? cand.content.parts : []
      const nextParts = []
      let partsMutated = false
      for (const part of parts) {
        if (!part || typeof part !== 'object') continue
        if (part.functionCall && typeof part.functionCall === 'object') {
          validateToolCall(part.functionCall.name)
          if (contentTruncated || (disableParallelTools && acceptedToolCount >= 1)) {
            partsMutated = true
            continue
          }
          acceptedToolCount += 1
          chunkSubstantive = true
          const rawFnArgs =
            part.functionCall.args && typeof part.functionCall.args === 'object' ? part.functionCall.args : {}
          const restoredFnArgs = restoreArgs(part.functionCall.name, rawFnArgs)
          const nextPart =
            restoredFnArgs !== rawFnArgs
              ? { ...part, functionCall: { ...part.functionCall, args: restoredFnArgs } }
              : part
          if (nextPart !== part) partsMutated = true
          geminiParts.push(nextPart)
          nextParts.push(nextPart)
          toolCalls.push({
            kind: 'tool_call',
            id: typeof part.functionCall.id === 'string' ? part.functionCall.id : '',
            signedId: typeof part.functionCall.id === 'string' ? part.functionCall.id : '',
            name: typeof part.functionCall.name === 'string' ? part.functionCall.name : '',
            args: restoredFnArgs,
            signature: typeof part.thoughtSignature === 'string' ? part.thoughtSignature : '',
          })
          timing.observe({ type: 'content_block_delta', delta: { type: 'text_delta', text: 'x' } }, now())
        } else if (part.thought === true) {
          if (typeof part.text === 'string') collectedThinking += part.text
          if (hideThinking) {
            partsMutated = true
            continue
          }
          chunkThinking = true
          geminiParts.push(part)
          nextParts.push(part)
          timing.observe({ type: 'content_block_delta', delta: { type: 'text_delta', text: 'x' } }, now())
        } else if (part.inlineData && typeof part.inlineData.data === 'string' && part.inlineData.data) {
          chunkSubstantive = true
          sawImage = true
          geminiParts.push(part)
          nextParts.push(part)
          images.push({ mediaType: part.inlineData.mimeType || 'image/png', data: part.inlineData.data })
          timing.observe({ type: 'content_block_delta', delta: { type: 'text_delta', text: 'x' } }, now())
        } else if (typeof part.text === 'string' && part.text) {
          if (contentTruncated) {
            partsMutated = true
            continue
          }
          const clipped = clipVisiblePiece(part.text)
          if (!clipped) {
            partsMutated = true
            continue
          }
          const nextPart = clipped !== part.text ? { ...part, text: clipped } : part
          if (nextPart !== part) partsMutated = true
          geminiParts.push(nextPart)
          nextParts.push(nextPart)
          collectedText += clipped
          if (clipped.trim()) {
            sawVisibleText = true
            chunkSubstantive = true
            timing.observe({ type: 'content_block_delta', delta: { type: 'text_delta', text: 'x' } }, now())
          }
        } else {
          geminiParts.push(part)
          nextParts.push(part)
        }
      }
      let nextCand = partsMutated && cand?.content ? { ...cand, content: { ...cand.content, parts: nextParts } } : cand
      if (partsMutated) geminiCandidatesMutated = true
      if (
        typeof cand?.finishReason === 'string' &&
        cand.finishReason &&
        cand.finishReason !== 'FINISH_REASON_UNSPECIFIED'
      ) {
        if (ABNORMAL_FINISH_REASONS.has(cand.finishReason.toUpperCase())) wireAbnormalFinish ||= cand.finishReason
        let effectiveGemFinish = cand.finishReason
        if (enforcedStopSequence) effectiveGemFinish = 'STOP'
        else if (contentTruncated && stopReason === 'length') effectiveGemFinish = 'MAX_TOKENS'
        if (effectiveGemFinish !== cand.finishReason) {
          nextCand = { ...nextCand, finishReason: effectiveGemFinish }
          geminiCandidatesMutated = true
        }
        sawFinish = true
        chunkHasFinish = true
        finishReason = effectiveGemFinish
        const fr = effectiveGemFinish.toUpperCase()
        protocolComplete = fr === 'STOP'
        protocolIncomplete ||= !protocolComplete
        if (!enforcedStopSequence) {
          stopReason =
            fr === 'MAX_TOKENS'
              ? 'length'
              : fr === 'STOP'
                ? toolCalls.length
                  ? 'tool'
                  : 'stop'
                : ABNORMAL_FINISH_REASONS.has(fr)
                  ? toolCalls.length
                    ? 'tool'
                    : 'malformed_tool_call'
                  : 'filter'
        }
        timing.observe({ type: 'message_delta', delta: { stop_reason: stopReason } }, now())
      }
      if (partsMutated && nextParts.length === 0 && !chunkHasFinish && !rawUsage) {
        continue
      }
      nextCandidates.push(nextCand)
    }
    if (geminiCandidatesMutated && nextCandidates.length === 0 && !rawUsage) {
      return
    }
    const cleanChunk = geminiCandidatesMutated ? { ...chunk, candidates: nextCandidates } : { ...chunk }
    delete cleanChunk.craggeminiMeta
    const wireFrame = `data: ${JSON.stringify(cleanChunk)}\n\n`
    pushDownstreamFrame(wireFrame, {
      // A final chunk can contain text and STOP together. Hold it until the
      // required-tool check succeeds so clients cannot observe a false success.
      isTerminal: chunkHasFinish,
      substantive: chunkSubstantive,
      isThinking: chunkThinking,
    })
  }

  const splitter = createSseFrameSplitter((rawFrame) => {
    const stoppedBefore = contentTruncated
    const errBefore = streamError
    handleFrame(rawFrame)
    // After a local max_tokens / stop_sequence stop we cancel the upstream turn ourselves (cancelActiveInferEarly);
    // CRAGGemini answers that cancel with an error frame (409 `cancelled` / "native turn cancelled"). That echo is
    // not an upstream failure: the truncated result stands (#2572).
    if (stoppedBefore && !errBefore && isLocalCancelEcho(streamError)) streamError = null
    if (streamError || sawFinish) clearThinkingFlushTimer()
  })
  const onAbort = () => {
    streamClosed = true
    clearThinkingFlushTimer()
    try {
      response.destroy()
    } catch {}
  }
  if (signal?.aborted) onAbort()
  else signal?.addEventListener('abort', onAbort, { once: true })
  const silenceWatchdog = createStreamSilenceWatchdog(response, streamPoolPolicy, streamSilenceGraceMs)
  try {
    signal?.throwIfAborted()
    for await (const chunk of response) {
      silenceWatchdog.activity()
      signal?.throwIfAborted()
      if (!sawChunk) {
        sawChunk = true
        timing.observe({ type: 'message_start' }, now())
      }
      splitter.push(chunk)
    }
    signal?.throwIfAborted()
    splitter.flush()
    signal?.throwIfAborted()
  } catch (err) {
    // Only an expected transport close after our own early stop is benign.
    // Never swallow parser/tool-contract failures or client cancellation.
    if (
      signal?.aborted ||
      (!streamError &&
        (!contentTruncated || !['ERR_STREAM_PREMATURE_CLOSE', 'ECONNRESET', 'ABORT_ERR'].includes(err?.code)))
    ) {
      err.timing = timing.snapshot()
      err.usage = usage
      throw err
    }
  } finally {
    streamClosed = true
    clearThinkingFlushTimer()
    silenceWatchdog.clear()
    signal?.removeEventListener('abort', onAbort)
  }

  if (streamError) {
    const err = mapStreamFailure(streamError, response?.statusCode)
    err.timing = timing.snapshot()
    err.usage = usage
    throw err
  }

  const protocolEnded =
    wireProtocol === 'anthropic'
      ? anthropicMessageStop && Boolean(anthropicStopReason)
      : wireProtocol === 'openai-chat'
        ? chatDone && chatFinishSeen
        : wireProtocol === 'openai-responses'
          ? responsesTerminal
          : sawFinish
  assertStreamCompleted({
    protocolEnded,
    protocolInvalid,
    providerResult: contentTruncated && providerResult?.provider_complete === false ? null : providerResult,
    localStop: contentTruncated,
    timing,
    usage,
  })

  const effectiveFinish = String(providerResult?.finish_reason || finishReason || '').toUpperCase()
  if (!protocolEnded && !contentTruncated && providerResult?.provider_complete === true) {
    // Provider completion can substitute for a missing wire terminal, but its
    // explicit length/filter reason must survive downstream normalization.
    if (['MAX_TOKENS', 'MAX_OUTPUT_TOKENS', 'LENGTH'].includes(effectiveFinish)) {
      stopReason = 'length'
      finishReason = wireProtocol === 'openai-chat' ? 'length' : 'MAX_TOKENS'
    } else if (['SAFETY', 'CONTENT_FILTER', 'REFUSAL'].includes(effectiveFinish)) {
      stopReason = 'filter'
      finishReason = wireProtocol === 'openai-chat' ? 'content_filter' : 'SAFETY'
    }
  }
  const hasVisibleOutput =
    sawVisibleText ||
    enforcedStopSequence ||
    toolCalls.length > 0 ||
    sawImage ||
    providerResult?.visible_output === true
  const providerIncomplete =
    !contentTruncated && (providerResult?.provider_complete === false || providerResult?.visible_output === false)
  const abnormalReason = wireAbnormalFinish || (ABNORMAL_FINISH_REASONS.has(effectiveFinish) ? effectiveFinish : null)
  const abnormalFinish = Boolean(abnormalReason) && toolCalls.length === 0
  if (
    !abnormalFinish &&
    !providerIncomplete &&
    toolContract.required &&
    !(wireProtocol === 'openai-responses' && responsesObject?.status === 'incomplete') &&
    !(wireProtocol === 'anthropic' && anthropicStopReason === 'pause_turn') &&
    toolCalls.length === 0 &&
    stopReason === 'stop'
  ) {
    throw toolFailure('gemini_tool_call_required', FAILURES.gemini_tool_call_required[1])
  }
  if (!hasVisibleOutput || providerIncomplete || abnormalFinish) {
    const err = fail(
      502,
      'gemini_inference_invalid_output',
      abnormalFinish
        ? `Upstream terminated abnormally (${abnormalReason}) without usable output.`
        : FAILURES.gemini_inference_invalid_output[1],
    )
    err.timing = timing.snapshot()
    err.usage = usage
    throw err
  }

  try {
    for (const buffered of responsesArgumentBuffers.values())
      flushResponsesArguments(buffered.tool, buffered.outputIndex)
    if (wantStream) flushCommit()
  } catch (err) {
    err.timing = timing.snapshot()
    err.usage = usage
    throw err
  }

  const synthesizeTerminal = wantStream && !protocolEnded
  let passthroughJson = null
  if (!wantStream || (synthesizeTerminal && wireProtocol === 'openai-responses')) {
    if (wireProtocol === 'anthropic') {
      const content = []
      const sortedIndices = [...anthropicBlocks.keys()].sort((a, b) => a - b)
      for (const idx of sortedIndices) {
        const blk = anthropicBlocks.get(idx)
        if (!blk || blk.type === 'suppressed') continue
        if (blk.type === 'thinking') {
          if (hideThinking && thinkingDisplay !== 'omitted') continue
          content.push({
            type: 'thinking',
            thinking: hideThinking ? '' : blk.thinking || '',
            ...(blk.signature ? { signature: blk.signature } : {}),
          })
        } else if (blk.type === 'text') {
          content.push({ type: 'text', text: blk.text || '' })
        } else if (blk.type === 'tool_use' && blk.tc) {
          content.push({
            type: 'tool_use',
            id: blk.tc.id,
            name: blk.tc.name,
            input: restoreArgs(blk.tc.name, blk.tc.args || {}),
          })
        } else if (blk.type === 'raw' && blk.block) {
          content.push(blk.block)
        }
      }
      const anthStop = enforcedStopSequence
        ? 'stop_sequence'
        : stopReason === 'tool'
          ? 'tool_use'
          : stopReason === 'length'
            ? 'max_tokens'
            : stopReason === 'filter'
              ? 'refusal'
              : stopReason === 'stop_sequence'
                ? 'stop_sequence'
                : 'end_turn'
      passthroughJson = {
        id: anthropicMessageId,
        type: 'message',
        role: 'assistant',
        model: reportedModel || model,
        content,
        stop_reason: anthStop,
        stop_sequence: enforcedStopSequence ? matchedStopSeq : null,
        usage: {
          input_tokens: usage?.input_tokens || 0,
          output_tokens: usage?.output_tokens || 0,
          ...(usage?.cache_read_input_tokens ? { cache_read_input_tokens: usage.cache_read_input_tokens } : {}),
        },
      }
    } else if (wireProtocol === 'openai-responses') {
      const effectiveRespId = providerResponseId || responsesId
      if (responsesObject && typeof responsesObject === 'object') {
        passthroughJson = {
          ...responsesObject,
          id: effectiveRespId,
          model: responsesObject.model || reportedModel || model,
        }
      } else {
        const tracked = [...responsesOutputCollector.result(), ...responsesOutputItems].map((item) => ({
          ...item,
          ...(item.status === 'in_progress' ? { status: stopReason === 'length' ? 'incomplete' : 'completed' } : {}),
          ...(item.type === 'function_call' && typeof item.arguments === 'string'
            ? { arguments: restoreJsonStr(item.name, item.arguments, item.namespace) }
            : {}),
        }))
        const output = [
          ...tracked,
          ...(collectedText && !tracked.some((item) => item.type === 'message')
            ? [
                {
                  id: `msg_${crypto.randomBytes(8).toString('hex')}`,
                  type: 'message',
                  status: stopReason === 'length' ? 'incomplete' : 'completed',
                  role: 'assistant',
                  content: [{ type: 'output_text', text: collectedText, annotations: [] }],
                },
              ]
            : []),
          ...toolCalls
            .filter((tc) => !tracked.some((item) => (item.call_id || item.id) === tc.id))
            .map((tc, i) => ({
              id: `fc_${crypto.randomBytes(6).toString('hex')}`,
              type: 'function_call',
              status: 'completed',
              call_id: tc.id || `call_${i}`,
              name: tc.name,
              ...(tc.namespace ? { namespace: tc.namespace } : {}),
              arguments: JSON.stringify(restoreArgs(tc.name, tc.args || {}, tc.namespace)),
            })),
        ]
        const totalIn = (usage?.input_tokens || 0) + (usage?.cache_read_tokens || 0)
        const totalOut = usage?.output_tokens || 0
        passthroughJson = {
          id: effectiveRespId,
          object: 'response',
          created_at: Math.floor(now() / 1000),
          status:
            !enforcedStopSequence && (stopReason === 'length' || stopReason === 'filter') ? 'incomplete' : 'completed',
          model: reportedModel || model,
          ...(!enforcedStopSequence && (stopReason === 'length' || stopReason === 'filter')
            ? { incomplete_details: { reason: stopReason === 'length' ? 'max_output_tokens' : 'content_filter' } }
            : {}),
          output,
          output_text: collectedText,
          usage: {
            input_tokens: totalIn,
            input_tokens_details: { cached_tokens: usage?.cache_read_tokens || 0 },
            output_tokens: totalOut,
            output_tokens_details: { reasoning_tokens: usage?.reasoning_tokens || 0 },
            total_tokens: totalIn + totalOut,
          },
        }
      }
    } else if (wireProtocol === 'openai-chat') {
      const sortedChatTools = [...chatToolCallsByIdx.entries()]
        .sort((a, b) => a[0] - b[0])
        .map(([, tc]) => {
          if (tc._partialJson) {
            try {
              const parsedArgs = JSON.parse(tc._partialJson)
              if (parsedArgs && typeof parsedArgs === 'object') tc.args = restoreArgs(tc.name, parsedArgs)
            } catch {}
          } else {
            tc.args = restoreArgs(tc.name, tc.args || {})
          }
          return tc
        })
      const effectiveChatTools = disableParallelTools ? sortedChatTools.slice(0, 1) : sortedChatTools
      const message = {
        role: 'assistant',
        content: collectedText || (effectiveChatTools.length || chatLegacyFunction ? null : ''),
        ...(!hideThinking && collectedThinking ? { reasoning_content: collectedThinking } : {}),
        ...(chatLegacyFunction
          ? {
              function_call: {
                name: chatLegacyFunction.name,
                arguments: JSON.stringify(restoreArgs(chatLegacyFunction.name, chatLegacyFunction.args || {})),
              },
            }
          : {}),
        ...(effectiveChatTools.length
          ? {
              tool_calls: effectiveChatTools.map((tc, i) => ({
                id: tc.id || `call_${i}`,
                type: 'function',
                function: {
                  name: tc.name,
                  arguments: JSON.stringify(restoreArgs(tc.name, tc.args || {})),
                },
              })),
            }
          : {}),
      }
      const promptTokens = (usage?.input_tokens || 0) + (usage?.cache_read_tokens || 0)
      const completionTokens = usage?.output_tokens || 0
      passthroughJson = {
        id: chatId,
        object: 'chat.completion',
        created: chatCreated || Math.floor(now() / 1000),
        model: reportedModel || model,
        choices: [
          {
            index: 0,
            message,
            finish_reason: enforcedStopSequence
              ? 'stop'
              : stopReason === 'length'
                ? 'length'
                : finishReason ||
                  (chatLegacyFunction ? 'function_call' : effectiveChatTools.length ? 'tool_calls' : 'stop'),
          },
        ],
        usage: {
          prompt_tokens: promptTokens,
          completion_tokens: completionTokens,
          total_tokens: promptTokens + completionTokens,
          ...(usage?.cache_read_tokens ? { prompt_tokens_details: { cached_tokens: usage.cache_read_tokens } } : {}),
          ...(usage?.reasoning_tokens
            ? { completion_tokens_details: { reasoning_tokens: usage.reasoning_tokens } }
            : {}),
        },
      }
    } else {
      passthroughJson = {
        responseId: geminiResponseId,
        modelVersion: reportedModel || model,
        candidates: [
          {
            index: 0,
            content: { role: 'model', parts: geminiParts },
            finishReason: enforcedStopSequence ? 'STOP' : finishReason || 'STOP',
          },
        ],
        ...(usage
          ? {
              usageMetadata: {
                promptTokenCount: (usage.input_tokens || 0) + (usage.cache_read_tokens || 0),
                candidatesTokenCount: Math.max(0, (usage.output_tokens || 0) - (usage.reasoning_tokens || 0)),
                totalTokenCount: usage.total_tokens || 0,
                ...(usage.cache_read_tokens ? { cachedContentTokenCount: usage.cache_read_tokens } : {}),
                ...(usage.reasoning_tokens ? { thoughtsTokenCount: usage.reasoning_tokens } : {}),
              },
            }
          : {}),
      }
    }
  }

  if (synthesizeTerminal) {
    // Only reached after completion was proven by a local stop or provider
    // result. A bare EOF must never manufacture a successful terminal.
    const sse = (type, data) => `event: ${type}\ndata: ${JSON.stringify({ type, ...data })}\n\n`
    if (wireProtocol === 'anthropic') {
      for (const [index, block] of anthropicBlocks) {
        if (block.type !== 'suppressed' && !anthropicClosedBlocks.has(index)) {
          terminalFrames.push(sse('content_block_stop', { index }))
        }
      }
      if (!anthropicStopReason)
        terminalFrames.push(
          sse('message_delta', {
            delta: {
              stop_reason: enforcedStopSequence
                ? 'stop_sequence'
                : stopReason === 'length'
                  ? 'max_tokens'
                  : stopReason === 'filter'
                    ? 'refusal'
                    : toolCalls.length
                      ? 'tool_use'
                      : 'end_turn',
              stop_sequence: matchedStopSeq,
            },
            usage: {
              input_tokens: usage?.input_tokens || 0,
              output_tokens: usage?.output_tokens || 0,
              ...(usage?.cache_read_input_tokens ? { cache_read_input_tokens: usage.cache_read_input_tokens } : {}),
            },
          }),
        )
    } else if (wireProtocol === 'openai-chat') {
      if (!chatFinishSeen)
        terminalFrames.push(
          `data: ${JSON.stringify({
            id: chatId,
            object: 'chat.completion.chunk',
            model: reportedModel || model,
            choices: [
              {
                index: 0,
                delta: {},
                finish_reason:
                  stopReason === 'length'
                    ? 'length'
                    : stopReason === 'filter'
                      ? 'content_filter'
                      : chatLegacyFunction
                        ? 'function_call'
                        : toolCalls.length
                          ? 'tool_calls'
                          : 'stop',
              },
            ],
          })}\n\n`,
        )
      if (includeUsage === true && !sawChatUsageChunk && usage) {
        const input = (usage.input_tokens || 0) + (usage.cache_read_tokens || 0)
        const output = usage.output_tokens || 0
        terminalFrames.push(
          `data: ${JSON.stringify({
            id: chatId,
            object: 'chat.completion.chunk',
            model: reportedModel || model,
            choices: [],
            usage: {
              prompt_tokens: input,
              completion_tokens: output,
              total_tokens: input + output,
              ...(usage.cache_read_tokens ? { prompt_tokens_details: { cached_tokens: usage.cache_read_tokens } } : {}),
              ...(usage.reasoning_tokens
                ? { completion_tokens_details: { reasoning_tokens: usage.reasoning_tokens } }
                : {}),
            },
          })}\n\n`,
        )
      }
    } else if (wireProtocol === 'openai-responses') {
      if (stopReason === 'length') passthroughJson.incomplete_details = { reason: 'max_output_tokens' }
      if (stopReason === 'filter') passthroughJson.incomplete_details = { reason: 'content_filter' }
      terminalFrames.push(
        sse(passthroughJson.status === 'incomplete' ? 'response.incomplete' : 'response.completed', {
          response: passthroughJson,
        }),
      )
    } else {
      terminalFrames.push(
        `data: ${JSON.stringify({
          candidates: [
            {
              index: 0,
              content: { role: 'model', parts: [] },
              finishReason: stopReason === 'length' ? 'MAX_TOKENS' : stopReason === 'filter' ? 'SAFETY' : 'STOP',
            },
          ],
          ...(!sawGeminiUsage && usage
            ? {
                usageMetadata: {
                  promptTokenCount: (usage.input_tokens || 0) + (usage.cache_read_tokens || 0),
                  candidatesTokenCount: Math.max(0, (usage.output_tokens || 0) - (usage.reasoning_tokens || 0)),
                  totalTokenCount: usage.total_tokens || 0,
                  ...(usage.cache_read_tokens ? { cachedContentTokenCount: usage.cache_read_tokens } : {}),
                  ...(usage.reasoning_tokens ? { thoughtsTokenCount: usage.reasoning_tokens } : {}),
                },
              }
            : {}),
        })}\n\n`,
      )
    }
  }

  if (wantStream && wireProtocol === 'anthropic' && (anthropicMessageStop || synthesizeTerminal)) {
    fillAnthropicThinkingUsage(terminalFrames, providerResult?.usage?.thinking_tokens)
    terminalFrames.push(anthropicStopFrame || 'event: message_stop\ndata: {"type":"message_stop"}\n\n')
  }
  if (
    wantStream &&
    ((wireProtocol === 'openai-chat' && (chatDone || synthesizeTerminal)) ||
      (wireProtocol === 'openai-responses' && responsesDone))
  ) {
    terminalFrames.push('data: [DONE]\n\n')
  }

  const finalResponsesId = providerResponseId || responsesId
  const result = {
    id:
      wireProtocol === 'anthropic'
        ? anthropicMessageId
        : wireProtocol === 'openai-responses'
          ? finalResponsesId
          : wireProtocol === 'openai-chat'
            ? chatId
            : geminiResponseId,
    ...(wireProtocol === 'openai-responses' || providerResponseId ? { responseId: finalResponsesId } : {}),
    model: reportedModel || model,
    reportedModel,
    providerModelVersion,
    text: collectedText,
    thinking: hideThinking ? '' : collectedThinking,
    toolCalls,
    images,
    searches: [],
    stopReason: enforcedStopSequence
      ? 'stop_sequence'
      : toolCalls.length && stopReason === 'stop'
        ? 'tool'
        : stopReason,
    stopSequence: enforcedStopSequence ? matchedStopSeq : null,
    enforcedStopSequence,
    finishReason: finishReason || (sawFinish ? 'STOP' : ''),
    sawFinish,
    meta,
    providerResult,
    passthroughHandled: wantStream,
    passthroughJson: wantStream ? null : passthroughJson,
    usage: usage || {
      input_tokens: 0,
      output_tokens: 0,
      total_tokens: 0,
      cache_read_tokens: 0,
      cache_read_input_tokens: 0,
      cache_creation_input_tokens: 0,
      reasoning_tokens: 0,
    },
    timing: timing.snapshot(),
  }
  if (wantStream) {
    try {
      signal?.throwIfAborted()
      for (const frame of terminalFrames) onRawSseFrame?.(frame)
    } catch (err) {
      // Final buffered output can abort after the reader has collected usage.
      // Keep this attempt's evidence without changing settlement order.
      err.timing = result.timing
      err.usage = usage
      throw err
    }
  }
  nativeProtocolCompletion.set(
    result,
    wireProtocol === 'anthropic'
      ? anthropicMessageStop && ['end_turn', 'tool_use', 'stop_sequence'].includes(anthropicStopReason)
      : protocolComplete && !protocolIncomplete,
  )
  return result
}

async function consumeStreamResponse(
  response,
  {
    model,
    target = 'antigravity',
    restoreContext = null,
    accountToolSeed = null,
    onEvent,
    signal,
    onEarlyStop = null,
    onLocalToolDrain = null,
    startedAt = null,
    now = () => Date.now(),
    streamPoolPolicy,
    streamSilenceGraceMs,
  },
) {
  const decoder = createGeminiEventDecoder({ fallbackModel: model })
  const collector = createGeminiCollector({ fallbackModel: model })
  const timing = createStreamTiming(Number.isFinite(startedAt) ? startedAt : now())
  let streamError = null
  let sawChunk = false
  let earlyStopped = false
  let streamProviderResult = parseProviderResultHeader(response.headers)
  if (streamProviderResult?.local_tool_drain === true) onLocalToolDrain?.()
  let observedUsage = usageFromProviderResult(streamProviderResult)
  let pendingProviderUsage = null
  const emit = (event) => {
    if (accountToolSeed && event?.kind === 'tool_call' && typeof event.id === 'string' && event.id.trim()) {
      const decodedId = unmapToolUseIdFromAccount(accountToolSeed, event.id.trim())
      if (decodedId !== event.id) event = { ...event, id: decodedId }
    }
    if (event?.kind === 'provider_result') {
      streamProviderResult = mergeStreamProviderResult(streamProviderResult, event.providerResult)
      pendingProviderUsage = usageFromProviderResult(event.providerResult) ? event.providerResult : null
      if (streamProviderResult?.local_tool_drain === true) onLocalToolDrain?.()
    } else if (event?.kind === 'meta' && event.meta?.localToolDrain === true) {
      onLocalToolDrain?.()
    } else if (event?.kind === 'usage') {
      observedUsage = pendingProviderUsage ? overlayProviderUsage(observedUsage, pendingProviderUsage) : event.usage
      pendingProviderUsage = null
      event = { ...event, usage: observedUsage }
    }
    const at = now()
    if (event?.kind === 'start') {
      timing.observe({ type: 'message_start' }, at)
    } else if (
      event?.kind === 'text' ||
      event?.kind === 'thinking' ||
      event?.kind === 'tool_call' ||
      event?.kind === 'image'
    ) {
      timing.observe({ type: 'content_block_delta', delta: { type: 'text_delta', text: 'x' } }, at)
    } else if (event?.kind === 'stop') {
      timing.observe({ type: 'message_delta', delta: { stop_reason: event.stopReason || 'end_turn' } }, at)
    }
    collector.push(event)
    if (event.kind === 'error' && !streamError) streamError = event
    onEvent?.(event)
  }
  const restore = createGeminiRestoreTransform(restoreContext, {
    target,
    model,
    onEarlyStop: () => {
      if (earlyStopped) return
      earlyStopped = true
      onEarlyStop?.()
      try {
        response.destroy()
      } catch {}
    },
  })
  const splitter = createSseFrameSplitter((frame) => {
    if (earlyStopped) return
    const previousUsage = decoder.usage
    const kind = decoder.decodeSseFrame(frame, (ev) => {
      if (!earlyStopped) restore.push(ev, emit)
    })
    // Gemini can report usage before a finish marker; the decoder buffers that
    // event until completion. Keep its counters even if the next frame is a
    // sparse provider result or a transport failure.
    if (kind === 'chunk' && decoder.usage && decoder.usage !== previousUsage) observedUsage = decoder.usage
  })
  const onAbort = () => {
    try {
      response.destroy()
    } catch {}
  }
  if (signal?.aborted) onAbort()
  else signal?.addEventListener('abort', onAbort, { once: true })
  const silenceWatchdog = createStreamSilenceWatchdog(response, streamPoolPolicy, streamSilenceGraceMs)
  try {
    signal?.throwIfAborted()
    for await (const chunk of response) {
      silenceWatchdog.activity()
      if (earlyStopped) break
      signal?.throwIfAborted()
      if (!sawChunk) {
        sawChunk = true
        timing.observe({ type: 'message_start' }, now())
      }
      splitter.push(chunk)
      if (earlyStopped) break
    }
    if (!earlyStopped) {
      signal?.throwIfAborted()
      splitter.flush()
      decoder.flush?.((ev) => {
        if (!earlyStopped) restore.push(ev, emit)
      })
      restore.flush(emit)
    }
    signal?.throwIfAborted()
  } catch (err) {
    if (signal?.aborted || (!streamError && !earlyStopped)) {
      err.timing = timing.snapshot()
      err.usage = observedUsage || decoder.usage || collector.result().usage
      throw err
    }
  } finally {
    silenceWatchdog.clear()
    signal?.removeEventListener('abort', onAbort)
  }
  const result = collector.result()
  const effectiveProviderResult = streamProviderResult
  result.providerModelVersion = result.reportedModel || providerModelFromResult(effectiveProviderResult)
  if (effectiveProviderResult) {
    result.meta = {
      conversationId:
        typeof effectiveProviderResult.conversation_id === 'string'
          ? effectiveProviderResult.conversation_id
          : result.meta?.conversationId || '',
      nativeConversationId:
        typeof effectiveProviderResult.native_conversation_id === 'string'
          ? effectiveProviderResult.native_conversation_id
          : result.meta?.nativeConversationId || '',
      awaitingToolResults:
        effectiveProviderResult.awaiting_tool_results === true || result.meta?.awaitingToolResults === true,
      localToolDrain: effectiveProviderResult.local_tool_drain === true || result.meta?.localToolDrain === true,
    }
  }
  result.usage = observedUsage || result.usage
  if (streamError) {
    const err = mapStreamFailure(streamError, response?.statusCode)
    err.timing = timing.snapshot()
    err.usage = result.usage
    throw err
  }
  assertStreamCompleted({
    protocolEnded: decoder.sawFinish,
    providerResult: effectiveProviderResult,
    localStop: earlyStopped,
    timing,
    usage: result.usage,
  })
  if (!decoder.sawFinish && !earlyStopped && effectiveProviderResult?.provider_complete === true) {
    const finish = String(effectiveProviderResult.finish_reason || '').toUpperCase()
    if (['MAX_TOKENS', 'MAX_OUTPUT_TOKENS', 'LENGTH'].includes(finish)) {
      result.stopReason = 'length'
      result.finishReason = 'MAX_TOKENS'
    } else if (['SAFETY', 'CONTENT_FILTER', 'REFUSAL'].includes(finish)) {
      result.stopReason = 'filter'
      result.finishReason = 'SAFETY'
    }
  }
  const hasVisibleOutput =
    Boolean(result.text && result.text.trim()) ||
    result.toolCalls.length > 0 ||
    result.images.length > 0 ||
    effectiveProviderResult?.visible_output === true
  const providerIncomplete =
    effectiveProviderResult?.provider_complete === false || effectiveProviderResult?.visible_output === false
  const abnormalReason = [...decoder.finishReasons, effectiveProviderResult?.finish_reason].find((reason) =>
    ABNORMAL_FINISH_REASONS.has(String(reason || '').toUpperCase()),
  )
  const abnormalFinish = Boolean(abnormalReason) && result.toolCalls.length === 0
  const requiredChoice = typeof restoreContext?.toolChoice === 'string' ? restoreContext.toolChoice : ''
  const requiresToolCall =
    (requiredChoice === 'required' || requiredChoice.startsWith('name:')) && (restoreContext?.toolMap?.size ?? 0) > 0
  if (
    !abnormalFinish &&
    !providerIncomplete &&
    requiresToolCall &&
    result.toolCalls.length === 0 &&
    result.stopReason === 'stop'
  ) {
    const requiredWireName = restoreContext?.allowedToolNames?.values().next().value
    const requiredTool = restoreContext?.toolMap?.get(requiredWireName)
    const requiredName = requiredTool
      ? `${requiredTool.namespace ? `${requiredTool.namespace}.` : ''}${requiredTool.origName || requiredTool.name}`
      : requiredChoice.slice(5)
    const message = requiredChoice.startsWith('name:')
      ? `Upstream completed without calling required function "${requiredName}".`
      : FAILURES.gemini_tool_call_required[1]
    const err = fail(502, 'gemini_tool_call_required', message)
    err.localError = true
    if (Number.isInteger(response.statusCode)) err.upstreamStatus = response.statusCode
    err.timing = timing.snapshot()
    err.usage = result.usage
    throw err
  }
  if (!hasVisibleOutput || providerIncomplete || abnormalFinish) {
    const err = fail(
      502,
      'gemini_inference_invalid_output',
      abnormalFinish
        ? `Upstream terminated abnormally (${abnormalReason}) without usable output.`
        : FAILURES.gemini_inference_invalid_output[1],
    )
    err.timing = timing.snapshot()
    err.usage = result.usage
    throw err
  }
  if (!result.sawFinish) {
    if (effectiveProviderResult?.provider_complete === true) {
      onEvent?.({ kind: 'stop', finishReason: result.finishReason, stopReason: result.stopReason })
    }
    timing.observe({ type: 'message_stop' }, now())
  }
  return { ...result, providerResult: effectiveProviderResult, timing: timing.snapshot() }
}

async function readErrorPayload(response) {
  const chunks = []
  let total = 0
  for await (const chunk of response) {
    total += chunk.length
    if (total > 64 * 1024) break
    chunks.push(chunk)
  }
  try {
    return JSON.parse(Buffer.concat(chunks).toString('utf8'))
  } catch {
    return null
  }
}

/**
 * Gemini / Antigravity execution scheduler backed solely by Rust `kin-scheduler` (M3 / D4).
 *
 * Legacy Node `rrCursor`, `groupCooldowns`, `modelCooldowns`, `accountCooldowns`,
 * `stickyBindings`, `localInflight`, and `pickCandidateWithPolicy` have been deleted.
 * Google/Gemini nodes strictly enforce `passthrough` (zero Anthropic system injection).
 */
export function createGeminiScheduler({
  callHost,
  callHostStream,
  turnStateClient = null,
  resolveProxy,
  resolveProxyEgressOptions = null,
  resolveProxyIp = null,
  poolScheduler = null,
  schedulerRuntime = null,
  getSchedulerRuntime = null,
  apiKeyStore = null,
  groupsRepo = null,
  geminiOwnersRepo = null,
  getEnvOwner = null,
  slotPrefs = null,
  inferenceEvidence = createGeminiInferenceEvidence(),
  cragSubscription = null,
  getRoutingConfig = null,
  attemptsRepo = null,
  getAttemptsRepo = null,
  requestLog = null,
  getRequestLog = null,
  lifecycleTracker = null,
  slotRegistry = null,
  deadSlotReaper = null,
  rateLimitRetryDelayMs = 250,
  sameAccountRetryDelayMs = DEFAULT_SAME_ACCOUNT_RETRY_DELAY_MS,
  maintenanceRetryWindowMs = undefined,
  maintenanceRetryDelaysMs = DEFAULT_MAINTENANCE_RETRY_DELAYS_MS,
  retryDeadlineMs = DEFAULT_RETRY_DEADLINE_MS,
  streamSilenceGraceMs = STREAM_SILENCE_GRACE_MS,
  thinkingCommitGraceMs: defaultThinkingCommitGraceMs = undefined,
  listCacheTtlMs = callHost === callGeminiHost ? 2000 : 0,
  directClient = undefined,
  initialEnvironments = null,
  now = () => Date.now(),
}) {
  let boundSchedulerRuntime = schedulerRuntime || null
  let boundRequestLog = requestLog || null
  let boundLifecycleTracker = lifecycleTracker || null
  let boundSlotRegistry = slotRegistry || null
  let boundDeadSlotReaper = deadSlotReaper || null
  let maintenanceObservedUntil = 0
  const effectiveMaintenanceRetryWindowMs = () => resolveMaintenanceRetryWindowMs(maintenanceRetryWindowMs)
  const effectiveMaintenanceRetryDelaysMs =
    Array.isArray(maintenanceRetryDelaysMs) && maintenanceRetryDelaysMs.length > 0
      ? maintenanceRetryDelaysMs
      : DEFAULT_MAINTENANCE_RETRY_DELAYS_MS
  const resolveSchedulerRuntime = (override = null) =>
    override ||
    boundSchedulerRuntime ||
    (typeof getSchedulerRuntime === 'function' ? getSchedulerRuntime() : null) ||
    poolScheduler?.schedulerRuntime ||
    null
  const resolveAttemptsRepo = () => (typeof getAttemptsRepo === 'function' ? getAttemptsRepo() : attemptsRepo) || null
  const resolveRequestLog = (override = null) =>
    override || boundRequestLog || (typeof getRequestLog === 'function' ? getRequestLog() : null) || null
  const slotIdentityOf = (envId) => {
    if (!envId || !boundSlotRegistry) return null
    try {
      return (
        boundSlotRegistry.resolveSlotIdentity?.(envId) ||
        boundSlotRegistry.getByRawId?.(envId) ||
        boundSlotRegistry.getBySlotId?.(`gemini:${envId}`) ||
        null
      )
    } catch {
      return null
    }
  }
  const slotCodeOf = (envId) => slotIdentityOf(envId)?.slot_code || null
  const emitLivePhase = (reqId, patch, overrideRequestLog = null) => {
    if (!reqId || !patch) return
    const rl = resolveRequestLog(overrideRequestLog)
    if (rl && typeof rl.updatePhase === 'function') {
      try {
        rl.updatePhase(reqId, patch)
        return
      } catch {}
    }
    try {
      const liveLogs = getCacheRuntime()?.liveLogs
      if (liveLogs && typeof liveLogs.updatePhase === 'function') {
        liveLogs.updatePhase(reqId, patch)
      }
    } catch {}
  }
  const envOwnerOf = (envId) => {
    if (typeof getEnvOwner === 'function') return getEnvOwner(envId) ?? null
    if (geminiOwnersRepo?.getOwner) return geminiOwnersRepo.getOwner(envId) ?? null
    return null
  }
  const streamHost = callHostStream ?? (callHost === callGeminiHost ? callGeminiHostStream : null)
  const effectiveDirectClient =
    directClient !== undefined
      ? directClient
      : callHost === callGeminiHost && streamHost === callGeminiHostStream
        ? createDirectCragClient({ callHost, now })
        : null
  const effectiveListCacheTtlMs = Number.isFinite(listCacheTtlMs) && listCacheTtlMs > 0 ? Math.floor(listCacheTtlMs) : 0
  // Observability only: dispatched control-plane requests, not worker slots or admission limits.
  const activeRequests = new Map()
  const acquireTurn = createTurnGuard(turnStateClient)
  // Last successful turn per account (ms); a timeout right after a success is request evidence.
  const lastAccountSuccessAt = new Map()
  let hostListCache = null
  let hostListInFlight = null
  let lastEnvironments = Array.isArray(initialEnvironments) ? [...initialEnvironments] : []
  const repeatRateLimitGuard = createRepeatRateLimitGuard()

  // Account-scoped outbound `conversation_id` memory for CRAGGemini tool continuations,
  // Responses `previous_response_id` stickiness, and same-account turn continuity.
  const toolContinuationBindings = new Map()
  const toolContinuationByConvId = new Map()
  const outboundConversationMemory = new Map()
  const responseIdBindings = new Map()
  const sessionPresetBindings = new Map()
  const SESSION_PRESET_TTL_MS = 2 * 60 * 60 * 1000
  const SESSION_PRESET_MAX = 4096
  const geminiToolIdOwners = createToolIdOwnerTracker({ maxEntries: 8192 })

  function pruneSessionPresetBindings(ts) {
    for (const [k, v] of sessionPresetBindings.entries()) {
      if (v.expiresAt <= ts || sessionPresetBindings.size > SESSION_PRESET_MAX) {
        sessionPresetBindings.delete(k)
      } else {
        break
      }
    }
  }

  function resolveOrFreezeSessionPreset({ sessionKey = null, conversationId = null, defaultPreset = 'official_full', ts = now() } = {}) {
    const fallback = normalizeCragGeminiPersonaPreset(defaultPreset)
    const sk = typeof sessionKey === 'string' && sessionKey.trim() ? `s:${sessionKey.trim()}` : null
    const ck =
      typeof conversationId === 'string' && CONV_ID.test(conversationId.trim()) ? `c:${conversationId.trim()}` : null
    if (!sk && !ck) return fallback
    const lookup = (key) => {
      if (!key) return null
      const entry = sessionPresetBindings.get(key)
      if (!entry) return null
      if (entry.expiresAt <= ts) {
        sessionPresetBindings.delete(key)
        return null
      }
      return entry.preset
    }
    const chosen = lookup(ck) || lookup(sk) || fallback
    const touch = (key) => {
      if (!key) return
      sessionPresetBindings.delete(key)
      sessionPresetBindings.set(key, { preset: chosen, expiresAt: ts + SESSION_PRESET_TTL_MS })
    }
    touch(sk)
    touch(ck)
    pruneSessionPresetBindings(ts)
    return chosen
  }

  function rememberSessionPreset(conversationId, preset, ts = now()) {
    if (typeof conversationId !== 'string' || !CONV_ID.test(conversationId.trim())) return
    const key = `c:${conversationId.trim()}`
    sessionPresetBindings.delete(key)
    sessionPresetBindings.set(key, {
      preset: normalizeCragGeminiPersonaPreset(preset),
      expiresAt: ts + SESSION_PRESET_TTL_MS,
    })
    pruneSessionPresetBindings(ts)
  }

  function invalidateCatalogCache() {
    hostListCache = null
    effectiveDirectClient?.invalidate?.()
  }

  const lastPushedQuotaSig = new Map()
  const lastPushedQuotaKeys = new Map()
  let pendingQuotaTelemetryPush = null

  const GEMINI_HARD_DOWN_STATUSES = new Set(['stopped', 'dead', 'error', 'disabled'])

  const lastPushedSchedulableSig = new Map()

  function pushChangedGeminiSchedulableTelemetry(envs) {
    const rt = resolveSchedulerRuntime()
    if (!rt) return
    const updates = []
    const seen = new Set()
    for (const env of envs || []) {
      const envId = String(env?.id || '').trim()
      if (!envId) continue
      seen.add(envId)
      const blockingReason = geminiAccountBlockingFault(env)
      const nextSched = blockingReason ? false : env?.schedulable !== false
      const nextReason = blockingReason || (env?.schedulable === false ? String(env?.unschedulable_reason || '') : '')
      const sig = `${nextSched ? '1' : '0'}:${nextReason}`
      const prevSig = lastPushedSchedulableSig.get(envId)
      if (prevSig === sig) continue
      lastPushedSchedulableSig.set(envId, sig)
      if (!prevSig && nextSched) continue
      updates.push({
        node_key: formatNodeKey('gemini_env', envId),
        schedulable: nextSched,
        unschedulable_reason: nextSched ? null : nextReason || 'unschedulable',
      })
    }
    for (const prevId of [...lastPushedSchedulableSig.keys()]) {
      if (!seen.has(prevId)) lastPushedSchedulableSig.delete(prevId)
    }
    if (!updates.length) return
    if (rt.enqueueTelemetry) {
      try {
        rt.enqueueTelemetry(updates)
      } catch {}
    }
    if (typeof rt.pushTelemetryNow === 'function') {
      void rt.pushTelemetryNow(updates).catch(() => {})
    }
  }

  function geminiAccountBlockingFault(environment) {
    const account = environment?.account
    if (!account || typeof account !== 'object') return null
    if (account.state === 'reauth_required') return 'reauth_required'
    const blockingErr = geminiAccountBlockingErrorReason(account)
    const eligibility = typeof account.eligibility === 'string' ? account.eligibility.trim().toLowerCase() : ''
    const isBlockingEligibility =
      eligibility === 'verification_required' ||
      eligibility === 'ineligible' ||
      eligibility === 'location_unsupported' ||
      account.ineligible === true
    if (!blockingErr && !isBlockingEligibility) return null
    const lastInf = environment?.last_inference
    if (lastInf?.state === 'completed' && lastInf.finished_at && account.checked_at) {
      const checkedMs = Date.parse(account.checked_at)
      const finishedMs = Date.parse(lastInf.finished_at)
      if (Number.isFinite(checkedMs) && Number.isFinite(finishedMs) && finishedMs >= checkedMs) {
        return null
      }
    }
    if (blockingErr) return blockingErr
    if (eligibility === 'verification_required') return 'verification_required'
    if (eligibility === 'location_unsupported') return 'location_unsupported'
    return 'account_ineligible'
  }

  function hasDeterministicUnschedulable(pref) {
    if (!pref || pref.unschedulable == null) return false
    return !isTransientUnschedulableReason(pref.unschedulable_reason || pref.unschedulable?.reason)
  }

  function pushImmediateUnschedulableTelemetry(envId, { schedulable, reason }) {
    if (!envId) return
    const nextSchedulable = Boolean(schedulable)
    const nextReason = nextSchedulable ? null : reason || 'unschedulable'
    const idx = lastEnvironments.findIndex((env) => env?.id === envId)
    let effectiveSchedulable = nextSchedulable
    let effectiveReason = nextReason
    if (idx >= 0) {
      const current = lastEnvironments[idx]
      const baseHealthy = current.healthy !== false && current.enabled !== false
      effectiveSchedulable = Boolean(nextSchedulable && baseHealthy)
      effectiveReason = nextSchedulable
        ? baseHealthy
          ? null
          : current.health_reason || current.unschedulable_reason || 'env_not_ready'
        : nextReason
      lastEnvironments[idx] = {
        ...current,
        runtime_unschedulable_reason: nextSchedulable ? null : nextReason,
        schedulable: effectiveSchedulable,
        unschedulable_reason: effectiveReason,
      }
    }
    const rt = resolveSchedulerRuntime()
    rt?.invalidateGeminiEnvsCache?.()
    const update = {
      node_key: formatNodeKey('gemini_env', envId),
      schedulable: effectiveSchedulable,
      unschedulable_reason: effectiveReason,
    }
    if (rt?.enqueueTelemetry) {
      try {
        rt.enqueueTelemetry([update])
      } catch {}
    }
    if (typeof rt?.pushTelemetryNow === 'function') {
      void rt.pushTelemetryNow([update]).catch(() => {})
    }
    invalidateCatalogCache()
  }

  function pushChangedGeminiQuotaTelemetry(envs, ts = now()) {
    const rt = resolveSchedulerRuntime()
    if (!rt) return null
    const batch = []
    for (const env of envs || []) {
      if (!env?.id) continue
      const prevKeys = lastPushedQuotaKeys.get(env.id) || null
      const quotas = buildGeminiModelGroupQuotas(env.account, ts, { models: env.models || [], prevKeys })
      const sig = JSON.stringify(quotas)
      if (lastPushedQuotaSig.get(env.id) === sig) continue
      lastPushedQuotaSig.set(env.id, sig)
      lastPushedQuotaKeys.set(env.id, new Set(Object.keys(quotas)))
      batch.push({
        node_key: formatNodeKey('gemini_env', env.id),
        model_group_quotas: quotas,
      })
    }
    if (!batch.length) return null
    if (typeof rt.pushTelemetryNow === 'function') {
      const p = rt.pushTelemetryNow(batch).catch(() => {})
      pendingQuotaTelemetryPush = p
      p.finally(() => {
        if (pendingQuotaTelemetryPush === p) pendingQuotaTelemetryPush = null
      })
      return p
    }
    rt.enqueueTelemetry?.(batch)
    return null
  }

  function turnEgressDigest(environment) {
    const egress = environment.computer_profile?.egress
    const ip = egress?.request_ip_address || egress?.bound_ip
    return ip ? { turn_egress_digest: crypto.createHash('sha256').update(`ip:${ip}`).digest('hex') } : {}
  }

  function updateCachedEnvironments(rawEnvs, payloadMode = 'legacy_release', { oauthRuntimeIssue = false } = {}) {
    if (!Array.isArray(rawEnvs)) return
    const next = []
    const poolPolicy = currentPolicy().pool
    const defaultMaxSessions = poolPolicy.max_sessions_per_account ?? poolPolicy.max_concurrency_per_account
    for (const environment of rawEnvs) {
      if (!environment || typeof environment.id !== 'string' || !ID.test(environment.id)) continue
      const envOwner = envOwnerOf(environment.id)
      const pref = slotPrefs?.resolved?.(environment.id) ?? null
      const authMethod = environment.auth_method === 'api_key' ? 'api_key' : 'oauth'
      const admission = checkEnvironmentLicense({ ...environment, auth_method: authMethod }, payloadMode)
      let proxyReady = typeof environment.proxy_id === 'string' && ID.test(environment.proxy_id)
      if (proxyReady && resolveProxy) {
        try {
          resolveProxy(environment.proxy_id, envOwner)
        } catch {
          proxyReady = false
        }
      }
      const models = Array.isArray(environment.models)
        ? environment.models.filter((m) => typeof m === 'string' && MODEL.test(m))
        : []
      const envStatus = typeof environment.status === 'string' ? environment.status.trim().toLowerCase() : ''
      const envDisabled = environment.disabled === true || environment.auth_state === 'disabled'
      const envHardDown = envDisabled || GEMINI_HARD_DOWN_STATUSES.has(envStatus)
      const envOauthRuntimeIssue = Boolean(authMethod === 'oauth' && oauthRuntimeIssue)
      const accountFault = geminiAccountBlockingFault(environment)
      const healthy =
        !envHardDown &&
        !envOauthRuntimeIssue &&
        !accountFault &&
        environment.auth_state === 'authorized' &&
        environment.oauth_imported !== true &&
        environment.models_discovered === true &&
        models.length > 0
      const healthReason = envDisabled
        ? 'disabled'
        : envHardDown
          ? `env_${envStatus}`
          : envOauthRuntimeIssue
            ? 'oauth_runtime_issue'
            : accountFault
              ? accountFault
              : healthy
                ? null
                : environment.auth_state && environment.auth_state !== 'authorized'
                  ? `auth_${environment.auth_state}`
                  : environment.oauth_imported === true
                    ? 'oauth_imported'
                    : 'env_not_ready'
      const detUnsched = hasDeterministicUnschedulable(pref)
      const schedulable = Boolean(healthy && (!pref || (pref.schedulable !== false && !detUnsched)))
      const unschedulableReason = detUnsched
        ? pref?.unschedulable_reason
        : pref?.schedulable === false
          ? 'manual_off'
          : healthReason
      const slotIdent = slotIdentityOf(environment.id)
      const envEmail =
        environment.email ||
        environment.account?.email ||
        environment.account?.principal_email ||
        environment.computer_profile?.account?.principal_email ||
        slotIdent?.email ||
        null
      const envName =
        pref?.display_name || environment.display_name || environment.name || slotIdent?.display_name || null
      const envSlotCode = environment.slot_code || slotIdent?.slot_code || null
      next.push({
        id: environment.id,
        proxy_id: environment.proxy_id,
        ...turnEgressDigest(environment),
        name: envName,
        email: envEmail,
        slot_code: envSlotCode,
        owner_user_id: envOwner,
        auth_method: authMethod,
        auth_state: environment.auth_state || null,
        status: envStatus || null,
        disabled: envDisabled,
        oauth_imported: environment.oauth_imported === true,
        plan: environment.account?.plan || null,
        plan_id: environment.account?.plan_id || null,
        schedule_level: pref?.schedule_level ?? environment.schedule_level ?? 5,
        weight: pref?.weight ?? environment.weight ?? DEFAULT_GEMINI_WEIGHT,
        max_concurrency: normalizeConcurrency(environment.max_concurrency, poolPolicy.max_concurrency_per_account),
        max_sessions: normalizeConcurrency(environment.max_sessions, defaultMaxSessions),
        models,
        account: projectGeminiQuotaAccount(environment.account),
        enabled: !envDisabled,
        healthy,
        health_reason: healthReason,
        runtime_unschedulable_reason: null,
        schedulable,
        unschedulable_reason: unschedulableReason,
        proxy_ready: proxyReady,
        license_ok: admission.ok === true,
        ...(typeof environment.kernel_busy === 'boolean' ? { kernel_busy: environment.kernel_busy } : {}),
        ...(typeof environment.memory_pressure === 'boolean' ? { memory_pressure: environment.memory_pressure } : {}),
        ...(typeof environment.circuit_open === 'boolean' ? { circuit_open: environment.circuit_open } : {}),
        ...(Number.isFinite(Number(environment.active_turns))
          ? { active_turns: Number(environment.active_turns) }
          : {}),
        ...(Number.isFinite(Number(environment.queued_turns))
          ? { queued_turns: Number(environment.queued_turns) }
          : {}),
        ...(Number.isFinite(Number(environment.runtime_max_concurrency))
          ? { runtime_max_concurrency: Number(environment.runtime_max_concurrency) }
          : {}),
      })
    }
    lastEnvironments = next
    resolveSchedulerRuntime()?.invalidateGeminiEnvsCache?.()
    pushChangedGeminiQuotaTelemetry(next)
    pushChangedGeminiSchedulableTelemetry(next)
  }

  async function fetchHostList({ force = false } = {}) {
    if (!force && effectiveListCacheTtlMs > 0 && hostListCache) {
      if (now() - hostListCache.fetchedAt < effectiveListCacheTtlMs) {
        return hostListCache.view
      }
    }
    if (!force && hostListInFlight) {
      return hostListInFlight
    }
    const pending = Promise.resolve()
      .then(() => callHost('list', {}))
      .then(async (view) => {
        if (Array.isArray(view?.environments)) {
          const payloadMode = view.payload_mode === 'crag_subscription' ? 'crag_subscription' : 'legacy_release'
          updateCachedEnvironments(view.environments, payloadMode, {
            oauthRuntimeIssue: Boolean(view.oauth_runtime_issue),
          })
          if (pendingQuotaTelemetryPush) {
            await pendingQuotaTelemetryPush.catch(() => {})
          }
          if (effectiveListCacheTtlMs > 0) {
            hostListCache = { view, fetchedAt: now() }
          }
        }
        return view
      })
      .finally(() => {
        if (hostListInFlight === pending) hostListInFlight = null
      })
    if (!force) hostListInFlight = pending
    return pending
  }

  function resolveToolContinuation(callIds, ts) {
    if (!Array.isArray(callIds) || !callIds.length) return null
    for (let i = callIds.length - 1; i >= 0; i -= 1) {
      const cid = callIds[i]
      if (typeof cid !== 'string' || !cid) continue
      const entry = toolContinuationBindings.get(cid)
      if (!entry) continue
      if (entry.expiresAt <= ts) {
        toolContinuationBindings.delete(cid)
        continue
      }
      entry.expiresAt = ts + TOOL_CONTINUATION_TTL_MS
      toolContinuationBindings.delete(cid)
      toolContinuationBindings.set(cid, entry)
      return entry
    }
    return null
  }

  function resolveToolContinuationByConvId(conversationId, ts) {
    if (typeof conversationId !== 'string' || !CONV_ID.test(conversationId)) return null
    const entry = toolContinuationByConvId.get(conversationId)
    if (!entry) return null
    if (entry.expiresAt <= ts) {
      toolContinuationByConvId.delete(conversationId)
      return null
    }
    entry.expiresAt = ts + TOOL_CONTINUATION_TTL_MS
    toolContinuationByConvId.delete(conversationId)
    toolContinuationByConvId.set(conversationId, entry)
    return entry
  }

  function clearToolContinuation(callIds, conversationId = null) {
    if (Array.isArray(callIds)) {
      for (const cid of callIds) {
        if (typeof cid === 'string' && cid) toolContinuationBindings.delete(cid)
      }
    }
    if (typeof conversationId === 'string' && CONV_ID.test(conversationId)) {
      toolContinuationByConvId.delete(conversationId)
    }
  }

  function recordToolContinuation(
    accountId,
    collected,
    ts,
    consumedCallIds = [],
    stickyKey = null,
    parentRequestId = null,
    sessionId = null,
    previousConversationId = null,
    toolSeedKey = null,
  ) {
    if (Array.isArray(consumedCallIds)) {
      for (const cid of consumedCallIds) {
        if (typeof cid === 'string' && cid) toolContinuationBindings.delete(cid)
      }
    }
    const meta = collected?.meta
    if (
      !meta?.awaitingToolResults ||
      !meta.conversationId ||
      !CONV_ID.test(meta.conversationId) ||
      !Array.isArray(collected?.toolCalls) ||
      !collected.toolCalls.length
    ) {
      if (typeof meta?.conversationId === 'string' && CONV_ID.test(meta.conversationId)) {
        toolContinuationByConvId.delete(meta.conversationId)
      }
      if (typeof previousConversationId === 'string' && CONV_ID.test(previousConversationId)) {
        toolContinuationByConvId.delete(previousConversationId)
      }
      return
    }
    const keysToInsert = []
    for (const tc of collected.toolCalls) {
      if (typeof tc?.id === 'string' && tc.id && !keysToInsert.includes(tc.id)) keysToInsert.push(tc.id)
      if (typeof tc?.signedId === 'string' && tc.signedId && !keysToInsert.includes(tc.signedId)) {
        keysToInsert.push(tc.signedId)
      }
    }
    const entry = {
      accountId,
      conversationId: meta.conversationId,
      stickyKey,
      sessionId: typeof sessionId === 'string' && sessionId.trim() ? sessionId.trim() : null,
      parentRequestId: parentRequestId || null,
      toolSeedKey: typeof toolSeedKey === 'string' && toolSeedKey.trim() ? toolSeedKey.trim() : null,
      expiresAt: ts + TOOL_CONTINUATION_TTL_MS,
    }
    toolContinuationByConvId.delete(meta.conversationId)
    if (toolContinuationByConvId.size >= TOOL_CONTINUATION_MAX) {
      for (const [k, v] of toolContinuationByConvId.entries()) {
        if (v.expiresAt <= ts) toolContinuationByConvId.delete(k)
      }
      while (toolContinuationByConvId.size >= TOOL_CONTINUATION_MAX) {
        const oldestKey = toolContinuationByConvId.keys().next().value
        toolContinuationByConvId.delete(oldestKey)
      }
    }
    toolContinuationByConvId.set(meta.conversationId, entry)
    if (!keysToInsert.length) return
    for (const cid of keysToInsert) toolContinuationBindings.delete(cid)
    if (toolContinuationBindings.size + keysToInsert.length > TOOL_CONTINUATION_MAX) {
      for (const [k, v] of toolContinuationBindings.entries()) {
        if (v.expiresAt <= ts) toolContinuationBindings.delete(k)
      }
      while (
        toolContinuationBindings.size > 0 &&
        toolContinuationBindings.size + keysToInsert.length > TOOL_CONTINUATION_MAX
      ) {
        const oldestKey = toolContinuationBindings.keys().next().value
        toolContinuationBindings.delete(oldestKey)
      }
    }
    for (const cid of keysToInsert) {
      toolContinuationBindings.set(cid, entry)
    }
  }

  function getConversationMemory(stickyKey, ts) {
    if (!stickyKey) return null
    const entry = outboundConversationMemory.get(stickyKey)
    if (!entry) return null
    if (entry.expiresAt <= ts) {
      outboundConversationMemory.delete(stickyKey)
      return null
    }
    entry.expiresAt = ts + CONV_MEMORY_TTL_MS
    outboundConversationMemory.delete(stickyKey)
    outboundConversationMemory.set(stickyKey, entry)
    return entry
  }

  function rememberConversation(
    stickyKey,
    accountId,
    outboundConversationId,
    ts,
    extraUsedIds = null,
    recoveryEpoch = 0,
    { purified = false, toolSeedKey = null } = {},
  ) {
    if (!stickyKey) return
    const prev = outboundConversationMemory.get(stickyKey)
    if (prev) {
      outboundConversationMemory.delete(stickyKey)
    } else if (outboundConversationMemory.size >= CONV_MEMORY_MAX) {
      for (const [k, v] of outboundConversationMemory.entries()) {
        if (v.expiresAt <= ts) outboundConversationMemory.delete(k)
      }
      while (outboundConversationMemory.size >= CONV_MEMORY_MAX) {
        const oldestKey = outboundConversationMemory.keys().next().value
        outboundConversationMemory.delete(oldestKey)
      }
    }
    const usedConversationIds = new Set(prev?.usedConversationIds || [])
    if (extraUsedIds) {
      for (const cid of extraUsedIds) {
        if (typeof cid === 'string' && CONV_ID.test(cid)) usedConversationIds.add(cid)
      }
    }
    if (typeof outboundConversationId === 'string' && CONV_ID.test(outboundConversationId)) {
      usedConversationIds.add(outboundConversationId)
    }
    while (usedConversationIds.size > MAX_TRACKED_CONVERSATION_IDS) {
      const oldest = usedConversationIds.values().next().value
      usedConversationIds.delete(oldest)
    }
    const resolvedOutboundConvId =
      typeof outboundConversationId === 'string' && CONV_ID.test(outboundConversationId)
        ? outboundConversationId
        : prev?.accountId === accountId
          ? prev.outboundConversationId || null
          : null
    const nextEpoch = Math.max(Number(prev?.recoveryEpoch) || 0, Number(recoveryEpoch) || 0)
    const nextPurified = Boolean(purified || (prev?.accountId === accountId && prev?.purified))
    const nextToolSeedKey =
      typeof toolSeedKey === 'string' && toolSeedKey.trim()
        ? toolSeedKey.trim()
        : prev?.accountId === accountId
          ? prev?.toolSeedKey || null
          : null
    outboundConversationMemory.set(stickyKey, {
      accountId,
      lastAccountId: accountId,
      outboundConversationId: resolvedOutboundConvId,
      usedConversationIds,
      recoveryEpoch: nextEpoch,
      purified: nextPurified,
      toolSeedKey: nextToolSeedKey,
      pendingReset: false,
      expiresAt: ts + CONV_MEMORY_TTL_MS,
    })
  }

  function invalidateConversationBinding(stickyKey, failedConversationId, ts, { pendingReset = true } = {}) {
    if (!stickyKey) return
    const prev = outboundConversationMemory.get(stickyKey)
    if (prev) {
      outboundConversationMemory.delete(stickyKey)
    } else if (outboundConversationMemory.size >= CONV_MEMORY_MAX) {
      for (const [k, v] of outboundConversationMemory.entries()) {
        if (v.expiresAt <= ts) outboundConversationMemory.delete(k)
      }
      while (outboundConversationMemory.size >= CONV_MEMORY_MAX) {
        const oldestKey = outboundConversationMemory.keys().next().value
        outboundConversationMemory.delete(oldestKey)
      }
    }
    const usedConversationIds = new Set(prev?.usedConversationIds || [])
    if (typeof prev?.outboundConversationId === 'string' && CONV_ID.test(prev.outboundConversationId)) {
      usedConversationIds.add(prev.outboundConversationId)
    }
    if (typeof failedConversationId === 'string' && CONV_ID.test(failedConversationId)) {
      usedConversationIds.add(failedConversationId)
    }
    while (usedConversationIds.size > MAX_TRACKED_CONVERSATION_IDS) {
      const oldest = usedConversationIds.values().next().value
      usedConversationIds.delete(oldest)
    }
    outboundConversationMemory.set(stickyKey, {
      accountId: null,
      lastAccountId: prev?.accountId || prev?.lastAccountId || null,
      outboundConversationId: null,
      usedConversationIds,
      recoveryEpoch: Number(prev?.recoveryEpoch) || 0,
      purified: Boolean(prev?.purified),
      pendingReset: Boolean(pendingReset),
      expiresAt: ts + CONV_MEMORY_TTL_MS,
    })
  }

  function clearConversationMemory(stickyKey) {
    if (stickyKey) outboundConversationMemory.delete(stickyKey)
  }

  function responseIdBindingKey({ ownerScope = null, poolId = '', apiKeyId = '', responseId = '' } = {}) {
    const rid = typeof responseId === 'string' ? responseId.trim() : ''
    if (!rid) return null
    return `${ownerScopeKey(ownerScope)}|${String(poolId || '')}|${String(apiKeyId || '')}|${rid}`
  }

  function resolveResponseIdBinding(scopeArgs, ts) {
    const key = responseIdBindingKey(scopeArgs)
    if (!key) return null
    const entry = responseIdBindings.get(key)
    if (!entry) return null
    if (entry.expiresAt <= ts) {
      responseIdBindings.delete(key)
      return null
    }
    entry.expiresAt = ts + RESPONSE_ID_BINDING_TTL_MS
    responseIdBindings.delete(key)
    responseIdBindings.set(key, entry)
    return entry
  }

  function recordResponseIdBinding(scopeArgs, { accountId, conversationId, sessionId = null }, ts) {
    const key = responseIdBindingKey(scopeArgs)
    if (!key || !accountId) return
    if (responseIdBindings.has(key)) {
      responseIdBindings.delete(key)
    } else if (responseIdBindings.size >= RESPONSE_ID_BINDING_MAX) {
      for (const [k, v] of responseIdBindings.entries()) {
        if (v.expiresAt <= ts) responseIdBindings.delete(k)
      }
      while (responseIdBindings.size >= RESPONSE_ID_BINDING_MAX) {
        const oldestKey = responseIdBindings.keys().next().value
        responseIdBindings.delete(oldestKey)
      }
    }
    responseIdBindings.set(key, {
      accountId,
      conversationId: typeof conversationId === 'string' && CONV_ID.test(conversationId) ? conversationId : null,
      sessionId: typeof sessionId === 'string' && sessionId.trim() ? sessionId.trim() : null,
      expiresAt: ts + RESPONSE_ID_BINDING_TTL_MS,
    })
  }

  function currentPolicy() {
    const raw = typeof getRoutingConfig === 'function' ? getRoutingConfig()?.gemini : null
    return raw ? normalizeGeminiRouting(raw) : DEFAULT_GEMINI_ROUTING
  }

  function checkEnvironmentLicense(environment, payloadMode) {
    if (environment.auth_method === 'api_key') return { ok: true, seat_required: false }
    if (cragSubscription?.checkAdmission) {
      return cragSubscription.checkAdmission(environment, { payloadMode })
    }
    if (payloadMode !== 'crag_subscription' && !environment.crag_license) {
      return { ok: true, seat_required: false }
    }
    if (environment.crag_license?.valid === true) {
      return { ok: true, seat_required: true }
    }
    const licCode = typeof environment.crag_license?.code === 'string' ? environment.crag_license.code : null
    if (licCode && Object.hasOwn(FAILURES, licCode)) {
      const [status, message] = FAILURES[licCode]
      return { ok: false, status, code: licCode, message }
    }
    return {
      ok: false,
      status: 403,
      code: 'license_required',
      message: FAILURES.license_required[1],
    }
  }

  function recordAccountUsage(apiKeyRecord, model, usage, { via = null } = {}) {
    if (!apiKeyRecord || !apiKeyStore?.recordUsage) return
    const multiplier = groupsRepo?.rateMultiplier?.(apiKeyRecord.group_id ?? 1) ?? 1
    const cacheRead = usage.cache_read_input_tokens ?? usage.cache_read_tokens ?? 0
    const cacheWrite = usage.cache_creation_input_tokens ?? usage.cache_creation_tokens ?? 0
    apiKeyStore.recordUsage(
      apiKeyRecord,
      {
        input_tokens: usage.input_tokens || 0,
        output_tokens: usage.output_tokens || 0,
        ...(cacheRead ? { cache_read_input_tokens: cacheRead } : {}),
        ...(cacheWrite ? { cache_creation_input_tokens: cacheWrite } : {}),
        ...(usage.reasoning_tokens ? { reasoning_tokens: usage.reasoning_tokens } : {}),
      },
      { model, rateMultiplier: multiplier, via },
    )
  }

  async function ensureEnvironmentsSynced(rt, accounts) {
    if (!rt || !accounts.length) return
    const snapNodes = rt.lastSnapshot?.nodes
    const existingKeys = new Set(Array.isArray(snapNodes) ? snapNodes.map((n) => n.node_key) : [])
    const missing = accounts.some(({ account }) => !existingKeys.has(formatNodeKey('gemini_env', account.id)))
    if (missing) {
      const poolPolicy = currentPolicy().pool
      const defaultMaxSessions = poolPolicy.max_sessions_per_account ?? poolPolicy.max_concurrency_per_account
      if (lastEnvironments.length === 0) {
        lastEnvironments = accounts.map(({ account }) => {
          const blockingFault = geminiAccountBlockingFault({
            account,
            last_inference: account.last_inference,
          })
          return {
            id: account.id,
            proxy_id: account.proxy_id,
            ...turnEgressDigest(account),
            name: account.name || null,
            email: account.email || null,
            owner_user_id: envOwnerOf(account.id),
            auth_method: account.auth_method || 'oauth',
            plan: account.plan || account.account?.plan || null,
            plan_id: account.plan_id || account.account?.plan_id || null,
            schedule_level: account.schedule_level ?? 5,
            weight: account.weight ?? DEFAULT_GEMINI_WEIGHT,
            max_concurrency: account.max_concurrency ?? DEFAULT_CONCURRENCY,
            max_sessions: account.max_sessions ?? defaultMaxSessions ?? DEFAULT_CONCURRENCY,
            models: account.models || [],
            account: projectGeminiQuotaAccount(account),
            enabled: true,
            healthy: !blockingFault,
            schedulable: !blockingFault,
            ...(blockingFault ? { unschedulable_reason: blockingFault } : {}),
            proxy_ready: true,
            license_ok: true,
          }
        })
      }
      if (typeof rt.syncConfigNow === 'function') {
        await rt.syncConfigNow('gemini_env_discovery')
      }
      if (typeof rt.pushTelemetryNow === 'function') {
        await rt.pushTelemetryNow()
      }
      return
    }
    if (pendingQuotaTelemetryPush) {
      await pendingQuotaTelemetryPush.catch(() => {})
    }
  }

  /**
   * Fetch the authoritative live node state directly from Rust `kin-scheduler`:
   * the cached snapshot may predate a ban or 429 cooldown written a moment ago.
   */
  async function readAuthoritativeLiveNode(envId) {
    const live = await resolveSchedulerRuntime()
      ?.fetchAuthoritativeLiveSnapshot?.()
      .catch(() => null)
    if (!live?.ok) return null
    const nodeKey = formatNodeKey('gemini_env', envId)
    const node = Array.isArray(live.snapshot?.nodes)
      ? live.snapshot.nodes.find((item) => item?.node_key === nodeKey)
      : null
    return node || null
  }

  /**
   * Whether Rust holds a permanent ban on the account: true / false, or null when it cannot be read.
   */
  async function readPermanentBan(envId) {
    const node = await readAuthoritativeLiveNode(envId)
    if (!node) return null
    return node.permanent_unschedulable === true
  }

  /**
   * Lift recoverable cooldowns after a healthy account check. A permanently banned account still
   * answers passive metadata/quota checks with `state: 'ok'`, and active quota (`quota_exhausted` /
   * `rate_limit_429`) or runtime inference (`http_5xx` / `timeout`) cooldowns must not be wiped by
   * a passive metadata poll; preserve them until natural expiry, real inference recovery, or
   * explicit operator unrest, while still allowing verified `auth_error` (e.g. `VALIDATION_REQUIRED`
   * after verification) to recover.
   */
  async function unrestAfterHealthyCheck(envId) {
    const node = await readAuthoritativeLiveNode(envId)
    if (!node || node.permanent_unschedulable === true) return
    const unschedReason = String(node.unschedulable_reason || '')
      .trim()
      .toLowerCase()
    const unavailReasons = Array.isArray(node.unavailable_reasons)
      ? node.unavailable_reasons.map((r) =>
          String(r || '')
            .trim()
            .toLowerCase(),
        )
      : []
    if (
      unschedReason === 'account_tos_disabled' ||
      unschedReason === 'account_suspended' ||
      unavailReasons.includes('permanent_ban')
    ) {
      return
    }
    const tsNow = now()
    const cooldownReason = String(node.node_cooldown_reason || node.cooldown_reason || '')
      .trim()
      .toLowerCase()
    const cooldownLeftMs = Number(node.cooldown_left_ms) || 0
    const cooldownUntilMs = Number(node.node_cooldown_until_ms || node.cooldown_until_ms) || 0
    const nodeCooldownActive = cooldownLeftMs > 0 || (cooldownUntilMs > 0 && cooldownUntilMs > tsNow)
    const isProtectedNodeCooldown =
      cooldownReason === 'quota_exhausted' ||
      cooldownReason === 'rate_limit_429' ||
      cooldownReason === 'timeout' ||
      cooldownReason.startsWith('http_5')
    if (isProtectedNodeCooldown && (nodeCooldownActive || Number(node.sink_seq) > 0)) {
      return
    }
    const activeModelCooldowns = Array.isArray(node.model_cooldowns)
      ? node.model_cooldowns.filter(
          (entry) => entry && (Number(entry.cooldown_left_ms) > 0 || Number(entry.cooldown_until_ms) > tsNow),
        )
      : []
    const hasProtectedModelCooldown =
      activeModelCooldowns.some((entry) => {
        const r = String(entry.reason || '').trim()
        return r === 'quota_exhausted' || r === 'rate_limit_429'
      }) ||
      (activeModelCooldowns.length === 0 && Number(node.active_model_cooldowns) > 0)
    const rt = resolveSchedulerRuntime()
    if (!rt?.unrestNode) return
    const nodeKey = formatNodeKey('gemini_env', envId)
    const isAuthDeadLocked =
      node.schedulable === false && (unschedReason === 'auth_dead' || unavailReasons.includes('auth_dead'))
    if (hasProtectedModelCooldown) {
      // Preserve active family/group 429 & `quota_exhausted` cooldowns; only lift non-quota node/model faults
      // or a stale dataplane `auth_dead` lock after a healthy metadata check.
      if (isAuthDeadLocked || ((nodeCooldownActive || Number(node.sink_seq) > 0) && !isProtectedNodeCooldown)) {
        await rt.unrestNode(nodeKey, { modelScope: '*', clearDbPenalties: true })
      }
      for (const entry of activeModelCooldowns) {
        const r = String(entry.reason || '').trim()
        if (r !== 'quota_exhausted' && r !== 'rate_limit_429' && entry.model_scope) {
          await rt.unrestNode(nodeKey, { modelScope: String(entry.model_scope), clearDbPenalties: true })
        }
      }
      return
    }
    if (
      node.availability_state === 'available' &&
      !isAuthDeadLocked &&
      !nodeCooldownActive &&
      !(Number(node.sink_seq) > 0) &&
      activeModelCooldowns.length === 0
    ) {
      return
    }
    await rt.unrestNode(nodeKey, { clearDbPenalties: true })
  }

  return {
    setSchedulerRuntime(rt) {
      boundSchedulerRuntime = rt || null
    },

    setLifecycleTracker(tracker) {
      boundLifecycleTracker = tracker || null
    },

    setSlotRegistry(registry) {
      boundSlotRegistry = registry || null
    },

    setDeadSlotReaper(reaper) {
      boundDeadSlotReaper = reaper || null
    },

    setRequestLog(rl) {
      boundRequestLog = rl || null
    },

    boundProxyIp(environment) {
      if (typeof resolveProxyIp !== 'function' || !environment?.proxy_id) return null
      return resolveProxyIp(environment.proxy_id, envOwnerOf(environment.id))
    },

    listEnvironments() {
      if (!boundSlotRegistry && !slotPrefs) return lastEnvironments
      return lastEnvironments.map((env) => {
        if (!env?.id) return env
        const ident = boundSlotRegistry ? slotIdentityOf(env.id) : null
        const pref = slotPrefs?.resolved?.(env.id) ?? null
        if (!ident && !pref) return env
        const detUnsched = hasDeterministicUnschedulable(pref)
        const runtimeReason = env.runtime_unschedulable_reason || null
        const baseHealthy = env.healthy !== false && env.enabled !== false && !runtimeReason
        const schedulable = pref
          ? Boolean(baseHealthy && pref.schedulable !== false && !detUnsched)
          : Boolean(baseHealthy && env.schedulable !== false)
        const unschedulableReason = detUnsched
          ? pref.unschedulable_reason
          : pref?.schedulable === false
            ? 'manual_off'
            : runtimeReason
              ? runtimeReason
              : env.enabled === false
                ? 'disabled'
                : env.healthy === false
                  ? env.health_reason || env.unschedulable_reason || 'env_not_ready'
                  : env.schedulable === false
                    ? env.unschedulable_reason || 'schedulable_false'
                    : null
        return {
          ...env,
          ...(ident
            ? {
                name: env.name || ident.display_name || null,
                email: env.email || ident.email || null,
                slot_code: env.slot_code || ident.slot_code || null,
              }
            : {}),
          ...(pref?.weight != null ? { weight: pref.weight } : {}),
          schedulable,
          unschedulable_reason: unschedulableReason,
        }
      })
    },

    cooldownSnapshot() {
      // Cooldown state lives exclusively in Rust `kin-scheduler`.
      return { groups: {}, models: {}, accounts: {} }
    },

    environmentRestriction(envId, ts = now()) {
      if (!envId) {
        return { restriction: null, circuit: null, liveUnschedulable: null, modelCooldowns: [], liveNode: null }
      }
      const live = resolveSchedulerRuntime()?.liveNodeState?.(formatNodeKey('gemini_env', envId), ts) || null
      const modelCooldowns = Array.isArray(live?.model_cooldowns)
        ? live.model_cooldowns.filter((m) => m && (Number(m.cooldown_until_ms) > ts || Number(m.cooldown_left_ms) > 0))
        : []
      if (live?.permanent_unschedulable === true) {
        const reason = live.permanent_reason || live.unschedulable_reason || 'permanent_unschedulable'
        return {
          restriction: {
            reason,
            text:
              reason === 'permanent_ban' || reason === 'account_suspended' || reason === 'account_tos_disabled'
                ? '账号永久不可调度'
                : '不可调度',
            until: null,
            permanent: true,
          },
          circuit: null,
          liveUnschedulable: {
            reason,
            permanent: true,
          },
          modelCooldowns,
          liveNode: live,
        }
      }
      if (live?.in_cooldown) {
        return {
          restriction: {
            reason: live.cooldown_reason || 'cooldown',
            text:
              live.cooldown_reason === 'quota' || live.cooldown_reason === 'quota_exhausted' ? '额度冷却' : '冷却中',
            until: live.cooldown_until_ms || null,
          },
          circuit: null,
          liveUnschedulable: null,
          modelCooldowns,
          liveNode: live,
        }
      }
      if (live?.probe_in_flight) {
        return {
          restriction: { reason: 'probe_in_flight', text: '探测恢复中', until: null },
          circuit: null,
          liveUnschedulable: null,
          modelCooldowns,
          liveNode: live,
        }
      }
      return { restriction: null, circuit: null, liveUnschedulable: null, modelCooldowns, liveNode: live }
    },

    async clearRestriction(envId, { permanentOnly = false, clearBan = false } = {}) {
      if (!envId) return { cleared: false }
      if (!permanentOnly) {
        slotPrefs?.clearUnschedulable?.(envId)
      }
      const rt = resolveSchedulerRuntime()
      const nodeKey = formatNodeKey('gemini_env', envId)
      if (rt?.unrestNode) {
        const opts = {
          clearDbPenalties: true,
          ...(permanentOnly ? { permanentOnly: true } : {}),
          ...(clearBan ? { clearBan: true } : {}),
        }
        try {
          await rt.unrestNode(nodeKey, opts)
        } catch {}
      }
      // Rolling-upgrade compatibility (Contract C): clear legacy CRAGGemini CooldownRegistry when the
      // active kernel has not advertised `external_scheduler_ssot_v1`.
      if (!permanentOnly && effectiveDirectClient?.hasExternalSchedulerSsot?.(envId) !== true) {
        try {
          await callHost('daemon-action', {
            action: 'account_lifecycle',
            account_id: envId,
            lifecycle_action: 'reset_circuit',
          })
        } catch {}
      }
      const pref = slotPrefs?.resolved?.(envId) ?? null
      const cachedIdx = lastEnvironments.findIndex((env) => env?.id === envId)
      const cachedEnv = cachedIdx >= 0 ? lastEnvironments[cachedIdx] : null
      const envHealthy = cachedEnv ? cachedEnv.healthy !== false && cachedEnv.enabled !== false : true
      const prefBlocks = Boolean(pref && (pref.schedulable === false || pref.unschedulable != null))
      const effectiveSchedulable = Boolean(envHealthy && !prefBlocks)
      const effectiveReason =
        pref?.unschedulable_reason ||
        (pref?.schedulable === false
          ? 'manual_off'
          : envHealthy
            ? null
            : cachedEnv?.health_reason || cachedEnv?.unschedulable_reason || 'env_not_ready')
      if (cachedIdx >= 0) {
        lastEnvironments[cachedIdx] = {
          ...lastEnvironments[cachedIdx],
          runtime_unschedulable_reason: null,
          schedulable: effectiveSchedulable,
          unschedulable_reason: effectiveReason,
        }
      }
      if (rt?.enqueueTelemetry) {
        rt.enqueueTelemetry([
          {
            node_key: nodeKey,
            schedulable: effectiveSchedulable,
            unschedulable_reason: effectiveReason,
          },
        ])
      }
      if (rt?.pushTelemetryNow) {
        try {
          await rt.pushTelemetryNow()
        } catch {}
      }
      invalidateCatalogCache()
      return { cleared: true }
    },

    /** Operator turned scheduling back on: lift a permanent ban, leave ordinary cooldowns running. */
    async clearPermanentBan(envId) {
      if (!envId || (await readPermanentBan(envId)) === false) return { cleared: false }
      return this.clearRestriction(envId, { permanentOnly: true })
    },

    syncAccountQuotaState(envId, account) {
      if (!envId || !account || typeof account !== 'object') return { clearedModels: 0, clearedGroups: 0 }
      const ts = now()
      const projected = projectGeminiQuotaAccount(account)
      const idx = lastEnvironments.findIndex((env) => env?.id === envId)
      const pref = slotPrefs?.resolved?.(envId) ?? null
      const prefBlocks = Boolean(pref && (pref.schedulable === false || pref.unschedulable != null))
      const blockingErr = geminiAccountBlockingErrorReason(account)
      const blockingAccountFault =
        Boolean(blockingErr) ||
        account.eligibility === 'verification_required' ||
        account.eligibility === 'ineligible' ||
        account.eligibility === 'location_unsupported' ||
        account.ineligible === true
      const healthy = !blockingAccountFault && (account.state === 'ok' || account.state === 'partial')
      const cachedEnv = idx >= 0 ? lastEnvironments[idx] : null
      const envHealthy = cachedEnv ? cachedEnv.healthy !== false && cachedEnv.enabled !== false : true
      const effectiveSchedulable = Boolean(healthy && envHealthy && !prefBlocks)
      const blockingReason =
        blockingErr ||
        (account.eligibility === 'verification_required'
          ? 'verification_required'
          : account.eligibility === 'location_unsupported'
            ? 'location_unsupported'
            : account.eligibility === 'ineligible' || account.ineligible === true
              ? 'account_ineligible'
              : String(account.eligibility || account.state || 'reauth_required'))
      const effectiveReason = !healthy
        ? blockingReason
        : pref?.unschedulable_reason ||
          (pref?.schedulable === false
            ? 'manual_off'
            : envHealthy
              ? null
              : cachedEnv?.health_reason || cachedEnv?.unschedulable_reason || 'env_not_ready')
      if (idx >= 0) {
        lastEnvironments[idx] = {
          ...lastEnvironments[idx],
          account: projected,
          ...(healthy || blockingAccountFault
            ? {
                runtime_unschedulable_reason: blockingAccountFault ? blockingReason : null,
                schedulable: effectiveSchedulable,
                unschedulable_reason: effectiveReason,
              }
            : {}),
        }
      }
      const rt = resolveSchedulerRuntime()
      rt?.invalidateGeminiEnvsCache?.()
      if (healthy && !prefBlocks) void unrestAfterHealthyCheck(envId).catch(() => {})
      const prevKeys = lastPushedQuotaKeys.get(envId) || null
      const models = idx >= 0 ? lastEnvironments[idx]?.models || [] : []
      const modelGroupQuotas = buildGeminiModelGroupQuotas(projected, ts, { models, prevKeys })
      lastPushedQuotaSig.set(envId, JSON.stringify(modelGroupQuotas))
      lastPushedQuotaKeys.set(envId, new Set(Object.keys(modelGroupQuotas)))
      const hasQuotaUpdate = Object.keys(modelGroupQuotas).length > 0
      // Never overwrite manual `schedulable=false` or non-auto-recoverable `slotPrefs.unschedulable`
      // with `schedulable: true`, and never mark unschedulable on transient check errors;
      // raw `model_group_quotas` telemetry always flows to Rust for native quota gating.
      if (healthy || blockingAccountFault || hasQuotaUpdate) {
        const update = {
          node_key: formatNodeKey('gemini_env', envId),
          ...(healthy || blockingAccountFault
            ? {
                schedulable: effectiveSchedulable,
                unschedulable_reason: effectiveReason,
              }
            : {}),
          model_group_quotas: modelGroupQuotas,
        }
        if (rt?.enqueueTelemetry) {
          rt.enqueueTelemetry([update])
        }
        if (rt?.pushTelemetryNow) {
          void rt.pushTelemetryNow([update]).catch(() => {})
        }
      }
      invalidateCatalogCache()
      return { clearedModels: 0, clearedGroups: 0 }
    },

    async syncConfigNow(reason = 'gemini_panel_update') {
      invalidateCatalogCache()
      try {
        await fetchHostList({ force: true })
      } catch {}
      const rt = resolveSchedulerRuntime()
      rt?.invalidateGeminiEnvsCache?.()
      if (typeof rt?.syncConfigNow === 'function') {
        await rt.syncConfigNow(reason)
      }
      if (typeof rt?.pushTelemetryNow === 'function') {
        await rt.pushTelemetryNow()
      }
    },

    async warmEnvironments() {
      return fetchHostList({ force: true })
    },

    invalidateCatalogCache,
    inflightOf: (id) => activeRequests.get(id) || 0,
    completionEvidence: (environment, proxyUrl) =>
      inferenceEvidence.view(environment.id, inferenceEvidenceBinding(environment, proxyUrl)),

    async catalog({
      ownerScope = PLATFORM_SCOPE,
      allowedEnvIds = null,
      forceRefresh = false,
      includeUnschedulable = false,
    } = {}) {
      if (cragSubscription?.hasSyncPending?.()) {
        await cragSubscription.recover().catch(() => null)
        invalidateCatalogCache()
      }
      let view = await fetchHostList({ force: forceRefresh })
      if (!Array.isArray(view?.environments)) throw fail(502, 'gemini_host_protocol_error')
      if (view.payload_state !== 'installed') return { models: [], accounts: [] }
      const payloadMode = view.payload_mode === 'crag_subscription' ? 'crag_subscription' : 'legacy_release'
      if (payloadMode === 'crag_subscription' && cragSubscription?.reconcileEnvironmentSeats) {
        const needSeat = view.environments.filter(
          (environment) =>
            environment?.auth_state === 'authorized' &&
            environment.oauth_imported !== true &&
            environment.auth_method !== 'api_key' &&
            !view.oauth_runtime_issue &&
            typeof environment.id === 'string' &&
            ID.test(environment.id) &&
            environment.models_discovered === true &&
            Array.isArray(environment.models) &&
            environment.models.length > 0 &&
            environment.crag_license?.valid !== true &&
            (!environment.crag_license?.code || RECOVERABLE_GEMINI_SEAT_CODES.has(environment.crag_license.code)),
        )
        if (needSeat.length) {
          const reconciled = await cragSubscription
            .reconcileEnvironmentSeats(needSeat, { payloadMode })
            .catch(() => ({ boundIds: [] }))
          if (reconciled.boundIds?.length) {
            invalidateCatalogCache()
            view = await fetchHostList({ force: true })
            if (!Array.isArray(view?.environments)) throw fail(502, 'gemini_host_protocol_error')
            if (view.payload_state !== 'installed') return { models: [], accounts: [] }
          }
        }
      }
      const accounts = []
      const unlicensedAccounts = []
      for (const environment of view.environments) {
        if (
          environment?.auth_state !== 'authorized' ||
          environment.oauth_imported === true ||
          (environment.auth_method === 'oauth' && view.oauth_runtime_issue) ||
          typeof environment.id !== 'string' ||
          !ID.test(environment.id) ||
          typeof environment.proxy_id !== 'string' ||
          !ID.test(environment.proxy_id) ||
          environment.models_discovered !== true ||
          !Array.isArray(environment.models)
        )
          continue
        const envOwner = envOwnerOf(environment.id)
        if (!geminiEnvMatchesOwnerScope(envOwner, ownerScope)) continue
        if (Array.isArray(allowedEnvIds) && !allowedEnvIds.includes(environment.id)) continue
        const pref = slotPrefs?.resolved?.(environment.id) ?? null
        if (!includeUnschedulable && pref && (pref.schedulable === false || hasDeterministicUnschedulable(pref)))
          continue
        if (!includeUnschedulable && geminiAccountBlockingFault(environment)) continue
        if (resolveProxy) {
          try {
            resolveProxy(environment.proxy_id, envOwner)
          } catch (error) {
            if (error?.code === 'gemini_proxy_unavailable') continue
            throw error
          }
        }
        const models = []
        for (const model of environment.models || []) {
          if (typeof model === 'string' && MODEL.test(model) && !isBlockedUpstreamGeminiModel(model)) {
            models.push(model)
          }
        }
        if (models.length) {
          const authMethod = environment.auth_method === 'api_key' ? 'api_key' : 'oauth'
          const catalogIndex = indexAccountModelCatalog(environment.account)
          const admission = checkEnvironmentLicense({ ...environment, auth_method: authMethod }, payloadMode)
          if (!admission.ok) {
            unlicensedAccounts.push({
              id: environment.id,
              auth_method: authMethod,
              models,
              catalogIndex,
              denial: admission,
            })
            continue
          }
          const envEmail =
            environment.email ||
            environment.account?.email ||
            environment.account?.principal_email ||
            environment.computer_profile?.account?.principal_email ||
            slotIdentityOf(environment.id)?.email ||
            null
          const envName =
            pref?.display_name ||
            environment.display_name ||
            environment.name ||
            slotIdentityOf(environment.id)?.display_name ||
            null
          accounts.push({
            id: environment.id,
            proxy_id: environment.proxy_id,
            name: envName,
            email: envEmail,
            auth_method: authMethod,
            plan: environment.account?.plan || null,
            plan_id: environment.account?.plan_id || null,
            schedule_level: pref?.schedule_level ?? 5,
            weight: pref?.weight ?? environment.weight ?? DEFAULT_GEMINI_WEIGHT,
            max_concurrency: normalizeConcurrency(
              environment.max_concurrency,
              currentPolicy().pool.max_concurrency_per_account,
            ),
            max_sessions: normalizeConcurrency(
              environment.max_sessions,
              currentPolicy().pool.max_sessions_per_account ?? currentPolicy().pool.max_concurrency_per_account,
            ),
            capabilities: accountCapabilities(environment),
            inference_binding: environment.inference_binding,
            owner_user_id: envOwner,
            models,
            catalogIndex,
            eligibility: environment.account?.eligibility || null,
            last_inference: environment.last_inference || null,
            quotas: Array.isArray(environment.account?.quotas) ? environment.account.quotas : [],
            quota_groups: Array.isArray(environment.account?.quota_groups) ? environment.account.quota_groups : [],
            ...(environment.computer_profile && typeof environment.computer_profile === 'object'
              ? { computer_profile: environment.computer_profile }
              : {}),
          })
        }
      }
      const publicModels = new Map()
      const activeModelPolicy = getGeminiModelPolicy()
      for (const account of accounts) {
        const collapsed = collapseAntigravityModels(
          account.models.filter((id) => isGeminiModelEnabled(activeModelPolicy, id)),
          {
            catalogIndex: account.catalogIndex,
            isEnabled: (publicId) => isGeminiCatalogModelEnabled(activeModelPolicy, publicId),
          },
        )
        for (const entry of collapsed) {
          if (!isGeminiCatalogModelEnabled(activeModelPolicy, entry.publicId)) continue
          let agg = publicModels.get(entry.publicId)
          if (!agg) {
            agg = {
              id: entry.publicId,
              ownedBy: entry.owned_by,
              efforts: new Set(),
              hasBare: false,
            }
            publicModels.set(entry.publicId, agg)
          }
          if (entry.has_bare) agg.hasBare = true
          for (const tier of entry.supported_efforts || []) {
            if (isGeminiModelEnabled(activeModelPolicy, entry.publicId, { effort: tier })) agg.efforts.add(tier)
          }
        }
      }
      const models = []
      for (const agg of publicModels.values()) {
        const discoveredEfforts = sortEfforts([...agg.efforts])
        const policyEntry = isAntigravityPolicyModelId(agg.id) ? resolveGeminiPolicyEntry(agg.id) : null
        const policyEfforts = Array.isArray(policyEntry?.capabilities?.supported_efforts)
          ? policyEntry.capabilities.supported_efforts
          : []
        const supportedEfforts = agg.hasBare
          ? discoveredEfforts.length
            ? sortEfforts([...policyEfforts, ...discoveredEfforts])
            : null
          : discoveredEfforts.length
            ? discoveredEfforts
            : null
        const defaultEffort = isAntigravityPolicyModelId(agg.id)
          ? resolveGeminiDefaultEffort(agg.id, {
              policy: activeModelPolicy,
              availableTiers: agg.hasBare ? null : discoveredEfforts.length ? discoveredEfforts : null,
            })
          : null
        const publicEntry = buildGeminiPublicModelEntry(agg.id, {
          policy: activeModelPolicy,
          ownedBy: agg.ownedBy,
          supportedEfforts,
          defaultEffort,
        })
        if (publicEntry) models.push(publicEntry)
      }
      return {
        models,
        accounts,
        unlicensedAccounts,
      }
    },

    async stream({
      model,
      requestedEffort = null,
      thinkingDisabled = null,
      inboundProtocol = null,
      rawInboundBody = null,
      promptPolicy = null,
      wantStream = true,
      geminiBody,
      targetBodyFor = null,
      parsedIr = null,
      inboundHeaders = null,
      sessionEphemeral = false,
      isCompact = false,
      isResponsesCompact = false,
      restoreContext = null,
      continuationCallIds = [],
      inboundConversationId = null,
      previousResponseId = null,
      fallbackResponseId = null,
      passthroughHeaders = null,
      requiredCapabilities = [],
      unsupportedFields = [],
      plainText = null,
      requestId = `gem_${crypto.randomBytes(12).toString('hex')}`,
      startedAt = null,
      stickyKey = null,
      inboundIdentity = null,
      signal,
      apiKeyRecord,
      apiKeyKind = null,
      poolAccess = null,
      originPoolId = null,
      jevDowngradePoolId = null,
      noQueue = false,
      pinNodeKey = null,
      isAdminDiagnostic = false,
      strictPin = false,
      allowUnprefixedNonGemini = null,
      ownerScope = PLATFORM_SCOPE,
      allowedEnvIds = null,
      catalogSnapshot = null,
      schedulerRuntime: callSchedulerRuntime = null,
      requestLog: callRequestLog = null,
      onResetStream = null,
      onLocalToolDrain = null,
      onOutboundBody = null,
      onRawSseFrame = null,
      onSchedulerSession = null,
      thinkingCommitGraceMs = defaultThinkingCommitGraceMs,
      onEvent = null,
      materializeRemoteImages = null,
    }) {
      const rt = resolveSchedulerRuntime(callSchedulerRuntime)
      if (!rt) {
        throw new SchedulerUnavailableError('Rust scheduler runtime is unavailable for Gemini dispatch', {
          reason: 'runtime_missing',
        })
      }

      const turnStartedAt = Number.isFinite(startedAt) ? startedAt : now()
      const gate = apiKeyRecord
        ? typeof apiKeyStore?.acquireAsync === 'function'
          ? await apiKeyStore.acquireAsync(apiKeyRecord)
          : apiKeyStore?.acquire?.(apiKeyRecord)
        : null
      if (gate && !gate.ok) {
        const err = fail(gate.status || 429, gate.code, gate.message)
        err.localError = true
        const details = apiKeyGateDetails(gate)
        if (details) err.details = details
        if (gate.retry_after != null) err.retryAfter = gate.retry_after
        throw err
      }

      const allowUnprefixed = allowUnprefixedNonGemini ?? apiKeyRecord?.group_type !== 'all'
      const excludedNodeKeys = new Set()
      let sessionConflictRetried = false
      let accountSwitches = 0
      let localBridgeDisconnects = 0
      let localSocketResetRetries = 0
      let maintenanceWindowStartedAt = null
      let maintenanceRetries = 0
      let sawMaintenanceSignal = false
      let activeInfer = null
      let activeLeaseId = null
      let activeCommitted = false
      let commitPromise = null
      let attempts = 0
      let lastUpstreamStatus = null
      let lastAccountId = null
      let lastAuthMethod = null
      let lastUpstreamModel = null
      let lastConversationId = null
      let lastTiming = null
      let lastUsage = null
      const attemptRecords = []
      const attemptsRepoRef = resolveAttemptsRepo()

      const attachAttemptMeta = (err) => {
        if (!err || typeof err !== 'object') return err
        if (err.attemptCount == null) err.attemptCount = attempts
        if (err.upstreamStatus == null && lastUpstreamStatus != null) {
          err.upstreamStatus = lastUpstreamStatus
        }
        if (err.accountId == null && lastAccountId) err.accountId = lastAccountId
        if (err.authMethod == null && lastAuthMethod) err.authMethod = lastAuthMethod
        if (err.upstreamModel == null && lastUpstreamModel) err.upstreamModel = lastUpstreamModel
        if (err.conversationId == null && lastConversationId) err.conversationId = lastConversationId
        if (err.timing == null && lastTiming) err.timing = lastTiming
        if (err.usage == null && lastUsage) err.usage = lastUsage
        if (err.attempts == null && attemptRecords.length) err.attempts = attemptRecords
        return err
      }

      let turnLease = null
      let cancellationUnconfirmed = false
      const finishActiveTurn = async () => {
        const held = turnLease
        turnLease = null
        if (held) await held.release(cancellationUnconfirmed)
      }

      const cancelInfer = async (ref) => {
        const controller = new AbortController()
        let timer
        const expired = new Promise((resolve) => {
          timer = setTimeout(() => {
            controller.abort()
            resolve(false)
          }, 2000)
        })
        try {
          const options = { signal: controller.signal }
          const request = ref.directTarget
            ? effectiveDirectClient.cancelDirectTurn(ref.directTarget, ref.request_id, options)
            : callHost('infer-cancel', ref, options)
          const result = await Promise.race([request, expired])
          cancellationUnconfirmed = result !== true && result?.cancelled !== true
        } catch {
          cancellationUnconfirmed = true
        } finally {
          clearTimeout(timer)
        }
        if (cancellationUnconfirmed) console.warn('[gemini] Cancellation not confirmed; holding turn until expiry')
      }

      const releaseActiveLeaseNow = async (payload) => {
        await finishActiveTurn()
        const lid = activeLeaseId
        activeLeaseId = null
        if (!lid) return
        try {
          await rt.releaseLease(lid, payload)
        } catch {}
      }

      try {
        signal?.throwIfAborted()
        const adminPinNodeKey =
          isAdminDiagnostic === true && typeof pinNodeKey === 'string' && pinNodeKey.trim() ? pinNodeKey.trim() : null
        const strictAdminPin = strictPin === true && Boolean(adminPinNodeKey)
        const activeModelPolicy = getGeminiModelPolicy()
        const modelAllowedByPolicy =
          isGeminiModelEnabled(activeModelPolicy, model, { effort: requestedEffort }) ||
          (strictAdminPin && isGeminiModelEnabled(activeModelPolicy, classifyAntigravityModel(model).public_id))
        if (isBlockedUpstreamGeminiModel(model) || !modelAllowedByPolicy) {
          throw fail(404, 'gemini_model_unavailable', `Gemini model '${model}' is disabled by model policy.`)
        }
        const pinnedEnvId = strictAdminPin
          ? adminPinNodeKey.startsWith('gemini_env:')
            ? adminPinNodeKey.slice('gemini_env:'.length)
            : adminPinNodeKey
          : null
        const isManagedPool = !pinnedEnvId && Boolean(poolAccess && poolAccess.legacy === false)
        const effectiveAllowedEnvIds = pinnedEnvId ? [pinnedEnvId] : isManagedPool ? null : allowedEnvIds
        const effectiveThinkingDisabled = isThinkingDisabledInput(rawInboundBody, parsedIr, thinkingDisabled)
        const rawCatalog =
          !pinnedEnvId && catalogSnapshot && Array.isArray(catalogSnapshot.accounts) && !isManagedPool
            ? catalogSnapshot
            : await this.catalog({
                ownerScope,
                allowedEnvIds: effectiveAllowedEnvIds,
                includeUnschedulable: Boolean(pinnedEnvId),
              })
        const accountAllowedByScope = (account) => {
          if (!account?.id) return false
          if (!geminiEnvMatchesOwnerScope(envOwnerOf(account.id), ownerScope)) return false
          if (Array.isArray(effectiveAllowedEnvIds) && !effectiveAllowedEnvIds.includes(account.id)) return false
          return true
        }
        const catalog =
          !pinnedEnvId && catalogSnapshot && Array.isArray(catalogSnapshot.accounts) && !isManagedPool
            ? {
                ...rawCatalog,
                accounts: rawCatalog.accounts.filter(accountAllowedByScope),
                unlicensedAccounts: Array.isArray(rawCatalog.unlicensedAccounts)
                  ? rawCatalog.unlicensedAccounts.filter(accountAllowedByScope)
                  : [],
              }
            : rawCatalog
        const policyAliasMap = getGeminiPolicyAliasMap(activeModelPolicy)
        const resolveAccountCandidate = (account) => {
          const enabledModels = account.models.filter((id) => isGeminiModelEnabled(activeModelPolicy, id))
          const directAllowProbe = strictAdminPin && !isBlockedUpstreamGeminiModel(model) && modelAllowedByPolicy
          const directPre = resolveUpstreamModel(model, enabledModels, {
            allowUnprefixedNonGemini: allowUnprefixed,
            catalogIndex: account.catalogIndex,
            requestedEffort,
            thinkingDisabled: effectiveThinkingDisabled,
            aliasMap: policyAliasMap,
          })
          const candidateModels =
            directPre || !directAllowProbe
              ? enabledModels
              : enabledModels.includes(model)
                ? enabledModels
                : [...enabledModels, model]
          const pre =
            directPre ||
            (directAllowProbe
              ? resolveUpstreamModel(model, candidateModels, {
                  allowUnprefixedNonGemini: allowUnprefixed,
                  catalogIndex: account.catalogIndex,
                  requestedEffort,
                  thinkingDisabled: effectiveThinkingDisabled,
                  aliasMap: policyAliasMap,
                })
              : null)
          if (!pre || !isGeminiModelEnabled(activeModelPolicy, pre.upstreamModel, { effort: pre.resolvedEffort }))
            return null
          if (!isAntigravityPolicyModelId(pre.publicId)) return pre
          const collapsed = collapseAntigravityModels(candidateModels, {
            catalogIndex: account.catalogIndex,
          })
          const collapsedEntry = collapsed.find((entry) => entry.publicId === pre.publicId) || null
          const availableTiers =
            collapsedEntry && !collapsedEntry.has_bare && collapsedEntry.supported_efforts?.length
              ? collapsedEntry.supported_efforts
              : null
          const accountDefaultEffort = resolveGeminiDefaultEffort(pre.publicId, {
            policy: activeModelPolicy,
            availableTiers,
          })
          const resolved = resolveUpstreamModel(model, candidateModels, {
            allowUnprefixedNonGemini: allowUnprefixed,
            catalogIndex: account.catalogIndex,
            requestedEffort,
            defaultEffort: accountDefaultEffort,
            thinkingDisabled: effectiveThinkingDisabled,
            aliasMap: policyAliasMap,
          })
          return resolved &&
            isGeminiModelEnabled(activeModelPolicy, resolved.upstreamModel, { effort: resolved.resolvedEffort })
            ? resolved
            : null
        }
        const matchedAccounts = []
        for (const account of catalog.accounts) {
          const resolved = resolveAccountCandidate(account)
          if (resolved) matchedAccounts.push({ account, resolved })
        }
        if (!matchedAccounts.length) {
          const unlicensedMatch = (catalog.unlicensedAccounts || []).find((account) =>
            Boolean(resolveAccountCandidate(account)),
          )
          if (unlicensedMatch) {
            const err = fail(
              unlicensedMatch.denial.status || 403,
              unlicensedMatch.denial.code || 'license_required',
              unlicensedMatch.denial.message,
            )
            err.localError = true
            throw err
          }
          if (!catalog.accounts.length) {
            const overloaded = fail(429, 'gemini_pool_overloaded', '号池负载过高，请稍后再试')
            overloaded.retryAfter = 5
            overloaded.localError = true
            throw overloaded
          }
          const missing = fail(404, 'gemini_model_unavailable')
          missing.localError = true
          throw missing
        }
        const canTransformForNative = Boolean(streamHost && targetBodyFor)
        const capableAccounts = matchedAccounts.filter(({ account }) =>
          requiredCapabilities.every(
            (cap) =>
              account.capabilities.has(cap) ||
              (cap === 'full_gemini_api' && canTransformForNative && account.capabilities.has('multi_turn')),
          ),
        )
        if (!capableAccounts.length) {
          const err = fail(
            400,
            'gemini_unsupported_turn',
            'No authorized Gemini environment for this model supports the requested capabilities.',
          )
          err.localError = true
          throw err
        }

        const ts = now()
        // Quota admission is owned natively by Rust `kin-scheduler` via `model_group_quotas` telemetry.
        const dispatchAccounts = capableAccounts

        const directContinuationBinding = resolveToolContinuation(continuationCallIds, ts)
        const effectiveStickyKey = stickyKey || directContinuationBinding?.stickyKey || null
        const prevConvMem = getConversationMemory(effectiveStickyKey, ts)
        const convContinuationBinding =
          !directContinuationBinding && continuationCallIds.length > 0 && prevConvMem?.outboundConversationId
            ? resolveToolContinuationByConvId(prevConvMem.outboundConversationId, ts)
            : null
        const continuationBinding =
          directContinuationBinding ||
          (convContinuationBinding &&
          (!prevConvMem?.accountId || convContinuationBinding.accountId === prevConvMem.accountId)
            ? convContinuationBinding
            : null)
        const resolvedOriginPoolId =
          originPoolId || poolAccess?.originPool?.id || poolAccess?.effectivePool?.id || VIRTUAL_POOL_IDS.gemini
        const effectivePreviousResponseId =
          (typeof previousResponseId === 'string' && previousResponseId.trim()) ||
          (typeof rawInboundBody?.previous_response_id === 'string' && rawInboundBody.previous_response_id.trim()) ||
          null
        const responseBindingScope = {
          ownerScope,
          poolId: resolvedOriginPoolId,
          apiKeyId: apiKeyRecord?.id || apiKeyKind || 'anon',
        }
        const responseIdBinding = effectivePreviousResponseId
          ? resolveResponseIdBinding({ ...responseBindingScope, responseId: effectivePreviousResponseId }, ts)
          : null

        const resolvedModelFamily = inferModelFamily(model, 'google')
        const clearSessionStickiness = async ({ convId = null, sessionIds = [], poolId = null } = {}) => {
          clearConversationMemory(effectiveStickyKey)
          if (stickyKey && stickyKey !== effectiveStickyKey) {
            clearConversationMemory(stickyKey)
          }
          clearToolContinuation(
            continuationCallIds,
            convId || continuationBinding?.conversationId || prevConvMem?.outboundConversationId || null,
          )
          if (Array.isArray(continuationCallIds)) {
            for (const cid of continuationCallIds) {
              if (typeof cid === 'string' && cid) toolContinuationBindings.delete(cid)
            }
          }
          if (effectivePreviousResponseId) {
            const rk = responseIdBindingKey({
              ...responseBindingScope,
              responseId: effectivePreviousResponseId,
            })
            if (rk) responseIdBindings.delete(rk)
          }
          if (typeof rt?.deleteSticky === 'function') {
            const uniqueIds = new Set()
            for (const raw of [
              ...(Array.isArray(sessionIds) ? sessionIds : [sessionIds]),
              inboundIdentity?.sessionId,
              typeof inboundConversationId === 'string' ? inboundConversationId.trim() : null,
              effectiveStickyKey ? String(effectiveStickyKey) : null,
              stickyKey ? String(stickyKey) : null,
            ]) {
              if (typeof raw === 'string' && raw.trim()) uniqueIds.add(raw.trim())
            }
            const targetPoolIds = new Set()
            for (const rawPool of [poolId, resolvedOriginPoolId, poolAccess?.effectivePool?.id, jevDowngradePoolId]) {
              if (typeof rawPool === 'string' && rawPool.trim()) targetPoolIds.add(rawPool.trim())
            }
            if (uniqueIds.size && targetPoolIds.size) {
              const ops = []
              for (const pid of targetPoolIds) {
                for (const sid of uniqueIds) {
                  ops.push(
                    rt
                      .deleteSticky(
                        {
                          pool_id: pid,
                          scope_kind: 'session',
                          model_family: resolvedModelFamily,
                          session_id: sid,
                        },
                        { recordReset: false },
                      )
                      .catch(() => {}),
                  )
                }
              }
              await Promise.all(ops)
            }
          }
        }

        // The identical request was already rejected by Google on several accounts: answer locally
        // instead of pushing yet another account into cooldown, and drop any stale session stickiness.
        const repeatKey = adminPinNodeKey
          ? null
          : repeatRateLimitKey({ apiKeyId: apiKeyRecord?.id, model, body: rawInboundBody ?? geminiBody })
        const throwIfRepeatQuarantined = async (sessionIdForUnbind = null, poolIdForUnbind = null) => {
          const repeatBlockedMs = repeatRateLimitGuard.blockedForMs(repeatKey, now())
          if (repeatBlockedMs <= 0) return
          await clearSessionStickiness({
            poolId: poolIdForUnbind,
            sessionIds: [
              sessionIdForUnbind,
              continuationBinding?.sessionId,
              responseIdBinding?.sessionId,
              effectivePreviousResponseId,
            ],
          })
          const repeated = fail(
            429,
            'gemini_quota_exhausted',
            'The upstream keeps rejecting this exact request with 429. Shorten or change the conversation before retrying.',
          )
          repeated.retryAfter = Math.ceil(repeatBlockedMs / 1000)
          repeated.upstreamReason = 'repeated_request_rejected'
          repeated.localError = true
          throw attachAttemptMeta(repeated)
        }
        await throwIfRepeatQuarantined()

        await ensureEnvironmentsSynced(rt, dispatchAccounts)

        const policy = currentPolicy()
        const estimatedInputTokens = estimateGeminiInputTokens(rawInboundBody ?? geminiBody)
        // Long-context turns legitimately need more time before the first byte.
        const attemptPoolPolicy = withAdaptiveFirstByteTimeout(policy.pool, estimatedInputTokens)
        const attemptUsedConversationIds = new Set(prevConvMem?.usedConversationIds || [])
        if (prevConvMem?.outboundConversationId) attemptUsedConversationIds.add(prevConvMem.outboundConversationId)
        if (continuationBinding?.conversationId) attemptUsedConversationIds.add(continuationBinding.conversationId)
        let recoveryEpoch = Number(prevConvMem?.recoveryEpoch) || 0

        const maxAccountSwitches =
          typeof getRoutingConfig === 'function'
            ? Math.max(0, policy.failover.max_account_switches ?? 3)
            : Math.max(0, dispatchAccounts.length - 1)
        const maxAttempts = Math.max(2, (maxAccountSwitches + 1) * 2)
        const rootRouting = typeof getRoutingConfig === 'function' ? getRoutingConfig() : null
        const effectiveDeadlineMs = Math.max(
          1_000,
          Number(rootRouting?.failover?.total_retry_deadline_ms) ||
            Number(retryDeadlineMs) ||
            DEFAULT_RETRY_DEADLINE_MS,
        )
        const effectiveSameAccountDelayMs = Math.max(
          0,
          Number.isFinite(Number(rootRouting?.failover?.same_account_retry_delay_ms))
            ? Number(rootRouting.failover.same_account_retry_delay_ms)
            : Number.isFinite(Number(sameAccountRetryDelayMs))
              ? Number(sameAccountRetryDelayMs)
              : DEFAULT_SAME_ACCOUNT_RETRY_DELAY_MS,
        )
        const effectiveMaxSameAccountRetries = Math.max(
          0,
          Number.isFinite(Number(rootRouting?.failover?.max_same_account_retries))
            ? Number(rootRouting.failover.max_same_account_retries)
            : 1,
        )
        const effectiveSameAccountMaxHopMs = Math.max(
          1_000,
          Number(rootRouting?.failover?.same_account_retry_max_hop_ms) || DEFAULT_SAME_ACCOUNT_RETRY_MAX_HOP_MS,
        )
        const budget = new AttemptCoordinator({
          maxSameUnitRetries: effectiveMaxSameAccountRetries,
          maxUnitSwitches: maxAccountSwitches,
          maxTotalAttempts: maxAttempts,
          deadlineMs: effectiveDeadlineMs,
          startedAt: ts,
        })

        const itemByEnvId = new Map(dispatchAccounts.map((item) => [item.account.id, item]))
        const allowedNodeKeys = dispatchAccounts.map(({ account }) => formatNodeKey('gemini_env', account.id))
        if (responseIdBinding?.conversationId) attemptUsedConversationIds.add(responseIdBinding.conversationId)

        const hasFullResponsesHistory =
          inboundProtocol === 'openai-responses' &&
          Array.isArray(rawInboundBody?.input) &&
          rawInboundBody.input.some(
            (it) =>
              it &&
              typeof it === 'object' &&
              (it.role === 'assistant' || (typeof it.type === 'string' && it.type.endsWith('_call'))),
          )
        const throwConversationNotFound = () => {
          const err = fail(404, 'conversation_not_found', FAILURES.conversation_not_found[1])
          err.retryable = false
          err.failoverable = false
          err.tripCircuit = false
          err.localError = true
          throw attachAttemptMeta(err)
        }
        let antigravityAdmissionChecked = false
        let lastAttemptedAccountId = null
        let effectiveRawInboundBody = rawInboundBody
        let effectiveParsedIr = parsedIr
        let remoteImagesMaterialized = false
        let remoteImagesChanged = false
        const ensureAntigravityRemoteImagesMaterialized = async () => {
          if (remoteImagesMaterialized) return
          remoteImagesMaterialized = true
          if (
            !resolveMaterializeRemoteImages(rootRouting) ||
            !inboundProtocol ||
            inboundProtocol === 'gemini-session' ||
            !effectiveRawInboundBody ||
            typeof effectiveRawInboundBody !== 'object' ||
            Array.isArray(effectiveRawInboundBody)
          ) {
            return
          }
          const matFn =
            typeof materializeRemoteImages === 'function'
              ? materializeRemoteImages
              : materializeGeminiInboundRemoteImages
          const mat = await matFn(inboundProtocol, effectiveRawInboundBody, { signal })
          if (mat?.changed && mat.body && typeof mat.body === 'object') {
            effectiveRawInboundBody = mat.body
            effectiveParsedIr = parseInboundToGemini(inboundProtocol, effectiveRawInboundBody, {
              routeModel: model,
            })
            remoteImagesChanged = true
          }
        }
        const canonicalCache = new Map()
        const acpOverrides = policy?.acp_overrides || null
        const baseAcpPolicy = resolveEffectiveAgyAcpPolicy({ routingOverrides: acpOverrides })
        const allOAuthCandidates = dispatchAccounts.every(({ account }) => account.auth_method !== 'api_key')
        if (
          allOAuthCandidates &&
          inboundProtocol &&
          inboundProtocol !== 'gemini-session' &&
          (effectiveParsedIr || effectiveRawInboundBody)
        ) {
          try {
            await ensureAntigravityRemoteImagesMaterialized()
            validateAntigravityTargetAdmission(inboundProtocol, effectiveRawInboundBody, {
              ir: effectiveParsedIr,
              continuationBinding,
              acpPolicy: baseAcpPolicy,
            })
            antigravityAdmissionChecked = true
          } catch (admErr) {
            admErr.retryable = false
            admErr.failoverable = false
            admErr.tripCircuit = false
            admErr.localError = true
            throw attachAttemptMeta(admErr)
          }
        }
        if (
          allOAuthCandidates &&
          inboundProtocol === 'openai-responses' &&
          effectivePreviousResponseId &&
          !hasFullResponsesHistory
        ) {
          const boundAcc = responseIdBinding?.accountId || continuationBinding?.accountId || null
          if (!boundAcc || !itemByEnvId.has(boundAcc)) {
            if (responseIdBinding) {
              const rk = responseIdBindingKey({ ...responseBindingScope, responseId: effectivePreviousResponseId })
              if (rk) responseIdBindings.delete(rk)
            }
            throwConversationNotFound()
          }
        }

        const boundSessionId =
          (continuationBinding?.accountId && itemByEnvId.has(continuationBinding.accountId)
            ? continuationBinding.sessionId
            : null) ||
          (responseIdBinding?.accountId && itemByEnvId.has(responseIdBinding.accountId)
            ? responseIdBinding.sessionId
            : null)
        const resolvedSessionId =
          boundSessionId ||
          inboundIdentity?.sessionId ||
          (typeof inboundConversationId === 'string' && inboundConversationId.trim()) ||
          (effectiveStickyKey ? String(effectiveStickyKey) : '') ||
          effectivePreviousResponseId ||
          crypto.randomUUID()
        onSchedulerSession?.(resolvedSessionId)
        const isDerivedSession =
          typeof inboundIdentity?.sessionSource === 'string' && inboundIdentity.sessionSource.startsWith('derived_')

        // Security: mint an unpredictable per-dispatch UUIDv4 for Rust scheduler idempotency;
        // never reuse client-controlled X-Request-Id (`requestId`) as Rust's acquire key.
        const schedulerRequestId = crypto.randomUUID()
        // K4 hygiene: decouple worker-facing X-Request-Id from client-supplied requestId so client
        // retries with duplicate X-Request-Id never trigger HTTP 409 request_id collisions in CRAGGemini.
        let workerRequestIdBase = `gem_${crypto.randomBytes(12).toString('hex')}`
        let activeSessionId = resolvedSessionId
        let activeContinuationBinding = continuationBinding
        let activeResponseIdBinding = responseIdBinding
        let forceInboundFeatureReset = false
        let featureResetNonce = null
        const resolvedDispatchModel = resolveGeminiModelAlias(model, { aliasMap: policyAliasMap })
        const resolvedRef = dispatchAccounts[0]?.resolved || null
        const resolvedUpstreamKey = String(resolvedRef?.upstreamModel || resolvedRef?.publicId || '')
          .replace(/^models\//i, '')
          .replace(/^(?:anti-(?=claude-)|ag-(?!claude-))/i, '')
          .trim()
          .toLowerCase()
        const anyPerModelQuota = dispatchAccounts.some(
          ({ account }) =>
            Array.isArray(account?.quotas) &&
            account.quotas.some((q) => {
              const qk = String(q?.model || '')
                .replace(/^models\//i, '')
                .replace(/^(?:anti-(?=claude-)|ag-(?!claude-))/i, '')
                .trim()
                .toLowerCase()
              return qk === resolvedUpstreamKey
            }),
        )
        const resolvedModelGroup = anyPerModelQuota
          ? resolvedUpstreamKey
          : resolvedRef?.quotaGroup ||
            quotaGroupForModel(
              resolvedRef?.upstreamModel || resolvedRef?.publicId || resolvedDispatchModel,
              resolvedRef?.provider,
            )
        const gateDerivedGeminiSessions = Boolean(policy?.gate_derived_sessions === true)
        const skipSessionGate = isDerivedSession && !gateDerivedGeminiSessions && !effectivePreviousResponseId
        const turnSessionKey =
          skipSessionGate && !boundSessionId
            ? null
            : scopedConversationId({ ...responseBindingScope, sessionId: resolvedSessionId })
        const baseAcquireParams = {
          requestId: schedulerRequestId,
          originPoolId: resolvedOriginPoolId,
          jevDowngradePoolId: jevDowngradePoolId || null,
          apiKeyRecord: apiKeyRecord || null,
          apiKeyKind: apiKeyKind || null,
          poolAccess: poolAccess || null,
          ownerScope,
          allowedNodeKeys,
          nodeTypes: ['gemini_env'],
          model: resolvedDispatchModel,
          quotaGroup: quotaGroupForModel(resolvedDispatchModel),
          requestedEffort,
          modelFamily: inferModelFamily(model, 'google'),
          modelGroup: resolvedModelGroup,
          bypassModelGroupQuota: Boolean(adminPinNodeKey),
          protocol: 'google.gemini',
          machineId: inboundIdentity?.machineId || null,
          sessionId: resolvedSessionId,
          legacySessionId: inboundIdentity?.legacySessionId || null,
          sessionIdSource: inboundIdentity?.sessionSource || null,
          parentSessionId: inboundIdentity?.parentSessionId || null,
          isEphemeralProbe: Boolean(inboundIdentity?.isEphemeralProbe || sessionEphemeral || adminPinNodeKey),
          ...(skipSessionGate ? { skipSessionGate: true } : {}),
          noQueue: noQueue === true,
        }

        // Step 1: Acquire lease strictly from Rust `kin-scheduler`.
        // Normal non-admin requests NEVER pass `pinNodeKey` (Rust enforces `is_admin_diagnostic=true`
        // and rejects non-admin pins with 403 `forbidden`). Tool continuations and `previous_response_id`
        // reuse the recorded `sessionId` so Rust routes via `scheduler_sticky_bindings` and degrades cleanly.
        // An explicit admin diagnostic pin is STRICT: never silently fall back to another account.
        let acquired
        const acquireInitial = async (targetPinNodeKey = null) =>
          rt.acquireNode(
            {
              ...baseAcquireParams,
              ...(targetPinNodeKey ? { pinNodeKey: targetPinNodeKey, isAdminDiagnostic: true } : {}),
              attemptNo: 1,
              excludeNodes: [...excludedNodeKeys],
            },
            { signal },
          )
        try {
          if (adminPinNodeKey && !strictAdminPin) {
            try {
              acquired = await acquireInitial(adminPinNodeKey)
            } catch (pinErr) {
              if (
                pinErr instanceof SchedulerApiError &&
                (pinErr.code === 'forbidden' ||
                  pinErr.status === 403 ||
                  pinErr.code === 'pool_exhausted' ||
                  pinErr.code === 'pinned_node_unavailable' ||
                  pinErr.code === 'node_unavailable' ||
                  pinErr.code === 'node_cooldown')
              ) {
                acquired = await acquireInitial(null)
              } else {
                throw pinErr
              }
            }
          } else {
            acquired = await acquireInitial(adminPinNodeKey)
          }
        } catch (err) {
          if (err instanceof SchedulerUnavailableError || err?.code === 'scheduler_unavailable') {
            throw err
          }
          if (err instanceof SchedulerApiError) {
            if (err.code === 'gemini_quota_exhausted') {
              const localQuotaErr = known(err)
              localQuotaErr.localError = true
              throw attachAttemptMeta(localQuotaErr)
            }
            if (err.code === 'pool_exhausted') {
              const overloaded = fail(429, 'gemini_pool_overloaded', '号池负载过高，请稍后再试')
              overloaded.retryAfter = err.retryAfterSec || 5
              overloaded.explain = err.explain
              overloaded.localError = true
              throw attachAttemptMeta(overloaded)
            }
            throw err
          }
          throw err
        }

        activeLeaseId = acquired.lease_id
        let activeEnvId = String(acquired.selected_node?.node_id || '')
        let activeResolvedPoolId = acquired.resolved_pool_id || resolvedOriginPoolId
        let activeExplain = acquired.explain || null
        let lastError = null

        const reacquireForSameAccountRetry = async () => {
          await releaseActiveLeaseNow({ outcome: 'aborted' })
          let reacquired
          try {
            reacquired = await rt.acquireNode(
              {
                ...baseAcquireParams,
                requestId: crypto.randomUUID(),
                attemptNo: attempts + 1,
                excludeNodes: [...excludedNodeKeys],
              },
              { signal },
            )
          } catch (reErr) {
            if (reErr instanceof SchedulerUnavailableError || reErr?.code === 'scheduler_unavailable') {
              throw reErr
            }
            if (reErr instanceof SchedulerApiError && reErr.code === 'gemini_quota_exhausted') {
              const localQuotaErr = known(reErr)
              localQuotaErr.localError = true
              throw attachAttemptMeta(localQuotaErr)
            }
            if (reErr instanceof SchedulerApiError && reErr.code === 'pool_exhausted') {
              const overloaded = fail(429, 'gemini_pool_overloaded', '号池负载过高，请稍后再试')
              overloaded.retryAfter = reErr.retryAfterSec || 5
              overloaded.explain = reErr.explain
              overloaded.localError = true
              throw attachAttemptMeta(overloaded)
            }
            throw reErr
          }
          activeLeaseId = reacquired.lease_id
          activeEnvId = String(reacquired.selected_node?.node_id || '')
          activeResolvedPoolId = reacquired.resolved_pool_id || activeResolvedPoolId
          activeExplain = reacquired.explain || null
          commitPromise = null
        }

        while (attempts < maxAttempts) {
          signal?.throwIfAborted()
          onResetStream?.()
          const item = itemByEnvId.get(activeEnvId)
          if (!item) {
            await releaseActiveLeaseNow({ outcome: 'error', error_class: 'unknown' })
            throw fail(503, 'gemini_upstream_unavailable', `Selected Gemini environment '${activeEnvId}' not found`)
          }
          const { account, resolved } = item
          // A replay may have queued for its lease while an earlier copy got the request quarantined.
          try {
            await throwIfRepeatQuarantined(resolvedSessionId, activeResolvedPoolId)
          } catch (repeated) {
            await releaseActiveLeaseNow({ outcome: 'aborted' })
            throw repeated
          }
          const id = account.id
          const vmId = `gemini:${id}`
          const accountKey = `gemini:${id}`
          const attemptSlotCode = slotCodeOf(id)
          attempts += 1
          const attemptStartedAt = now()
          lastAccountId = id
          lastAuthMethod = account.auth_method || 'oauth'
          lastUpstreamModel = resolved.upstreamModel
          lastUpstreamStatus = null
          let emittedOutput = false
          let admissionDenied = false
          let earlyCancellation = null
          let streamResponse = null
          let turnSignal = signal
          let attemptConversationId = null
          let directFallbackMayHaveSubmitted = false
          const selectionReason = activeExplain?.affinity?.why || (attempts > 1 ? 'failover' : 'rust-scheduler')

          try {
            attemptsRepoRef?.begin?.({
              requestId,
              attemptNo: attempts,
              vmId,
              accountId: id,
              model: resolved.publicId,
              selectionReason,
              selectionNotes: activeExplain?.affinity?.notes,
            })
          } catch {}

          emitLivePhase(
            requestId,
            {
              phase: attempts > 1 ? 'retrying' : 'upstream',
              attempt_count: attempts,
              vm_id: vmId,
              account_id: id,
              vm_owner_user_id: envOwnerOf(id),
              ...(attemptSlotCode ? { active_provider: attemptSlotCode } : {}),
            },
            callRequestLog,
          )

          activeRequests.set(id, (activeRequests.get(id) || 0) + 1)
          try {
            const envOwner = envOwnerOf(id)
            if (
              !geminiEnvMatchesOwnerScope(envOwner, ownerScope) ||
              (Array.isArray(effectiveAllowedEnvIds) && !effectiveAllowedEnvIds.includes(id))
            ) {
              const scopeErr = fail(403, 'gemini_model_unavailable')
              scopeErr.localError = true
              throw scopeErr
            }
            let proxyId = account.proxy_id
            let authMethod = account.auth_method === 'api_key' ? 'api_key' : 'oauth'
            if (typeof proxyId !== 'string' || !ID.test(proxyId)) {
              const listed = await callHost('get', { id })
              proxyId = listed?.proxy_id
              if (listed?.auth_method === 'api_key') authMethod = 'api_key'
              else if (listed?.auth_method === 'oauth') authMethod = 'oauth'
            }
            if (typeof proxyId !== 'string' || !ID.test(proxyId)) {
              const protoErr = fail(502, 'gemini_host_protocol_error')
              protoErr.localError = true
              throw protoErr
            }
            const proxyUrl = resolveProxy ? resolveProxy(proxyId, envOwner) : undefined
            const egressOptions = resolveProxyEgressOptions ? resolveProxyEgressOptions(proxyId, envOwner) : null
            const boundRequestIp =
              (typeof resolveProxyIp === 'function' ? resolveProxyIp(proxyId, envOwner) : null) ||
              account?.computer_profile?.egress?.request_ip_address ||
              account?.computer_profile?.egress?.bound_ip ||
              null
            signal?.throwIfAborted()
            lastAuthMethod = authMethod
            const target = authMethod === 'api_key' ? 'gemini' : 'antigravity'
            if (target === 'antigravity') {
              const wafDisabled =
                policy.waf_sanitizer.enabled === false ||
                (promptPolicy?.wafSanitizer ?? promptPolicy?.waf_sanitizer)?.enabled === false
              if (wafDisabled) {
                admissionDenied = true
                const denied = fail(503, 'gemini_waf_required')
                denied.localError = true
                denied.failoverable = false
                throw denied
              }
              if (turnSessionKey) {
                turnLease = await acquireTurn([turnSessionKey])
                if (!turnLease) {
                  admissionDenied = true
                  const code = turnLease === false ? 'gemini_operation_busy' : 'gemini_turn_state_unavailable'
                  const denied = fail(503, code)
                  denied.localError = true
                  denied.retryable = true
                  denied.failoverable = false
                  throw denied
                }
              }
              if (turnLease?.signal) {
                turnSignal = signal ? AbortSignal.any([signal, turnLease.signal]) : turnLease.signal
              }
              turnSignal?.throwIfAborted()
            }

            const effectivePrevConvMem = forceInboundFeatureReset ? null : prevConvMem
            const effectiveContBinding = forceInboundFeatureReset ? null : activeContinuationBinding
            const effectiveRespBinding = forceInboundFeatureReset ? null : activeResponseIdBinding
            const alreadyPurifiedOnAccount = Boolean(
              effectivePrevConvMem?.accountId === id && effectivePrevConvMem?.purified === true,
            )
            const prevMemAccountId = effectivePrevConvMem?.accountId || effectivePrevConvMem?.lastAccountId || null
            const hasForeignTools = hasForeignMultiProtocolToolIds(rawInboundBody, id, geminiToolIdOwners)
            const accountChanged = Boolean(
              forceInboundFeatureReset ||
                (prevMemAccountId && prevMemAccountId !== id) ||
                (effectiveContBinding && effectiveContBinding.accountId !== id) ||
                (effectiveRespBinding && effectiveRespBinding.accountId !== id) ||
                (lastAttemptedAccountId && lastAttemptedAccountId !== id) ||
                (hasForeignTools && !alreadyPurifiedOnAccount),
            )
            lastAttemptedAccountId = id

            const accountCanonicalConvId = scopedConversationId({
              ownerScope,
              poolId: resolvedOriginPoolId,
              apiKeyId: apiKeyRecord?.id || apiKeyKind || 'anon',
              accountId: id,
              sessionId: resolvedSessionId,
            })

            let outboundConversationId = null
            let switchedAccount = accountChanged
            let sessionReset = false
            if (target === 'antigravity') {
              if (
                !antigravityAdmissionChecked &&
                inboundProtocol &&
                inboundProtocol !== 'gemini-session' &&
                (effectiveParsedIr || effectiveRawInboundBody)
              ) {
                try {
                  await ensureAntigravityRemoteImagesMaterialized()
                  validateAntigravityTargetAdmission(inboundProtocol, effectiveRawInboundBody, {
                    ir: effectiveParsedIr,
                    continuationBinding,
                    targetAccountId: id,
                    acpPolicy: baseAcpPolicy,
                  })
                  antigravityAdmissionChecked = true
                } catch (admErr) {
                  admErr.retryable = false
                  admErr.failoverable = false
                  admErr.tripCircuit = false
                  admErr.localError = true
                  throw admErr
                }
              }
              if (inboundProtocol === 'openai-responses' && effectivePreviousResponseId && !hasFullResponsesHistory) {
                const expectedAcc = responseIdBinding?.accountId || continuationBinding?.accountId || null
                if (!expectedAcc || expectedAcc !== id || sessionConflictRetried) {
                  const notFoundErr = fail(404, 'conversation_not_found', FAILURES.conversation_not_found[1])
                  notFoundErr.retryable = false
                  notFoundErr.failoverable = false
                  notFoundErr.tripCircuit = false
                  notFoundErr.localError = true
                  notFoundErr.localAccountSwitchGuard = Boolean(expectedAcc && expectedAcc !== id)
                  throw notFoundErr
                }
              }
              if (accountChanged) {
                // Cross-account switch: derive an account-isolated deterministic `cs_<24hex>` (matching
                // Anthropic's per-slot session derivation) unless a targeted-429 feature reset or collision
                // demands a fresh random id.
                outboundConversationId =
                  forceInboundFeatureReset || attemptUsedConversationIds.has(accountCanonicalConvId)
                    ? randomConversationId(attemptUsedConversationIds)
                    : accountCanonicalConvId
                switchedAccount = true
                sessionReset = true
              } else if (
                effectiveContBinding &&
                !sessionConflictRetried &&
                effectiveContBinding.accountId === id &&
                CONV_ID.test(effectiveContBinding.conversationId)
              ) {
                outboundConversationId = effectiveContBinding.conversationId
              } else if (
                effectiveRespBinding &&
                !sessionConflictRetried &&
                effectiveRespBinding.accountId === id &&
                CONV_ID.test(effectiveRespBinding.conversationId || '')
              ) {
                outboundConversationId = effectiveRespBinding.conversationId
              } else if (
                effectivePrevConvMem &&
                effectivePrevConvMem.accountId === id &&
                attempts === 1 &&
                !sessionConflictRetried &&
                CONV_ID.test(effectivePrevConvMem.outboundConversationId || '')
              ) {
                outboundConversationId = effectivePrevConvMem.outboundConversationId
              } else if (
                attempts === 1 &&
                !sessionConflictRetried &&
                !effectivePrevConvMem?.pendingReset &&
                (!effectivePrevConvMem || effectivePrevConvMem.accountId === id) &&
                (!effectiveContBinding || effectiveContBinding.accountId === id) &&
                (!effectiveRespBinding || effectiveRespBinding.accountId === id) &&
                !attemptUsedConversationIds.has(accountCanonicalConvId)
              ) {
                outboundConversationId = accountCanonicalConvId
              } else if (isDerivedSession && (sessionConflictRetried || effectivePrevConvMem?.pendingReset)) {
                // Concurrent identical-prompt derived_* calls must isolate onto a random conversation_id
                // without sending X-Craggemini-Session-Reset (which would cancel the concurrent sibling).
                outboundConversationId = randomConversationId(attemptUsedConversationIds)
                sessionReset = false
              } else {
                const nextRec = nextRecoveryConversationId(
                  effectiveRespBinding?.conversationId || accountCanonicalConvId,
                  attemptUsedConversationIds,
                  recoveryEpoch + 1,
                )
                outboundConversationId = nextRec.conversationId
                recoveryEpoch = nextRec.epoch
                sessionReset = Boolean(sessionConflictRetried || effectivePrevConvMem?.pendingReset)
              }
              if (outboundConversationId) attemptUsedConversationIds.add(outboundConversationId)
            }
            const inheritedToolSeedKey = !forceInboundFeatureReset
              ? (effectiveContBinding?.accountId === id && effectiveContBinding?.toolSeedKey) ||
                (effectivePrevConvMem?.accountId === id && effectivePrevConvMem?.toolSeedKey) ||
                null
              : null
            const sessionPurified = Boolean(
              forceInboundFeatureReset ||
                switchedAccount ||
                alreadyPurifiedOnAccount ||
                (prevMemAccountId === id && effectivePrevConvMem?.purified === true) ||
                hasForeignTools ||
                inheritedToolSeedKey,
            )
            const activeToolSeedKey = sessionPurified
              ? forceInboundFeatureReset && featureResetNonce
                ? `gemini:${id}:reset:${featureResetNonce}`
                : inheritedToolSeedKey || `gemini:${id}`
              : null
            const accountToolSeed = activeToolSeedKey ? deriveAccountToolIdKey(activeToolSeedKey) : null
            let attemptPassthroughHeaders = forceInboundFeatureReset ? null : passthroughHeaders
            if (
              !forceInboundFeatureReset &&
              sessionPurified &&
              passthroughHeaders &&
              typeof passthroughHeaders === 'object'
            ) {
              const filteredHeaders = {}
              for (const [hk, hv] of Object.entries(passthroughHeaders)) {
                if (String(hk).toLowerCase() === 'x-codex-turn-metadata') continue
                filteredHeaders[hk] = hv
              }
              attemptPassthroughHeaders = Object.keys(filteredHeaders).length ? filteredHeaders : null
            }
            const attemptInboundHeaders =
              forceInboundFeatureReset || switchedAccount ? stripInboundFeatureHeaders(inboundHeaders) : inboundHeaders
            attemptConversationId = outboundConversationId
            if (outboundConversationId) lastConversationId = outboundConversationId

            const attemptRequestId = buildAttemptRequestId(workerRequestIdBase, attempts)
            const proxySha256 = proxyUrl ? crypto.createHash('sha256').update(proxyUrl).digest('hex') : undefined
            const gatewayPolicy =
              typeof getRoutingConfig === 'function'
                ? {
                    queue_wait_ms: policy.pool.queue_timeout_ms,
                    first_byte_timeout_ms: attemptPoolPolicy.first_byte_timeout_ms,
                    stream_idle_timeout_ms: policy.pool.idle_timeout_ms,
                  }
                : undefined
            const turnTimeoutMs = Math.max(STREAM_TURN_MS, (policy.pool.timeout_ms || 300_000) + 15_000)

            let directTarget = null
            if (streamHost && target === 'antigravity' && effectiveDirectClient) {
              directTarget = await effectiveDirectClient.resolveTarget({
                id,
                proxyId,
                proxyUrl,
                proxySha256,
                ...(egressOptions ? { egressOptions } : {}),
                ...(boundRequestIp ? { requestIp: boundRequestIp } : {}),
                model: resolved.upstreamModel,
              })
            }

            const supportsAnthropicWire =
              target === 'antigravity' && targetSupportsWireProtocol(directTarget, 'anthropic')
            const supportsGeminiWire = target === 'antigravity' && targetSupportsWireProtocol(directTarget, 'gemini')
            const supportsOpenAIResponsesWire =
              target === 'antigravity' && targetSupportsWireProtocol(directTarget, 'openai-responses')
            const supportsOpenAIChatWire =
              target === 'antigravity' && targetSupportsWireProtocol(directTarget, 'openai-chat')
            const supportsCleanAcpText = target === 'antigravity' && targetSupportsCleanAcpText(directTarget)
            const supportsAcpAdmission = target === 'antigravity' && targetSupportsAcpAdmission(directTarget)
            const supportsAcpCustomAgent = target === 'antigravity' && targetSupportsAcpCustomAgent(directTarget)
            const omitSystemPromptModeForTarget = supportsAcpAdmission && !supportsAcpCustomAgent
            const useProviderResult = target === 'antigravity' && targetSupportsProviderResult(directTarget)
            const effectiveSessionEphemeral =
              supportsAcpAdmission && Boolean(sessionEphemeral) && !continuationBinding && !responseIdBinding
            const targetAcpCaps = target === 'antigravity' ? resolveTargetAcpCapabilities(directTarget) : null
            const frozenSessionPreset =
              target === 'antigravity' && !effectiveSessionEphemeral && !(isCompact || isResponsesCompact)
                ? resolveOrFreezeSessionPreset({
                    sessionKey: effectiveStickyKey || activeSessionId || null,
                    conversationId: effectiveContBinding?.conversationId || outboundConversationId || accountCanonicalConvId || null,
                    defaultPreset: promptPolicy?.preset,
                    ts: now(),
                  })
                : normalizeCragGeminiPersonaPreset(promptPolicy?.preset)
            const effectivePromptPolicy =
              promptPolicy && typeof promptPolicy === 'object'
                ? promptPolicy.preset === frozenSessionPreset
                  ? promptPolicy
                  : { ...promptPolicy, preset: frozenSessionPreset }
                : promptPolicy
            const effectiveTargetAcpPolicy =
              target === 'antigravity'
                ? resolveEffectiveAgyAcpPolicy({
                    routingOverrides: acpOverrides,
                    targetProtocolCapabilities: targetAcpCaps,
                  })
                : baseAcpPolicy

            let canonicalized = null
            if (
              target === 'antigravity' &&
              inboundProtocol &&
              inboundProtocol !== 'gemini-session' &&
              effectiveRawInboundBody &&
              typeof effectiveRawInboundBody === 'object' &&
              !Array.isArray(effectiveRawInboundBody)
            ) {
              const extraKeySig = effectiveTargetAcpPolicy.extraAllowedBodyKeys.join(',')
              const attemptPrefixKey = outboundConversationId || accountCanonicalConvId
              const canonKey = `${supportsAcpAdmission ? 1 : 0}:${supportsCleanAcpText ? 1 : 0}:${isCompact || isResponsesCompact ? 1 : 0}:${resolved.upstreamModel || ''}:${extraKeySig}:${switchedAccount ? 1 : 0}:${forceInboundFeatureReset ? featureResetNonce || '1' : ''}:${frozenSessionPreset}`
              canonicalized = canonicalCache.get(canonKey) || null
              if (!canonicalized) {
                canonicalized = canonicalizeInboundForAntigravity(inboundProtocol, effectiveRawInboundBody, {
                  policy: effectivePromptPolicy,
                  headers: attemptInboundHeaders,
                  targetSupportsAcpAdmission: supportsAcpAdmission,
                  escapeSlashes: !supportsCleanAcpText,
                  isCompact: isCompact || isResponsesCompact,
                  acpOverrides,
                  targetProtocolCapabilities: targetAcpCaps,
                  model: resolved.upstreamModel,
                  publicModel: resolved.publicId,
                  resolvedModel: resolved,
                  prefixCacheKey:
                    !effectiveSessionEphemeral && attemptPrefixKey ? `${attemptPrefixKey}\0${canonKey}` : '',
                  prefixCacheNow: now(),
                })
                canonicalCache.set(canonKey, canonicalized)
              }
              // Post-canonicalization admission check: accounts for folded `<system-reminder>` and decoded
              // inline text attachments, enforces `continuationBinding.accountId === id`, and honors the
              // target worker's effective `prompt_overflow_policy` (`truncate` vs `reject`).
              try {
                validateAntigravityTargetAdmission(inboundProtocol, canonicalized.body, {
                  routeModel: model || resolved?.publicId || null,
                  continuationBinding: effectiveContBinding,
                  targetAccountId: id,
                  acpPolicy: effectiveTargetAcpPolicy,
                })
              } catch (admErr) {
                admErr.retryable = false
                admErr.failoverable = false
                admErr.tripCircuit = false
                admErr.localError = true
                throw admErr
              }
            }

            let wireProtocol = null
            let passthroughProtocol = null
            let outboundBody = null
            let outboundBodyMeta = null
            const passthroughInput = canonicalized?.body || effectiveRawInboundBody
            const requiresGeminiWireForImageOutput = shouldUseGeminiWireForImageOutput({
              target,
              supportsGeminiWire,
              inboundProtocol,
              passthroughInput,
              resolved,
              parsedIr,
            })

            if (
              target === 'antigravity' &&
              inboundProtocol === 'anthropic' &&
              supportsAnthropicWire &&
              passthroughInput &&
              typeof passthroughInput === 'object' &&
              Array.isArray(passthroughInput.messages)
            ) {
              wireProtocol = 'anthropic'
              passthroughProtocol = 'anthropic'
              outboundBody = injectUntieredDefaultEffort(
                {
                  ...passthroughInput,
                  model: resolved.upstreamModel,
                },
                {
                  wireProtocol,
                  resolved,
                  thinkingDisabled: effectiveThinkingDisabled,
                  parsedIr,
                },
              )
              outboundBodyMeta = {
                target,
                wireProtocol: 'anthropic',
                source: 'craggemini_anthropic',
                report: canonicalized?.report || null,
              }
            } else if (
              target === 'antigravity' &&
              inboundProtocol === 'openai-responses' &&
              supportsOpenAIResponsesWire &&
              !requiresGeminiWireForImageOutput &&
              passthroughInput &&
              typeof passthroughInput === 'object' &&
              !Array.isArray(passthroughInput) &&
              (typeof passthroughInput.input === 'string' || Array.isArray(passthroughInput.input))
            ) {
              wireProtocol = 'openai-responses'
              passthroughProtocol = 'openai-responses'
              outboundBody = injectUntieredDefaultEffort(
                {
                  ...passthroughInput,
                  model: resolved.upstreamModel,
                },
                {
                  wireProtocol,
                  resolved,
                  thinkingDisabled: effectiveThinkingDisabled,
                  parsedIr,
                },
              )
              outboundBodyMeta = {
                target,
                wireProtocol: 'openai-responses',
                source: 'craggemini_openai_responses',
                report: canonicalized?.report || null,
              }
            } else if (
              target === 'antigravity' &&
              inboundProtocol === 'openai-chat' &&
              supportsOpenAIChatWire &&
              !requiresGeminiWireForImageOutput &&
              passthroughInput &&
              typeof passthroughInput === 'object' &&
              !Array.isArray(passthroughInput) &&
              Array.isArray(passthroughInput.messages)
            ) {
              wireProtocol = 'openai-chat'
              passthroughProtocol = 'openai-chat'
              outboundBody = injectUntieredDefaultEffort(
                {
                  ...passthroughInput,
                  model: resolved.upstreamModel,
                },
                {
                  wireProtocol,
                  resolved,
                  thinkingDisabled: effectiveThinkingDisabled,
                  parsedIr,
                },
              )
              outboundBodyMeta = {
                target,
                wireProtocol: 'openai-chat',
                source: 'craggemini_openai_chat',
                report: canonicalized?.report || null,
              }
            } else if (
              target === 'antigravity' &&
              inboundProtocol === 'gemini' &&
              passthroughInput &&
              typeof passthroughInput === 'object' &&
              Array.isArray(passthroughInput.contents) &&
              ((policy.official_passthrough !== false &&
                policy.protocols?.['google.gemini']?.mode !== 'convert' &&
                supportsGeminiWire) ||
                (!targetBodyFor && !geminiBody))
            ) {
              const candidateBody = {
                ...passthroughInput,
                model: resolved.upstreamModel,
                ...(!supportsAcpAdmission && !effectiveSessionEphemeral && outboundConversationId
                  ? { conversation_id: outboundConversationId }
                  : {}),
              }
              const preparedGemini = prepareDirectNativeTurnBody(resolved.upstreamModel, candidateBody, {
                preserveThought: !sessionPurified,
                stripThoughtSignatures: sessionPurified,
              })
              if (preparedGemini) {
                if (omitSystemPromptModeForTarget) {
                  delete preparedGemini.system_prompt_mode
                  delete preparedGemini.custom_agent_profile
                }
                wireProtocol = supportsGeminiWire ? 'gemini' : null
                passthroughProtocol = 'gemini'
                outboundBody = injectUntieredDefaultEffort(preparedGemini, {
                  wireProtocol,
                  resolved,
                  thinkingDisabled: effectiveThinkingDisabled,
                  parsedIr,
                })
                outboundBodyMeta = {
                  target,
                  wireProtocol: wireProtocol || 'raw',
                  source: 'craggemini',
                  report: canonicalized?.report || null,
                }
              }
            }

            let attemptIrPrefixCommit = null
            if (!outboundBody) {
              if (supportsGeminiWire) wireProtocol = 'gemini'
              // Google / Gemini nodes strictly enforce passthrough (never inject Anthropic prompts).
              const fallbackConvId = !supportsAcpAdmission && !effectiveSessionEphemeral ? outboundConversationId : null
              const fallbackPrefixKey = outboundConversationId || accountCanonicalConvId
              let rawOutboundBody
              if (remoteImagesChanged && target === 'antigravity' && effectiveParsedIr) {
                const builtRemoteIr = buildGeminiRequest(effectiveParsedIr, {
                  target: 'antigravity',
                  model: resolved.upstreamModel,
                  escapeSlashes: !supportsCleanAcpText,
                })
                const normalizedRemoteIr = normalizeGeminiOutboundPrompt(builtRemoteIr, {
                  target: 'antigravity',
                  policy: effectivePromptPolicy,
                  headers: attemptInboundHeaders,
                  escapeSlashes: !supportsCleanAcpText,
                  omitSystemPromptMode: omitSystemPromptModeForTarget,
                  isCompact: isCompact || isResponsesCompact,
                  acpOverrides,
                  targetProtocolCapabilities: targetAcpCaps,
                })
                rawOutboundBody = fallbackConvId
                  ? { ...normalizedRemoteIr.body, conversation_id: fallbackConvId }
                  : normalizedRemoteIr.body
                outboundBodyMeta = {
                  target,
                  wireProtocol: wireProtocol || 'gemini',
                  source: 'craggemini',
                  report: normalizedRemoteIr.report || null,
                }
              } else {
                rawOutboundBody = targetBodyFor
                  ? targetBodyFor(target, {
                      upstreamModel: resolved.upstreamModel,
                      publicModel: resolved.publicId,
                      resolvedEffort: resolved.resolvedEffort || null,
                      upstreamIsTiered: resolved.upstreamIsTiered === true,
                      ...(fallbackConvId ? { conversationId: fallbackConvId } : {}),
                      ...(target === 'antigravity' && !effectiveSessionEphemeral && fallbackPrefixKey
                        ? {
                            prefixCacheKey: fallbackPrefixKey,
                            onPrefixCommit: (commit) => {
                              attemptIrPrefixCommit = commit
                            },
                          }
                        : {}),
                      switchedAccount,
                      resetFeatures: forceInboundFeatureReset || switchedAccount,
                      resetNonce: featureResetNonce,
                      escapeSlashes: !supportsCleanAcpText,
                      omitSystemPromptMode: omitSystemPromptModeForTarget,
                      targetProtocolCapabilities: targetAcpCaps,
                      frozenPreset: frozenSessionPreset,
                    })
                  : fallbackConvId && geminiBody && typeof geminiBody === 'object'
                    ? { ...geminiBody, conversation_id: fallbackConvId }
                    : geminiBody
              }
              outboundBody = injectUntieredDefaultEffort(
                rawOutboundBody && typeof rawOutboundBody === 'object' && 'model' in rawOutboundBody
                  ? { ...rawOutboundBody, model: resolved.upstreamModel }
                  : rawOutboundBody,
                {
                  wireProtocol,
                  resolved,
                  thinkingDisabled: effectiveThinkingDisabled,
                  parsedIr,
                },
              )
            }

            if ((sessionPurified || forceInboundFeatureReset) && outboundBody && typeof outboundBody === 'object') {
              const purifyProto =
                passthroughProtocol ||
                wireProtocol ||
                (Array.isArray(outboundBody.contents) ? 'gemini' : inboundProtocol)
              // All cross-account switches (not only 429) strip inbound identity/session/cache metadata
              // alongside cross-account thinking signatures and per-account tool ID permutation.
              outboundBody = resetInboundRequestFeaturesForFailover(purifyProto, outboundBody, {
                toolIdSeed: accountToolSeed,
                stripPreviousResponseId: forceInboundFeatureReset
                  ? hasFullResponsesHistory || !effectiveRespBinding
                  : hasFullResponsesHistory,
                targetAccountId: id,
              })
              if (
                target === 'antigravity' &&
                !supportsAcpAdmission &&
                !effectiveSessionEphemeral &&
                outboundConversationId &&
                purifyProto === 'gemini'
              ) {
                outboundBody = { ...outboundBody, conversation_id: outboundConversationId }
              }
            }
            // Upstream always streams; the public handler collects SSE for non-streaming callers.
            if (streamHost && target === 'antigravity' && outboundBody?.stream === false) {
              outboundBody = { ...outboundBody, stream: true }
            }
            if (outboundBodyMeta) {
              onOutboundBody?.(outboundBody, {
                ...outboundBodyMeta,
                ...(sessionPurified ? { session_purified: true, switched_account: switchedAccount } : {}),
                ...(forceInboundFeatureReset || switchedAccount ? { inbound_features_reset: true } : {}),
              })
            } else if (
              (sessionPurified || forceInboundFeatureReset) &&
              outboundBody &&
              typeof outboundBody === 'object'
            ) {
              onOutboundBody?.(outboundBody, {
                target,
                wireProtocol: wireProtocol || 'gemini',
                source: target === 'antigravity' ? 'craggemini' : 'gemini_api',
                session_purified: sessionPurified,
                switched_account: switchedAccount,
                ...(forceInboundFeatureReset || switchedAccount ? { inbound_features_reset: true } : {}),
              })
            }

            const sendProviderResult =
              useProviderResult || wireProtocol === 'openai-responses' || wireProtocol === 'openai-chat'

            if (streamHost) {
              turnSignal?.throwIfAborted()
              if (directTarget) {
                const directOutcome = await effectiveDirectClient.openDirectStream(directTarget, {
                  model: resolved.upstreamModel,
                  requestId: attemptRequestId,
                  bodyObj: outboundBody,
                  gatewayPolicy,
                  wireProtocol,
                  providerResult: sendProviderResult,
                  sessionReset,
                  sessionEphemeral: effectiveSessionEphemeral,
                  isCompact,
                  isResponsesCompact,
                  conversationId: outboundConversationId,
                  ...(attemptPassthroughHeaders ? { passthroughHeaders: attemptPassthroughHeaders } : {}),
                  ...(sessionPurified ? { stripThoughtSignatures: true } : {}),
                  signal: turnSignal,
                  timeoutMs: turnTimeoutMs,
                })
                if (directOutcome.ok) {
                  lastUpstreamStatus = 200
                  activeInfer = { id, request_id: attemptRequestId, directTarget }
                  streamResponse = directOutcome.res
                } else if (!directOutcome.fallback) {
                  if (
                    typeof directOutcome.error?.code === 'string' &&
                    (directOutcome.error.code.startsWith('license_') ||
                      directOutcome.error.code === 'gemini_native_worker_unavailable')
                  ) {
                    effectiveDirectClient.invalidate(id)
                  }
                  if (Number.isInteger(directOutcome.error?.upstreamStatus)) {
                    lastUpstreamStatus = directOutcome.error.upstreamStatus
                  }
                  throw directOutcome.error
                } else {
                  effectiveDirectClient.invalidate(id)
                  if (directOutcome.mayHaveSubmitted) {
                    directFallbackMayHaveSubmitted = true
                    await cancelInfer({ id, request_id: attemptRequestId, directTarget })
                    if (cancellationUnconfirmed) throw fail(503, 'gemini_cancellation_unconfirmed')
                  }
                }
              }
              if (!streamResponse) {
                turnSignal?.throwIfAborted()
                const inferRequestId = directFallbackMayHaveSubmitted
                  ? buildAttemptRequestId(workerRequestIdBase, attempts, 'fb')
                  : attemptRequestId
                const res = await streamHost(
                  'infer',
                  {
                    id,
                    proxy_id: proxyId,
                    proxy_url: proxyUrl,
                    ...(proxySha256 ? { proxy_sha256: proxySha256 } : {}),
                    ...(egressOptions ? { egress_options: egressOptions } : {}),
                    ...(boundRequestIp ? { request_ip_address: boundRequestIp } : {}),
                    model: resolved.upstreamModel,
                    request_id: inferRequestId,
                    ...(gatewayPolicy ? { gateway_policy: gatewayPolicy } : {}),
                    ...(wireProtocol ? { wire_protocol: wireProtocol } : {}),
                    ...(sendProviderResult ? { provider_result: true } : {}),
                    ...(sessionReset ? { session_reset: true } : {}),
                    ...(outboundConversationId ? { conversation_id: outboundConversationId } : {}),
                    body: outboundBody,
                  },
                  { signal: turnSignal, timeoutMs: turnTimeoutMs },
                )
                if (Number.isInteger(res?.statusCode)) lastUpstreamStatus = res.statusCode
                const contentType = String(res.headers?.['content-type'] || '')
                  .split(';')[0]
                  .trim()
                  .toLowerCase()
                if (res.statusCode === 200 && contentType === 'text/event-stream') {
                  activeInfer = { id, request_id: inferRequestId }
                  streamResponse = res
                } else {
                  const errBody = await readErrorPayload(res)
                  throw buildMappedInferFailure(errBody, res.statusCode, res.headers)
                }
              }
            } else {
              throw fail(503, 'gemini_host_unavailable', 'Gemini streaming infer transport is required')
            }

            let streamingPhaseEmitted = false
            const markCommitted = () => {
              emittedOutput = true
              activeCommitted = true
              if (!streamingPhaseEmitted) {
                streamingPhaseEmitted = true
                emitLivePhase(
                  requestId,
                  {
                    phase: 'streaming',
                    attempt_count: attempts,
                    vm_id: vmId,
                    account_id: id,
                    vm_owner_user_id: envOwner,
                    ttft_ms: Math.max(0, now() - turnStartedAt),
                    ...(attemptSlotCode ? { active_provider: attemptSlotCode } : {}),
                  },
                  callRequestLog,
                )
              }
              if (activeLeaseId && !commitPromise) {
                const lid = activeLeaseId
                commitPromise = rt.commitLease(lid).catch(() => {})
              }
            }

            const cancelActiveInferEarly = () => {
              if (!activeInfer) return
              earlyCancellation = cancelInfer(activeInfer)
              activeInfer = null
            }

            const notifyLocalToolDrain =
              target === 'antigravity' &&
              (effectiveContBinding?.accountId === id || continuationCallIds.length > 0) &&
              typeof onLocalToolDrain === 'function'
                ? onLocalToolDrain
                : null
            let collected
            if (streamResponse && passthroughProtocol) {
              collected = await consumePassthroughStreamResponse(streamResponse, {
                wireProtocol: passthroughProtocol,
                toolContract: nativeToolContract(canonicalized?.body || rawInboundBody, passthroughProtocol),
                model: resolved.publicId,
                restoreContext,
                toolSchemasByName: canonicalized?.toolSchemasByName || null,
                accountToolSeed,
                onEarlyStop: cancelActiveInferEarly,
                wantStream,
                onRawSseFrame,
                onLocalToolDrain: notifyLocalToolDrain,
                onCommit: markCommitted,
                signal: turnSignal,
                startedAt: turnStartedAt,
                now,
                thinkingCommitGraceMs,
                streamPoolPolicy: attemptPoolPolicy,
                streamSilenceGraceMs,
              })
              activeInfer = null
            } else {
              collected = await consumeStreamResponse(streamResponse, {
                model: resolved.publicId,
                target,
                restoreContext,
                accountToolSeed,
                signal: turnSignal,
                startedAt: turnStartedAt,
                now,
                onEarlyStop: cancelActiveInferEarly,
                onLocalToolDrain: notifyLocalToolDrain,
                streamPoolPolicy: attemptPoolPolicy,
                streamSilenceGraceMs,
                onEvent: (event) => {
                  const committed = onEvent?.(event, markCommitted)
                  if (typeof committed === 'boolean') {
                    if (committed) markCommitted()
                  } else if (event && CONTENT_OUTPUT_EVENTS.has(event.kind)) {
                    markCommitted()
                  }
                },
              })
              activeInfer = null
            }

            if (earlyCancellation) await earlyCancellation
            if (turnLease?.signal?.aborted) throw fail(503, 'gemini_turn_state_unavailable')
            const reportedConvId =
              target === 'antigravity' &&
              typeof collected.meta?.conversationId === 'string' &&
              CONV_ID.test(collected.meta.conversationId) &&
              !(
                switchedAccount &&
                attemptUsedConversationIds.has(collected.meta.conversationId) &&
                collected.meta.conversationId !== outboundConversationId
              )
                ? collected.meta.conversationId
                : outboundConversationId
            const finishedAt = now()
            const attemptLatencyMs = Math.max(0, finishedAt - attemptStartedAt)
            if (reportedConvId) lastConversationId = reportedConvId
            const reportedModel =
              typeof collected.reportedModel === 'string' && collected.reportedModel.trim()
                ? collected.reportedModel.trim()
                : null
            const usageObj = collected.usage || {}
            const cacheReadTokens = Number(usageObj.cache_read_input_tokens ?? usageObj.cache_read_tokens ?? 0)
            const cacheWriteTokens = Number(
              usageObj.cache_creation_input_tokens ??
                usageObj.cache_creation_tokens ??
                usageObj.cached_write_tokens ??
                0,
            )
            const totalUsedTokens =
              Number(usageObj.input_tokens || 0) +
              Number(usageObj.output_tokens || 0) +
              cacheReadTokens +
              cacheWriteTokens +
              Number(usageObj.reasoning_tokens || 0)
            const effectiveContinuationBinding =
              continuationBinding ||
              (continuationCallIds.length > 0 && reportedConvId
                ? resolveToolContinuationByConvId(reportedConvId, finishedAt)
                : null)
            const explicitLocalToolDrain =
              collected.providerResult?.local_tool_drain === true || collected.meta?.localToolDrain === true
            const isLocalToolDrain =
              target === 'antigravity' &&
              Boolean(effectiveContinuationBinding) &&
              effectiveContinuationBinding.accountId === id &&
              collected.meta?.awaitingToolResults === true &&
              Array.isArray(collected.toolCalls) &&
              collected.toolCalls.length > 0 &&
              totalUsedTokens === 0 &&
              // #2435: `providerModelVersion` is set only by upstream evidence (provider_result or a native
              // `modelVersion` frame), never by a formatted-exit `model` echo; a native frame proves the model ran.
              (explicitLocalToolDrain || !collected.providerModelVersion)
            const effectiveParentRequestId = isLocalToolDrain
              ? effectiveContinuationBinding.parentRequestId || null
              : requestId || null

            if (Array.isArray(collected?.toolCalls)) {
              for (const tc of collected.toolCalls) {
                if (typeof tc?.id === 'string' && tc.id.trim()) {
                  geminiToolIdOwners.recordId(tc.id.trim(), id)
                }
              }
            }
            if (!effectiveSessionEphemeral) {
              rememberConversation(
                effectiveStickyKey,
                id,
                reportedConvId,
                finishedAt,
                attemptUsedConversationIds,
                recoveryEpoch,
                { purified: sessionPurified, toolSeedKey: activeToolSeedKey },
              )
              if (target === 'antigravity') {
                if (passthroughProtocol && canonicalized?.prefixCommit) {
                  confirmSanitizerPrefix(canonicalized.prefixCommit, finishedAt)
                }
                if (attemptIrPrefixCommit) confirmSanitizerPrefix(attemptIrPrefixCommit, finishedAt)
              }
            }
            const fallbackRespIdVal =
              typeof fallbackResponseId === 'function' ? fallbackResponseId() : fallbackResponseId
            const recordedResponseId =
              (typeof collected?.providerResult?.response_id === 'string' &&
                collected.providerResult.response_id.trim()) ||
              (typeof collected?.responseId === 'string' && collected.responseId.trim()) ||
              (typeof collected?.passthroughJson?.id === 'string' && collected.passthroughJson.id.trim()) ||
              (typeof fallbackRespIdVal === 'string' && fallbackRespIdVal.trim()) ||
              (inboundProtocol === 'openai-responses' && typeof collected?.id === 'string' && collected.id.trim()) ||
              (inboundProtocol === 'openai-responses' ? `resp_${crypto.randomBytes(12).toString('hex')}` : null)
            if (inboundProtocol === 'openai-responses' && recordedResponseId) {
              recordResponseIdBinding(
                { ...responseBindingScope, responseId: recordedResponseId },
                { accountId: id, conversationId: reportedConvId, sessionId: activeSessionId },
                finishedAt,
              )
            }
            if (
              target === 'antigravity' &&
              !effectiveSessionEphemeral &&
              !(isCompact || isResponsesCompact) &&
              (reportedConvId || outboundConversationId)
            ) {
              rememberSessionPreset(reportedConvId || outboundConversationId, frozenSessionPreset, finishedAt)
            }
            recordToolContinuation(
              id,
              collected,
              finishedAt,
              continuationCallIds,
              effectiveStickyKey,
              effectiveParentRequestId,
              activeSessionId,
              reportedConvId || outboundConversationId,
              activeToolSeedKey,
            )
            const usageVia = account?.auth_method === 'api_key' ? 'gemini_api_key' : 'craggemini'
            recordAccountUsage(apiKeyRecord, resolved.publicId, collected.usage || {}, { via: usageVia })
            repeatRateLimitGuard.recordSuccess(repeatKey)

            // Commit and release lease in Rust `kin-scheduler`.
            if (activeLeaseId) {
              await (commitPromise || rt.commitLease(activeLeaseId).catch(() => {}))
            }
            const ttftMs = Number.isFinite(collected.timing?.ttftMs)
              ? Math.max(0, Math.round(collected.timing.ttftMs))
              : undefined
            lastAccountSuccessAt.set(id, now())
            if (slotPrefs?.resolved?.(id)?.unschedulable?.reason === 'verification_required') {
              try {
                const clearedPref = slotPrefs.clearUnschedulable(id)
                pushImmediateUnschedulableTelemetry(id, {
                  schedulable: clearedPref?.schedulable !== false,
                  reason: null,
                })
                boundLifecycleTracker?.onCredentialStateChange?.({
                  slotId: `gemini:${id}`,
                  provider: 'gemini',
                  isHealthy: true,
                  state: 'active',
                })
              } catch {}
            }
            await releaseActiveLeaseNow({
              outcome: 'ok',
              http_status: lastUpstreamStatus ?? 200,
              ...(ttftMs != null ? { ttft_ms: ttftMs } : {}),
              ...(totalUsedTokens > 0 ? { tokens_used: totalUsedTokens } : {}),
            })

            try {
              if (isLocalToolDrain) {
                attemptsRepoRef?.removeByRequestId?.(requestId)
              } else {
                attemptsRepoRef?.complete?.(requestId, attempts, {
                  upstreamStatus: lastUpstreamStatus ?? 200,
                  errorScope: null,
                  action: 'ok',
                  cooldownUntil: null,
                  downstreamCommitted: true,
                  terminalState: 'verified',
                  usage: collected.usage || null,
                  ttftMs: collected.timing?.ttftMs ?? null,
                  latencyMs: attemptLatencyMs,
                })
              }
            } catch {}
            attemptRecords.push({
              attempt_no: attempts,
              account_id: id,
              vm_id: vmId,
              upstream_model: reportedModel || resolved.upstreamModel,
              ...(reportedConvId ? { conversation_id: reportedConvId } : {}),
              selection_reason: selectionReason,
              upstream_status: lastUpstreamStatus ?? 200,
              error_code: null,
              action: 'ok',
              latency_ms: attemptLatencyMs,
            })
            if (
              completedInferenceEvidence(collected, {
                localToolDrain: isLocalToolDrain,
                cancelled: signal?.aborted,
                protocolComplete: nativeProtocolCompletion.get(collected) ?? true,
              })
            ) {
              inferenceEvidence.record(id, inferenceEvidenceBinding(account, proxyUrl), {
                model: resolved.publicId,
                finishedAt,
              })
            }
            const workerCal =
              collected?.providerResult?.calibration &&
              typeof collected.providerResult.calibration === 'object' &&
              !Array.isArray(collected.providerResult.calibration)
                ? collected.providerResult.calibration
                : null
            const gwCal = canonicalized?.calibration || null
            const acpCalibration =
              workerCal || gwCal || collected?.enforcedStopSequence
                ? {
                    schema: 'acp_calibration_v1',
                    ...(gwCal || {}),
                    ...(workerCal || {}),
                    stripped_fields: [
                      ...new Set([
                        ...(Array.isArray(gwCal?.stripped_fields) ? gwCal.stripped_fields : []),
                        ...(Array.isArray(workerCal?.stripped_fields) ? workerCal.stripped_fields : []),
                      ]),
                    ],
                    stripped_cache_control_count:
                      Number(gwCal?.stripped_cache_control_count || 0) +
                      Number(workerCal?.stripped_cache_control_count || 0),
                    normalized_rules_applied: [
                      ...new Set([
                        ...(Array.isArray(canonicalized?.report?.rules_applied)
                          ? canonicalized.report.rules_applied
                          : []),
                        ...(Array.isArray(workerCal?.normalized_rules_applied)
                          ? workerCal.normalized_rules_applied
                          : []),
                      ]),
                    ],
                    unknown_top_fields_observed: [
                      ...new Set([
                        ...(Array.isArray(gwCal?.unknown_top_fields_observed) ? gwCal.unknown_top_fields_observed : []),
                        ...(Array.isArray(workerCal?.unknown_top_fields_observed)
                          ? workerCal.unknown_top_fields_observed
                          : []),
                      ]),
                    ],
                    enforced_stop_sequence: Boolean(
                      collected?.enforcedStopSequence || workerCal?.enforced_stop_sequence,
                    ),
                  }
                : null

            return {
              ...collected,
              ...(recordedResponseId && !collected?.responseId ? { responseId: recordedResponseId } : {}),
              account_id: id,
              auth_method: authMethod,
              model: resolved.publicId,
              dispatched_model: resolved.upstreamModel,
              resolved_effort: resolved.resolvedEffort || null,
              response_model: reportedModel,
              upstream_model: reportedModel || resolved.upstreamModel,
              provider: resolved.provider,
              quota_group: resolved.quotaGroup,
              attempt_count: attempts,
              attempts: attemptRecords,
              upstream_status: lastUpstreamStatus ?? 200,
              ...(acpCalibration ? { acp_calibration: acpCalibration } : {}),
              ...(passthroughProtocol && canonicalized?.report ? { prompt_normalization: canonicalized.report } : {}),
              ...(reportedConvId ? { conversation_id: reportedConvId } : {}),
              ...(isLocalToolDrain
                ? {
                    local_tool_drain: true,
                    ...(effectiveParentRequestId
                      ? { tool_continuation_parent_request_id: effectiveParentRequestId }
                      : {}),
                  }
                : {}),
            }
          } catch (error) {
            if (!emittedOutput) onResetStream?.()
            if (earlyCancellation) await earlyCancellation
            if (activeInfer) {
              if (!streamResponse?.readableEnded) await cancelInfer(activeInfer)
              activeInfer = null
            }

            if (turnLease && !signal?.aborted && (turnLease.signal?.aborted || cancellationUnconfirmed)) {
              admissionDenied = true
              const code = turnLease?.signal?.aborted
                ? 'gemini_turn_state_unavailable'
                : 'gemini_cancellation_unconfirmed'
              error = Object.assign(fail(503, code), { localError: true, retryable: false, failoverable: false })
            }
            if (error?.timing) lastTiming = error.timing
            if (error?.usage) lastUsage = error.usage
            const failedAt = now()
            const attemptLatencyMs = Math.max(0, failedAt - attemptStartedAt)
            const failure = admissionDenied ? error : localSocketResetFailure(error) || known(error) || error
            const failureCode = failure?.code
            const cancelled = signal?.aborted || failure?.name === 'AbortError' || failureCode === 'ABORT_ERR'
            const attemptUpstreamStatus =
              admissionDenied || failure?.localSocketReset === true
                ? null
                : Number.isInteger(failure?.upstreamStatus)
                  ? failure.upstreamStatus
                  : Number.isInteger(lastUpstreamStatus)
                    ? lastUpstreamStatus
                    : Number.isInteger(failure?.status)
                      ? failure.status
                      : null

            if (cancelled || admissionDenied) {
              try {
                attemptsRepoRef?.complete?.(requestId, attempts, {
                  upstreamStatus: attemptUpstreamStatus,
                  errorScope: 'request',
                  action: 'stop',
                  cooldownUntil: null,
                  downstreamCommitted: emittedOutput,
                  terminalState: admissionDenied ? 'failed' : 'cancelled',
                  usage: error?.usage || null,
                  ttftMs: error?.timing?.ttftMs ?? null,
                  latencyMs: attemptLatencyMs,
                })
              } catch {}
              attemptRecords.push({
                attempt_no: attempts,
                account_id: id,
                vm_id: vmId,
                upstream_model: resolved.upstreamModel,
                ...(attemptConversationId ? { conversation_id: attemptConversationId } : {}),
                selection_reason: selectionReason,
                upstream_status: attemptUpstreamStatus,
                error_code: admissionDenied ? failureCode : 'gemini_inference_cancelled',
                action: 'stop',
                latency_ms: attemptLatencyMs,
              })
              await releaseActiveLeaseNow({ outcome: 'aborted' })
              throw attachAttemptMeta(failure)
            }

            const maintenanceWindowMs = effectiveMaintenanceRetryWindowMs()
            const explicitMaintenanceFailure = isGeminiMaintenanceRecoveryFailure(failure, failureCode, {
              allowRestartDisconnect: false,
            })
            if (explicitMaintenanceFailure && maintenanceWindowMs > 0) {
              sawMaintenanceSignal = true
              maintenanceObservedUntil = Math.max(maintenanceObservedUntil, failedAt + maintenanceWindowMs)
            }
            const isTransientSocketRestart =
              TRANSIENT_HOST_CONNECT_CODES.has(failure?.rawSocketCode) ||
              failureCode === 'gemini_host_socket_missing' ||
              failureCode === 'gemini_host_socket_refused'
            const isMaintenanceFailure =
              explicitMaintenanceFailure ||
              (isTransientSocketRestart && maintenanceWindowMs > 0) ||
              ((sawMaintenanceSignal || maintenanceObservedUntil > failedAt) &&
                isGeminiMaintenanceRecoveryFailure(failure, failureCode, { allowRestartDisconnect: true }))

            if (isMaintenanceFailure) {
              effectiveDirectClient?.invalidate?.(id)
              cancellationUnconfirmed = false
              if (emittedOutput) {
                try {
                  attemptsRepoRef?.complete?.(requestId, attempts, {
                    upstreamStatus: attemptUpstreamStatus,
                    errorScope: 'stream',
                    action: 'stop',
                    cooldownUntil: null,
                    downstreamCommitted: true,
                    terminalState: 'failed',
                    usage: error?.usage || null,
                    ttftMs: error?.timing?.ttftMs ?? null,
                    latencyMs: attemptLatencyMs,
                  })
                } catch {}
                attemptRecords.push({
                  attempt_no: attempts,
                  account_id: id,
                  vm_id: vmId,
                  upstream_model: resolved.upstreamModel,
                  ...(attemptConversationId ? { conversation_id: attemptConversationId } : {}),
                  selection_reason: selectionReason,
                  upstream_status: attemptUpstreamStatus,
                  error_code: failureCode || 'gemini_maintenance_draining',
                  action: 'stop',
                  latency_ms: attemptLatencyMs,
                })
                if (activeCommitted && activeLeaseId) {
                  await (commitPromise || rt.commitLease(activeLeaseId).catch(() => {}))
                }
                await releaseActiveLeaseNow({ outcome: 'aborted' })
                throw attachAttemptMeta(failure)
              }

              if (maintenanceWindowStartedAt === null) {
                maintenanceWindowStartedAt = failedAt
              }
              const maintenanceDeadline = Math.min(budget.deadline, maintenanceWindowStartedAt + maintenanceWindowMs)
              const canMaintenanceRetry =
                maintenanceWindowMs > 0 &&
                !signal?.aborted &&
                maintenanceRetries < MAX_MAINTENANCE_RETRIES &&
                failedAt < maintenanceDeadline
              const maintenanceAction = canMaintenanceRetry ? 'maintenance_wait_retry' : 'stop'
              try {
                attemptsRepoRef?.complete?.(requestId, attempts, {
                  upstreamStatus: attemptUpstreamStatus ?? 503,
                  errorScope: 'maintenance',
                  action: maintenanceAction,
                  cooldownUntil: null,
                  downstreamCommitted: false,
                  terminalState: canMaintenanceRetry ? 'failed_retryable' : 'failed',
                  usage: error?.usage || null,
                  ttftMs: error?.timing?.ttftMs ?? null,
                  latencyMs: attemptLatencyMs,
                })
              } catch {}
              attemptRecords.push({
                attempt_no: attempts,
                account_id: id,
                vm_id: vmId,
                upstream_model: resolved.upstreamModel,
                ...(attemptConversationId ? { conversation_id: attemptConversationId } : {}),
                selection_reason: selectionReason,
                upstream_status: attemptUpstreamStatus ?? 503,
                error_code: failureCode || 'gemini_maintenance_draining',
                action: maintenanceAction,
                latency_ms: attemptLatencyMs,
              })
              lastError = attachAttemptMeta(failure)

              if (!canMaintenanceRetry) {
                await releaseActiveLeaseNow({ outcome: 'aborted' })
                throw lastError
              }

              const delayIdx = Math.min(maintenanceRetries, effectiveMaintenanceRetryDelaysMs.length - 1)
              const rawDelay = Math.max(0, Math.round(Number(effectiveMaintenanceRetryDelaysMs[delayIdx]) || 0))
              const waitMs = Math.max(0, Math.min(rawDelay, maintenanceDeadline - now()))
              maintenanceRetries += 1
              if (waitMs > 0) {
                try {
                  await sleep(waitMs, undefined, signal ? { signal } : undefined)
                } catch (sleepErr) {
                  await releaseActiveLeaseNow({ outcome: 'aborted' })
                  throw attachAttemptMeta(sleepErr)
                }
              }
              attempts = Math.max(0, attempts - 1)
              await reacquireForSameAccountRetry()
              continue
            }

            const isLocalToolFailure = isLocalToolContractFailure(failure)
            const isLocalBridgeDisconnect = isLocalBridgeDisconnectFailure(failure, failureCode, attemptUpstreamStatus)
            if (isLocalBridgeDisconnect) localBridgeDisconnects += 1
            const classifiedPolicy = classifyGeminiFailure(failure, {
              attemptUpstreamStatus,
              committed: emittedOutput,
              firstByteAt: error?.timing?.firstByteAt ?? null,
              model: resolved.publicId,
              quotaGroup: resolved.quotaGroup || null,
              quotaCooldownMs: policy?.failover?.quota_cooldown_ms ?? null,
              now: failedAt,
            })
            const isVerificationRequired403 =
              failureCode === 'gemini_account_verification_required' ||
              classifiedPolicy?.reason === 'account_verification_required' ||
              String(failure?.upstreamReason || '')
                .trim()
                .toUpperCase() === 'VALIDATION_REQUIRED'
            if (classifiedPolicy?.schedulerErrorClass === 'permanent_ban') {
              const rawBanReason = classifiedPolicy.reason || 'permanent_ban'
              const normalizedReason = isTerminalAccountDeathReason('gemini', rawBanReason)
                ? normalizeDeathReason('gemini', rawBanReason)
                : 'permanent_ban'
              const endDetail =
                String(failure?.message || failure?.upstreamReason || failureCode || normalizedReason)
                  .trim()
                  .slice(0, 300) || null
              const upstreamReason =
                normalizeGoogleUpstreamReason(failure?.upstreamReason || failure?.details?.upstream_reason) ||
                (normalizedReason === 'account_tos_disabled'
                  ? 'TOS_VIOLATION'
                  : normalizedReason === 'account_suspended'
                    ? 'ACCOUNT_SUSPENDED'
                    : null)
              const appealUrl = safeGoogleAppealUrl(
                failure?.appealUrl ||
                  failure?.details?.appeal_url ||
                  failure?.validationUrl ||
                  failure?.details?.validation_url,
              )
              const envMeta = lastEnvironments.find((e) => e?.id === id) || null
              const envEmail = envMeta?.account?.email || envMeta?.email || slotIdentityOf(id)?.email || null
              const envOwner = envOwnerOf(id)
              const envSlotCode = slotCodeOf(id)
              try {
                slotPrefs?.markUnschedulable?.(id, normalizedReason, endDetail || '', {
                  error_code: failureCode || normalizedReason,
                  ...(upstreamReason ? { upstream_reason: upstreamReason } : {}),
                  ...(appealUrl ? { appeal_url: appealUrl } : {}),
                  ...(Number.isSafeInteger(attemptUpstreamStatus) ? { upstream_status: attemptUpstreamStatus } : {}),
                })
              } catch {}
              pushImmediateUnschedulableTelemetry(id, { schedulable: false, reason: normalizedReason })
              try {
                boundLifecycleTracker?.onCredentialEnded?.({
                  slotId: `gemini:${id}`,
                  provider: 'gemini',
                  status: 'banned',
                  reason: normalizedReason,
                  endDetail,
                  actor: 'system',
                })
              } catch {}
              try {
                if (boundDeadSlotReaper?.scheduleGeminiAutoStop) {
                  boundDeadSlotReaper.scheduleGeminiAutoStop({
                    envId: id,
                    reason: normalizedReason,
                    detail: endDetail,
                    authState: envMeta?.auth_state || null,
                    actor: 'system',
                    email: envEmail,
                    ownerUserId: envOwner,
                    slotCode: envSlotCode,
                  })
                } else if (slotPrefs) {
                  const rawRouting = typeof getRoutingConfig === 'function' ? getRoutingConfig() : getRoutingConfig
                  const reapCfg = normalizeDeadSlotReapConfig(rawRouting?.dead_slot_reap)
                  if (reapCfg.enabled && String(envMeta?.auth_state || '').toLowerCase() !== 'disabled') {
                    const prefNow = slotPrefs.get(id)
                    const existingStop = sanitizeAutoStop(prefNow?.auto_stop)
                    const nextStop = applyAutoStopPending(existingStop, {
                      reason: normalizedReason,
                      detail: endDetail,
                      delaySec: reapCfg.delay_sec,
                      unschedulableAt: prefNow?.unschedulable?.at || null,
                      now: failedAt,
                    })
                    const unchanged =
                      nextStop.state !== 'pending' ||
                      (existingStop?.state === 'pending' &&
                        existingStop.detected_at === nextStop.detected_at &&
                        existingStop.due_at === nextStop.due_at)
                    if (!unchanged) {
                      if (typeof slotPrefs.setAutoStop === 'function') slotPrefs.setAutoStop(id, nextStop)
                      else slotPrefs.patch(id, { auto_stop: nextStop })
                      boundLifecycleTracker?.recordEvent?.({
                        slotId: `gemini:${id}`,
                        provider: 'gemini',
                        slotCode: envSlotCode,
                        email: envEmail,
                        ownerUserId: envOwner,
                        eventType: 'auto_close_scheduled',
                        reason: normalizedReason,
                        detail: endDetail,
                        actor: 'system',
                        meta: {
                          detected_at: nextStop.detected_at,
                          due_at: nextStop.due_at,
                          delay_sec: nextStop.delay_sec,
                        },
                        idempotencyKey: `auto_close_scheduled:gemini:${id}:${nextStop.detected_at}:${normalizedReason}`,
                        createdAt: new Date(failedAt).toISOString(),
                      })
                    }
                  }
                }
              } catch {}
            } else if (isVerificationRequired403) {
              const validationUrl = safeGoogleValidationUrl(failure?.validationUrl || failure?.details?.validation_url)
              const verifyDetail =
                String(failure?.message || 'Google 要求完成账号身份验证 (403 VALIDATION_REQUIRED)')
                  .trim()
                  .slice(0, 240) || 'Google 要求完成账号身份验证 (403 VALIDATION_REQUIRED)'
              try {
                slotPrefs?.markUnschedulable?.(id, 'verification_required', verifyDetail, {
                  error_code: 'gemini_account_verification_required',
                  upstream_reason: 'VALIDATION_REQUIRED',
                  upstream_status: Number.isSafeInteger(attemptUpstreamStatus) ? attemptUpstreamStatus : 403,
                  ...(validationUrl ? { validation_url: validationUrl } : {}),
                })
              } catch {}
              pushImmediateUnschedulableTelemetry(id, { schedulable: false, reason: 'verification_required' })
              try {
                boundLifecycleTracker?.onCredentialStateChange?.({
                  slotId: `gemini:${id}`,
                  provider: 'gemini',
                  isHealthy: false,
                  state: 'verification_required',
                })
              } catch {}
            }
            budget.noteHop(accountKey, vmId, 1)
            const repeatQuarantined =
              isUpstreamResourceExhausted(failure, attemptUpstreamStatus) &&
              repeatRateLimitGuard.recordRejection(repeatKey, id, failedAt)

            if (shouldInvalidateGeminiCatalog(failureCode)) {
              invalidateCatalogCache()
            }

            const isTargetedQuota429 =
              !adminPinNodeKey && isTargetedGeminiQuotaPauseFailure(failure, attemptUpstreamStatus)
            const isQuota429Failure =
              !adminPinNodeKey &&
              failure?.contentRejected !== true &&
              (isTargetedQuota429 ||
                classifiedPolicy?.breakSessionStickiness === true ||
                failureCode === 'gemini_quota_exhausted' ||
                attemptUpstreamStatus === 429)

            // A failure after downstream output is terminal (no retry or failover) and leaves the ACP session holding
            // a turn the client never received in full: drop the sticky binding and tool continuation so the next
            // request resets the session. Post-commit `invalid_output` covers thinking-only/abnormal-finish turns,
            // `acp_builtin_tool_denied` after streamed thinking, and local stream failures (#2686).
            if (
              failure?.workerCode === 'partial_output_nonretryable' ||
              (!emittedOutput && failureCode === 'gemini_session_conflict') ||
              (emittedOutput &&
                (failureCode === 'gemini_inference_timeout' || failureCode === 'gemini_inference_invalid_output'))
            ) {
              invalidateConversationBinding(effectiveStickyKey, attemptConversationId, failedAt, {
                pendingReset: true,
              })
              clearToolContinuation(continuationCallIds, attemptConversationId)
            }
            if (
              effectivePreviousResponseId &&
              !error?.localAccountSwitchGuard &&
              (failure?.status === 404 ||
                failureCode === 'conversation_not_found' ||
                failure?.workerCode === 'conversation_not_found' ||
                failure?.workerCode === 'resume_not_found')
            ) {
              const rk = responseIdBindingKey({
                ...responseBindingScope,
                responseId: effectivePreviousResponseId,
              })
              if (rk) responseIdBindings.delete(rk)
            }

            const isGatewayInducedSessionConflict =
              directFallbackMayHaveSubmitted ||
              failure?.workerCode === 'duplicate_request' ||
              String(failure?.upstreamReason || '').toLowerCase() === 'duplicate_request'
            const canSessionConflictRetry =
              !adminPinNodeKey &&
              !emittedOutput &&
              failureCode === 'gemini_session_conflict' &&
              (failure?.retryable !== false || isGatewayInducedSessionConflict) &&
              failure?.workerCode !== 'partial_output_nonretryable' &&
              !sessionConflictRetried &&
              (maxAccountSwitches > 0 || isGatewayInducedSessionConflict) &&
              attempts < maxAttempts &&
              failedAt < budget.deadline
            if (canSessionConflictRetry) {
              sessionConflictRetried = true
              try {
                attemptsRepoRef?.complete?.(requestId, attempts, {
                  upstreamStatus: attemptUpstreamStatus ?? 409,
                  errorScope: 'request',
                  action: 'session_retry',
                  cooldownUntil: null,
                  downstreamCommitted: false,
                  terminalState: 'failed_retryable',
                  usage: error?.usage || null,
                  ttftMs: error?.timing?.ttftMs ?? null,
                  latencyMs: attemptLatencyMs,
                })
              } catch {}
              try {
                boundLifecycleTracker?.recordAttemptError?.({
                  slotId: vmId,
                  provider: 'gemini',
                  statusCode: attemptUpstreamStatus ?? 409,
                })
              } catch {}
              attemptRecords.push({
                attempt_no: attempts,
                account_id: id,
                vm_id: vmId,
                upstream_model: resolved.upstreamModel,
                ...(attemptConversationId ? { conversation_id: attemptConversationId } : {}),
                selection_reason: selectionReason,
                upstream_status: attemptUpstreamStatus ?? 409,
                error_code: failureCode,
                action: 'session_retry',
                latency_ms: attemptLatencyMs,
              })
              lastError = attachAttemptMeta(failure)
              await reacquireForSameAccountRetry()
              continue
            }

            let failureReport = buildGeminiFailureReport(failure, attemptUpstreamStatus, classifiedPolicy, {
              model: resolved.publicId,
              quotaGroup: resolved.quotaGroup || null,
              quotaCooldownMs: policy?.failover?.quota_cooldown_ms ?? null,
            })
            // Long-context timeouts, or timeouts on a live account, are the request's fault: keep the
            // account out of the scheduler's whole-node cooldown ladder and keep the session binding.
            if (
              isRequestScopedGeminiTimeout({
                failureReport,
                failureCode,
                estimatedInputTokens,
                lastNodeSuccessAt: lastAccountSuccessAt.get(id) ?? null,
                now: failedAt,
              })
            ) {
              failureReport = toRequestScopedFailureReport(failureReport)
            }
            const isIndividualQuota429 = isIndividualQuotaReachedFailure(failure)
            const isUpstream429FailoverBlocked =
              !failure?.localError &&
              !isIndividualQuota429 &&
              (attemptUpstreamStatus === 429 || failureCode === 'gemini_quota_exhausted')
            const explicitFailoverAllowed =
              !isUpstream429FailoverBlocked && (failure?.failoverable === true || isIndividualQuota429)
            const explicitFailoverBlocked =
              isUpstream429FailoverBlocked ||
              failure?.failoverable === false ||
              classifiedPolicy?.failoverable === false ||
              isGeminiContextOverflowFailure(failure) ||
              failure?.workerCode === 'acp_builtin_tool_denied' ||
              failure?.workerCode === 'partial_output_nonretryable' ||
              (!explicitFailoverAllowed &&
                (attemptUpstreamStatus === 400 || attemptUpstreamStatus === 413 || attemptUpstreamStatus === 422))
            const continueAllowed =
              !emittedOutput &&
              !explicitFailoverBlocked &&
              !repeatQuarantined &&
              failure?.contentRejected !== true &&
              (explicitFailoverAllowed || shouldContinue(classifiedPolicy) || FAILOVER_ERRORS.has(failureCode)) &&
              (explicitFailoverAllowed || !NON_RETRYABLE_GEMINI_CODES.has(failureCode)) &&
              (!isLocalBridgeDisconnect || localBridgeDisconnects < MAX_LOCAL_BRIDGE_DISCONNECT_ATTEMPTS) &&
              attempts < maxAttempts &&
              failedAt < budget.deadline

            if (failure?.contentRejected !== true && continueAllowed) {
              clearConversationMemory(effectiveStickyKey)
            }

            const isPreCommitNodeTimeout =
              !adminPinNodeKey &&
              !emittedOutput &&
              failureCode === 'gemini_inference_timeout' &&
              failureReport.error_class === 'timeout'

            const currentNodeKey = formatNodeKey('gemini_env', id)
            const canSwitchToOther =
              !adminPinNodeKey &&
              continueAllowed &&
              accountSwitches < maxAccountSwitches &&
              excludedNodeKeys.size + 1 < dispatchAccounts.length

            // Break session stickiness on Google 429, pre-commit node timeouts (#2877), and any actual
            // cross-account failover so stale session/conversation bindings never leak across accounts.
            if (isQuota429Failure || isPreCommitNodeTimeout || canSwitchToOther) {
              await clearSessionStickiness({
                convId: attemptConversationId,
                poolId: activeResolvedPoolId,
                sessionIds: [resolvedSessionId, activeSessionId],
              })
            }
            // Align pre-commit stream timeout recovery with Anthropic `provider_timeout`:
            // CRAGGemini marks `idle_timeout` / `turn_timeout` with `retryable: false`, but
            // before downstream output commits (`!emittedOutput`) a single-account pool or
            // exhausted switch fallback may still take a bounded same-account short retry
            // with a fresh recovery session. `first_byte_timeout` is excluded via
            // `retrySameAccount: false` so a 90s first-byte stall never doubles into 180s.
            const isPreCommitStreamTimeout =
              !emittedOutput &&
              failureCode === 'gemini_inference_timeout' &&
              (failure?.workerCode === 'idle_timeout' ||
                failure?.workerCode === 'turn_timeout' ||
                (classifiedPolicy.reason === 'provider_timeout' && classifiedPolicy.retrySameAccount !== false))

            const canSameAccountTransient =
              !adminPinNodeKey &&
              continueAllowed &&
              (failure?.retryable !== false || isPreCommitStreamTimeout) &&
              !isLocalToolFailure &&
              !isLocalBridgeDisconnect &&
              maxAccountSwitches > 0 &&
              isTransientSameAccountRetryable(classifiedPolicy, failureCode, attemptUpstreamStatus) &&
              budget.allowSameUnit(
                accountKey,
                { ...classifiedPolicy, retrySameAccount: true, decision: undefined },
                attemptLatencyMs,
                effectiveSameAccountMaxHopMs,
              )

            const canLocalResetRetry =
              !adminPinNodeKey &&
              !canSwitchToOther &&
              !emittedOutput &&
              failure?.localSocketReset === true &&
              sessionEphemeral === true &&
              localSocketResetRetries < 1 &&
              attempts < maxAttempts &&
              failedAt < budget.deadline
            if (canLocalResetRetry) localSocketResetRetries += 1

            const willRetryOrFailover = canSwitchToOther || canSameAccountTransient || canLocalResetRetry
            const errorScope = resolveGeminiErrorScope(failureCode, classifiedPolicy, { isLocalToolFailure, failure })
            const action = canSwitchToOther
              ? 'failover'
              : canSameAccountTransient || canLocalResetRetry
                ? 'same_account_retry'
                : 'stop'
            const attemptResult = {
              upstreamStatus: attemptUpstreamStatus,
              errorScope,
              action,
              cooldownUntil: classifiedPolicy.cooldownUntil ?? null,
              downstreamCommitted: emittedOutput,
              terminalState: willRetryOrFailover ? 'failed_retryable' : 'failed',
              usage: error?.usage || null,
              ttftMs: error?.timing?.ttftMs ?? null,
              latencyMs: attemptLatencyMs,
            }
            try {
              attemptsRepoRef?.complete?.(requestId, attempts, attemptResult)
            } catch {}
            if (willRetryOrFailover && classifiedPolicy?.exemptAttemptError !== true && !isIndividualQuota429) {
              try {
                boundLifecycleTracker?.recordAttemptError?.({
                  slotId: vmId,
                  provider: 'gemini',
                  statusCode: attemptUpstreamStatus ?? 0,
                })
              } catch {}
            }
            attemptRecords.push({
              attempt_no: attempts,
              account_id: id,
              vm_id: vmId,
              upstream_model: resolved.upstreamModel,
              ...(attemptConversationId ? { conversation_id: attemptConversationId } : {}),
              selection_reason: selectionReason,
              upstream_status: attemptUpstreamStatus,
              error_code: failureCode || 'gemini_inference_failed',
              action,
              latency_ms: attemptLatencyMs,
            })
            lastError = attachAttemptMeta(failure)

            if (!willRetryOrFailover) {
              if (activeCommitted && activeLeaseId) {
                await (commitPromise || rt.commitLease(activeLeaseId).catch(() => {}))
              }
              if (adminPinNodeKey) {
                await releaseActiveLeaseNow({ outcome: 'aborted' })
              } else {
                await releaseActiveLeaseNow({
                  outcome: failureReport.error_class === 'timeout' ? 'timeout' : 'error',
                  http_status: failureReport.http_status || undefined,
                  error_class: failureReport.error_class,
                  error_signature: failureReport.error_signature,
                  error_message: failureReport.error_message,
                  retry_after_sec: failureReport.retry_after_sec,
                  ...(failureReport.cooldown_scope ? { cooldown_scope: failureReport.cooldown_scope } : {}),
                })
              }
              throw lastError
            }

            if (canSwitchToOther) {
              if (isQuota429Failure || classifiedPolicy?.resetInboundFeatures === true) {
                forceInboundFeatureReset = true
                featureResetNonce = crypto.randomBytes(12).toString('hex')
              }
              workerRequestIdBase = `gem_${crypto.randomBytes(12).toString('hex')}`
              canonicalCache.clear()
              activeContinuationBinding = null
              activeResponseIdBinding = null
              const switchExclude = new Set(excludedNodeKeys)
              switchExclude.add(currentNodeKey)
              await finishActiveTurn()
              const prevLeaseId = activeLeaseId
              activeLeaseId = null
              let switched
              try {
                switched = await rt.switchNode(
                  {
                    release_lease_id: prevLeaseId,
                    failure: failureReport,
                    next_attempt: {
                      ...baseAcquireParams,
                      sessionId: activeSessionId,
                      sessionIdSource: forceInboundFeatureReset ? 'failover_feature_reset' : 'failover_account_switch',
                      machineId: null,
                      parentSessionId: null,
                      attemptNo: attempts + 1,
                      excludeNodes: [...switchExclude],
                    },
                  },
                  { signal },
                )
              } catch (switchErr) {
                // Diagnostic failures must not replace the error already chosen for the client.
                const recordSwitchFailure = (exitError, errorCode = 'scheduler_switch_failed') => {
                  if (signal?.aborted || exitError?.name === 'AbortError' || exitError?.code === 'ABORT_ERR') return
                  const switchStatus = Number.isInteger(exitError?.status) ? exitError.status : null
                  // Use the existing diagnostic allowlist; never persist a raw proxy URL.
                  const errorDetails = sanitizeErrorDetailsForLog({
                    source: 'scheduler_switch',
                    upstream_code: exitError?.code,
                    reason: switchStatus == null ? null : `switch_error_status_${switchStatus}`,
                    root_cause:
                      typeof exitError?.message === 'string'
                        ? exitError.message.replace(/\b[a-z][a-z0-9+.-]*:\/\/\S+/gi, '[REDACTED_URL]')
                        : null,
                  })
                  try {
                    attemptsRepoRef?.complete?.(requestId, attempts, {
                      ...attemptResult,
                      action: 'stop',
                      terminalState: 'failed',
                      errorCode,
                      errorDetails,
                    })
                  } catch {}
                  try {
                    console.error(
                      JSON.stringify({
                        tag: `[gemini ${attemptSlotCode || id}]`,
                        event: 'gemini-scheduler-switch-failed',
                        request_id: requestId,
                        attempt_no: attempts,
                        slot_code: attemptSlotCode || null,
                        node_key: currentNodeKey,
                        account_id: accountKey,
                        switch_error_code: errorDetails?.upstream_code ?? null,
                        switch_error_status: switchStatus,
                      }),
                    )
                  } catch {}
                }
                if (switchErr instanceof SchedulerUnavailableError || switchErr?.code === 'scheduler_unavailable') {
                  recordSwitchFailure(switchErr, 'scheduler_unavailable')
                  throw switchErr
                }
                if (switchErr instanceof SchedulerApiError && switchErr.code === 'gemini_quota_exhausted') {
                  recordSwitchFailure(switchErr, switchErr.code)
                  const localQuotaErr = known(switchErr)
                  localQuotaErr.localError = true
                  throw attachAttemptMeta(localQuotaErr)
                }
                const isTerminalSwitch =
                  switchErr instanceof SchedulerApiError &&
                  (switchErr.status === 422 ||
                    switchErr.status === 403 ||
                    switchErr.code === 'poison_abort' ||
                    switchErr.code === 'pool_forbidden')
                if (isTerminalSwitch) {
                  recordSwitchFailure(switchErr, switchErr.code)
                  throw switchErr
                }
                if (switchErr instanceof SchedulerApiError) {
                  recordSwitchFailure(switchErr)
                  throw lastError
                }
                recordSwitchFailure(switchErr)
                throw switchErr
              }
              excludedNodeKeys.add(currentNodeKey)
              budget.noteSwitch(accountKey, vmId, { spill: classifiedPolicy.reason === 'slot_busy' })
              accountSwitches += 1
              activeLeaseId = switched.lease_id
              activeEnvId = String(switched.selected_node?.node_id || '')
              activeResolvedPoolId = switched.resolved_pool_id || activeResolvedPoolId
              activeExplain = switched.explain || null
              commitPromise = null
              continue
            }

            // Single-account pool or all peers already tried: bounded same-account short retry
            // keeping the held Rust lease & SessionGate intact.
            budget.noteSameUnit(accountKey)
            if (failureCode === 'gemini_inference_invalid_output' || failureCode === 'gemini_inference_timeout') {
              invalidateConversationBinding(effectiveStickyKey, attemptConversationId, failedAt, {
                pendingReset: true,
              })
            }
            const waitMs = Math.max(0, Math.min(effectiveSameAccountDelayMs, budget.deadline - now()))
            if (waitMs > 0) {
              try {
                await sleep(waitMs, undefined, { signal })
              } catch (sleepErr) {
                await releaseActiveLeaseNow({ outcome: 'aborted' })
                throw attachAttemptMeta(sleepErr)
              }
            }
            await reacquireForSameAccountRetry()
            continue
          } finally {
            await finishActiveTurn()
            const remaining = (activeRequests.get(id) || 1) - 1
            if (remaining > 0) activeRequests.set(id, remaining)
            else activeRequests.delete(id)
          }
        }

        if (!lastError) {
          const overloaded = fail(429, 'gemini_pool_overloaded', '号池负载过高，请稍后再试')
          overloaded.retryAfter = 5
          overloaded.localError = true
          throw attachAttemptMeta(overloaded)
        }
        throw attachAttemptMeta(lastError)
      } finally {
        if (activeLeaseId) {
          if (activeCommitted) {
            await (commitPromise || rt.commitLease(activeLeaseId).catch(() => {}))
          }
          await releaseActiveLeaseNow({
            outcome: signal?.aborted ? 'aborted' : activeCommitted ? 'ok' : 'error',
          })
        }
        if (apiKeyRecord) {
          try {
            apiKeyStore?.release?.(apiKeyRecord)
          } catch {}
        }
      }
    },

    async complete({
      model,
      text,
      requestedEffort = null,
      thinkingDisabled = null,
      requestId,
      startedAt = null,
      stickyKey = null,
      inboundIdentity = null,
      signal,
      apiKeyRecord,
      apiKeyKind = null,
      poolAccess = null,
      originPoolId = null,
      jevDowngradePoolId = null,
      noQueue = false,
      pinNodeKey = null,
      isAdminDiagnostic = false,
      strictPin = false,
      allowUnprefixedNonGemini = null,
      ownerScope = PLATFORM_SCOPE,
      allowedEnvIds = null,
      catalogSnapshot = null,
      schedulerRuntime: callSchedulerRuntime = null,
      requestLog: callRequestLog = null,
      onSchedulerSession = null,
    }) {
      const result = await this.stream({
        model,
        requestedEffort,
        thinkingDisabled,
        geminiBody: { contents: [{ role: 'user', parts: [{ text }] }] },
        requiredCapabilities: [],
        plainText: text,
        ...(requestId ? { requestId } : {}),
        startedAt,
        stickyKey,
        inboundIdentity,
        signal,
        apiKeyRecord,
        apiKeyKind,
        poolAccess,
        originPoolId,
        jevDowngradePoolId,
        noQueue,
        pinNodeKey,
        isAdminDiagnostic,
        strictPin,
        allowUnprefixedNonGemini,
        ownerScope,
        allowedEnvIds,
        catalogSnapshot,
        schedulerRuntime: callSchedulerRuntime,
        requestLog: callRequestLog,
        onSchedulerSession,
      })
      return {
        text: result.text,
        usage: result.usage,
        account_id: result.account_id,
        auth_method: result.auth_method,
        model: result.model,
        dispatched_model: result.dispatched_model ?? null,
        resolved_effort: result.resolved_effort ?? null,
        response_model: result.response_model ?? null,
        upstream_model: result.upstream_model,
        stopReason: result.stopReason,
        searches: result.searches,
        attempt_count: result.attempt_count,
        attempts: result.attempts,
        upstream_status: result.upstream_status,
        timing: result.timing,
        ...(result.conversation_id ? { conversation_id: result.conversation_id } : {}),
      }
    },

    async images({
      kind = 'generations',
      body,
      model = DEFAULT_GEMINI_IMAGE_MODEL,
      requestId = `gem_img_${crypto.randomBytes(12).toString('hex')}`,
      ownerScope = PLATFORM_SCOPE,
      allowedEnvIds = null,
      apiKeyKind = null,
      apiKeyRecord = null,
      poolAccess = null,
      originPoolId = null,
      catalogSnapshot = null,
      schedulerRuntime: callSchedulerRuntime = null,
      inboundIdentity = null,
      signal = null,
      materializeRemoteImages = null,
    }) {
      const rt = resolveSchedulerRuntime(callSchedulerRuntime)
      if (!rt) {
        throw new SchedulerUnavailableError('Rust scheduler runtime is unavailable for Gemini images', {
          reason: 'runtime_missing',
        })
      }
      const gate = apiKeyRecord
        ? typeof apiKeyStore?.acquireAsync === 'function'
          ? await apiKeyStore.acquireAsync(apiKeyRecord)
          : apiKeyStore?.acquire?.(apiKeyRecord)
        : null
      if (gate && !gate.ok) {
        const err = fail(gate.status || 429, gate.code, gate.message)
        const details = apiKeyGateDetails(gate)
        if (details) err.details = details
        if (gate.retry_after != null) err.retryAfter = gate.retry_after
        throw err
      }
      let activeLeaseId = null
      let attempts = 0
      let lastAccountId = null
      let lastUpstreamModel = null
      let lastUpstreamStatus = null
      const releaseLeaseSafe = async (payload) => {
        const lid = activeLeaseId
        activeLeaseId = null
        if (!lid) return
        try {
          await rt.releaseLease(lid, payload)
        } catch {}
      }
      const attachMeta = (err) => {
        if (!err || typeof err !== 'object') return err
        if (err.attemptCount == null) err.attemptCount = attempts
        if (err.accountId == null && lastAccountId) err.accountId = lastAccountId
        if (err.upstreamModel == null && lastUpstreamModel) err.upstreamModel = lastUpstreamModel
        if (err.upstreamStatus == null && lastUpstreamStatus != null) err.upstreamStatus = lastUpstreamStatus
        return err
      }
      try {
        signal?.throwIfAborted()
        if (!body || typeof body !== 'object' || Array.isArray(body)) {
          throw fail(400, 'gemini_invalid_request', 'Images request body must be a JSON object.')
        }
        const effectiveModel = String(model || body.model || DEFAULT_GEMINI_IMAGE_MODEL).trim()
        const activeModelPolicy = getGeminiModelPolicy()
        const policyAliasMap = getGeminiPolicyAliasMap(activeModelPolicy)
        const canonicalImageModel = canonicalizeGeminiImageModel(effectiveModel, { aliasMap: policyAliasMap })
        const dedicatedImageModel = isGeminiDedicatedImageModel(canonicalImageModel)
        const policyAllowsImageModel =
          isGeminiModelEnabled(activeModelPolicy, effectiveModel) ||
          (dedicatedImageModel &&
            (isGeminiModelEnabled(activeModelPolicy, DEFAULT_GEMINI_IMAGE_MODEL) ||
              isGeminiModelEnabled(activeModelPolicy, 'gemini-3.1-flash-image')))
        if (isBlockedUpstreamGeminiModel(effectiveModel) || !policyAllowsImageModel) {
          throw fail(404, 'gemini_model_unavailable', `Gemini model '${effectiveModel}' is disabled by model policy.`)
        }
        const normalizedImageReq = normalizeGeminiImageOutboundBody(body, effectiveModel, { aliasMap: policyAliasMap })
        if (!normalizedImageReq.ok) {
          throw fail(400, 'invalid_image_request', normalizedImageReq.message)
        }
        const rootRouting = typeof getRoutingConfig === 'function' ? getRoutingConfig() : null
        const allowRemote = resolveMaterializeRemoteImages(rootRouting)
        let outboundBody = normalizedImageReq.body
        if (kind === 'edits') {
          if (allowRemote) {
            const matFn =
              typeof materializeRemoteImages === 'function'
                ? materializeRemoteImages
                : materializeGeminiInboundRemoteImages
            const mat = await matFn('openai-images', outboundBody, { signal })
            if (mat?.changed && mat.body) outboundBody = mat.body
          } else {
            const checkNoExternal = (entry) => {
              if (typeof entry === 'string') {
                const t = entry.trim()
                if (/^data:/i.test(t)) return normalizeInlineImageDataUrl(entry)
                if (/^[a-z][a-z0-9+.-]*:/i.test(t)) {
                  const err = fail(
                    400,
                    'gemini_invalid_request',
                    'External image URLs are disabled by gateway policy (compatibility.materialize_remote_images=false).',
                  )
                  err.details = { reason: 'unsupported_media_type' }
                  throw err
                }
                return entry
              }
              if (entry && typeof entry === 'object' && !Array.isArray(entry)) {
                if (typeof entry.image_url === 'string') {
                  const next = checkNoExternal(entry.image_url)
                  return next !== entry.image_url ? { ...entry, image_url: next } : entry
                }
                if (typeof entry.url === 'string') {
                  const next = checkNoExternal(entry.url)
                  return next !== entry.url ? { ...entry, url: next } : entry
                }
              }
              return entry
            }
            const nextBody = { ...outboundBody }
            if (nextBody.image !== undefined) {
              nextBody.image = Array.isArray(nextBody.image)
                ? nextBody.image.map(checkNoExternal)
                : checkNoExternal(nextBody.image)
            }
            if (Array.isArray(nextBody.images)) {
              nextBody.images = nextBody.images.map(checkNoExternal)
            }
            if (nextBody.mask !== undefined) {
              nextBody.mask = checkNoExternal(nextBody.mask)
            }
            outboundBody = nextBody
          }
        }
        const isManagedPool = Boolean(poolAccess && poolAccess.legacy === false)
        const effectiveAllowedEnvIds = isManagedPool ? null : allowedEnvIds
        const catalog =
          catalogSnapshot && Array.isArray(catalogSnapshot.accounts) && !isManagedPool
            ? catalogSnapshot
            : await this.catalog({ ownerScope, allowedEnvIds: effectiveAllowedEnvIds })
        const dispatchAccounts = []
        for (const account of catalog?.accounts || []) {
          if (!account?.id || account.auth_method === 'api_key') continue
          if (!geminiEnvMatchesOwnerScope(envOwnerOf(account.id), ownerScope)) continue
          if (Array.isArray(effectiveAllowedEnvIds) && !effectiveAllowedEnvIds.includes(account.id)) continue
          const enabledModels = (account.models || []).filter((mid) => isGeminiModelEnabled(activeModelPolicy, mid))
          let resolved = resolveUpstreamModel(effectiveModel, enabledModels, {
            allowUnprefixedNonGemini: true,
            catalogIndex: account.catalogIndex,
            aliasMap: policyAliasMap,
          })
          if (!resolved && dedicatedImageModel && enabledModels.length > 0) {
            const baseImgResolved =
              resolveUpstreamModel(DEFAULT_GEMINI_IMAGE_MODEL, enabledModels, {
                allowUnprefixedNonGemini: true,
                catalogIndex: account.catalogIndex,
                aliasMap: policyAliasMap,
              }) ||
              resolveUpstreamModel('gemini-3.1-flash-image', enabledModels, {
                allowUnprefixedNonGemini: true,
                catalogIndex: account.catalogIndex,
                aliasMap: policyAliasMap,
              })
            if (baseImgResolved) {
              resolved = {
                ...baseImgResolved,
                publicId: canonicalImageModel,
                upstreamModel: canonicalImageModel,
              }
            }
          }
          if (!resolved) continue
          dispatchAccounts.push({ account, resolved })
        }
        if (!dispatchAccounts.length) {
          throw fail(
            404,
            'gemini_model_unavailable',
            `No authorized Antigravity Gemini environment currently serves image model '${effectiveModel}'.`,
          )
        }
        const imgDirectClient =
          effectiveDirectClient || (typeof callHost === 'function' ? createDirectCragClient({ callHost, now }) : null)
        if (!imgDirectClient || typeof imgDirectClient.submitDirectImages !== 'function') {
          throw fail(503, 'gemini_host_unavailable', 'Direct CRAGGemini images transport is unavailable.')
        }
        await ensureEnvironmentsSynced(rt, dispatchAccounts)
        const policy = currentPolicy()
        const maxSwitches = Math.max(
          0,
          Math.min(policy.failover?.max_account_switches ?? 3, dispatchAccounts.length - 1),
        )
        const maxTries = maxSwitches + 1
        const timeoutMs = Math.max(STREAM_TURN_MS, (policy.pool?.timeout_ms || 300_000) + 15_000)
        const itemByEnvId = new Map(dispatchAccounts.map((item) => [item.account.id, item]))
        const allowedNodeKeys = dispatchAccounts.map(({ account }) => formatNodeKey('gemini_env', account.id))
        const resolvedOriginPoolId =
          originPoolId || poolAccess?.originPool?.id || poolAccess?.effectivePool?.id || VIRTUAL_POOL_IDS.gemini
        const resolvedDispatchModel = resolveGeminiModelAlias(effectiveModel, { aliasMap: policyAliasMap })
        const excludedNodeKeys = new Set()
        let lastError = null

        while (attempts < maxTries) {
          signal?.throwIfAborted()
          attempts += 1
          let acquired
          try {
            acquired = await rt.acquireNode(
              {
                requestId: crypto.randomUUID(),
                originPoolId: resolvedOriginPoolId,
                apiKeyRecord: apiKeyRecord || null,
                apiKeyKind: apiKeyKind || null,
                poolAccess: poolAccess || null,
                ownerScope,
                allowedNodeKeys,
                nodeTypes: ['gemini_env'],
                model: resolvedDispatchModel,
                quotaGroup: quotaGroupForModel(resolvedDispatchModel),
                modelFamily: inferModelFamily(effectiveModel, 'google'),
                modelGroup: quotaGroupForModel(resolvedDispatchModel),
                protocol: 'openai.images',
                machineId: inboundIdentity?.machineId || null,
                sessionId: `img_${crypto.randomBytes(12).toString('hex')}`,
                isEphemeralProbe: true,
                attemptNo: attempts,
                excludeNodes: [...excludedNodeKeys],
              },
              { signal },
            )
          } catch (acqErr) {
            if (acqErr instanceof SchedulerApiError && acqErr.code === 'pool_exhausted') {
              const overloaded = fail(429, 'gemini_pool_overloaded', '号池负载过高，请稍后再试')
              overloaded.retryAfter = acqErr.retryAfterSec || 5
              throw attachMeta(overloaded)
            }
            throw attachMeta(acqErr)
          }
          activeLeaseId = acquired.lease_id
          const id = String(acquired.selected_node?.node_id || '')
          const item = itemByEnvId.get(id)
          // Error reports belong to this lease even if target resolution fails before dispatch.
          lastAccountId = id || null
          lastUpstreamModel = item?.resolved.upstreamModel || null
          lastUpstreamStatus = null
          if (!item) {
            await releaseLeaseSafe({ outcome: 'error', error_class: 'unknown' })
            throw attachMeta(fail(503, 'gemini_upstream_unavailable', `Selected Gemini environment '${id}' not found.`))
          }
          const { account, resolved } = item
          activeRequests.set(id, (activeRequests.get(id) || 0) + 1)
          try {
            const envOwner = envOwnerOf(id)
            let proxyId = account.proxy_id
            if (typeof proxyId !== 'string' || !ID.test(proxyId)) {
              const listed = await callHost('get', { id })
              proxyId = listed?.proxy_id
            }
            if (typeof proxyId !== 'string' || !ID.test(proxyId)) {
              throw fail(502, 'gemini_host_protocol_error', 'Gemini environment has no valid proxy binding.')
            }
            const proxyUrl = resolveProxy ? resolveProxy(proxyId, envOwner) : undefined
            const egressOptions = resolveProxyEgressOptions ? resolveProxyEgressOptions(proxyId, envOwner) : null
            const boundRequestIp =
              (typeof resolveProxyIp === 'function' ? resolveProxyIp(proxyId, envOwner) : null) ||
              account?.computer_profile?.egress?.request_ip_address ||
              account?.computer_profile?.egress?.bound_ip ||
              null
            const proxySha256 = proxyUrl ? crypto.createHash('sha256').update(proxyUrl).digest('hex') : undefined
            const directTarget = await imgDirectClient.resolveTarget({
              id,
              proxyId,
              proxyUrl,
              proxySha256,
              ...(egressOptions ? { egressOptions } : {}),
              ...(boundRequestIp ? { requestIp: boundRequestIp } : {}),
              model: resolved.upstreamModel,
            })
            if (!directTarget) {
              const err = fail(503, 'gemini_host_unavailable', 'Unable to resolve direct CRAGGemini target for images.')
              err.failoverable = true
              throw err
            }
            const attemptRequestId = buildAttemptRequestId(
              `gem_img_${crypto.randomBytes(10).toString('hex')}`,
              attempts,
            )
            const { account_id: _dropAcc, env_id: _dropEnv, ...forwardBody } = outboundBody
            const outcome = await imgDirectClient.submitDirectImages({
              target: directTarget,
              kind,
              bodyObj: { ...forwardBody, model: resolved.upstreamModel },
              requestId: attemptRequestId,
              timeoutMs,
              signal,
            })
            if (outcome.ok) {
              const hasImageData =
                Array.isArray(outcome.body?.data) &&
                outcome.body.data.some(
                  (row) =>
                    row &&
                    typeof row === 'object' &&
                    ((typeof row.b64_json === 'string' && row.b64_json.trim().length > 0) ||
                      (typeof row.url === 'string' && row.url.trim().length > 0)),
                )
              if (!hasImageData) {
                const emptyErr = fail(
                  502,
                  'gemini_inference_invalid_output',
                  'Gemini image upstream returned empty data.',
                )
                emptyErr.failoverable = true
                lastUpstreamStatus = 502
                throw emptyErr
              }
              lastUpstreamStatus = outcome.status || 200
              await releaseLeaseSafe({ outcome: 'ok' })
              recordAccountUsage(apiKeyRecord, resolved.upstreamModel || effectiveModel, outcome.body?.usage || {}, {
                via: 'gemini-images',
              })
              return {
                ok: true,
                status: outcome.status || 200,
                body: outcome.body,
                account_id: id,
                model: effectiveModel,
                upstream_model: resolved.upstreamModel,
                attempt_count: attempts,
                upstream_status: outcome.status || 200,
                usage: outcome.body?.usage || null,
                request_id: requestId,
              }
            }
            const err = outcome.error || fail(502, 'gemini_inference_failed', 'Gemini image request failed.')
            lastUpstreamStatus = outcome.status ?? err.upstreamStatus ?? err.status ?? 502
            throw err
          } catch (err) {
            lastError = err
            const aborted = Boolean(signal?.aborted || err?.name === 'AbortError' || err?.code === 'ABORT_ERR')
            let attemptStatus = null
            let classifiedPolicy = null
            if (aborted) {
              await releaseLeaseSafe({ outcome: 'aborted' })
            } else {
              attemptStatus = Number.isInteger(err?.upstreamStatus)
                ? err.upstreamStatus
                : Number.isInteger(lastUpstreamStatus)
                  ? lastUpstreamStatus
                  : Number.isInteger(err?.status)
                    ? err.status
                    : null
              classifiedPolicy = classifyGeminiFailure(err, {
                attemptUpstreamStatus: attemptStatus,
                committed: false,
                model: resolved.publicId,
                quotaGroup: resolved.quotaGroup || null,
                quotaCooldownMs: policy?.failover?.quota_cooldown_ms ?? null,
                now: now(),
              })
              const failureReport = buildGeminiFailureReport(err, attemptStatus, classifiedPolicy, {
                model: resolved.publicId,
                quotaGroup: resolved.quotaGroup || null,
                quotaCooldownMs: policy?.failover?.quota_cooldown_ms ?? null,
              })
              await releaseLeaseSafe({
                outcome: failureReport.error_class === 'timeout' ? 'timeout' : 'error',
                http_status: failureReport.http_status || undefined,
                error_class: failureReport.error_class,
                error_signature: failureReport.error_signature,
                error_message: failureReport.error_message,
                retry_after_sec: failureReport.retry_after_sec,
                ...(failureReport.cooldown_scope ? { cooldown_scope: failureReport.cooldown_scope } : {}),
              })
            }
            const failureCode = String(err?.code || 'gemini_inference_failed')
            const isIndividualQuota429 = isIndividualQuotaReachedFailure(err)
            const isUpstream429FailoverBlocked =
              !err?.localError &&
              !isIndividualQuota429 &&
              (attemptStatus === 429 || failureCode === 'gemini_quota_exhausted')
            const explicitFailoverAllowed =
              !isUpstream429FailoverBlocked && (err?.failoverable === true || isIndividualQuota429)
            const explicitFailoverBlocked =
              isUpstream429FailoverBlocked ||
              err?.failoverable === false ||
              classifiedPolicy?.failoverable === false ||
              isGeminiContextOverflowFailure(err) ||
              err?.workerCode === 'acp_builtin_tool_denied' ||
              err?.workerCode === 'partial_output_nonretryable' ||
              (!explicitFailoverAllowed && (attemptStatus === 400 || attemptStatus === 413 || attemptStatus === 422))
            const canFailover =
              !aborted &&
              !explicitFailoverBlocked &&
              err?.contentRejected !== true &&
              (explicitFailoverAllowed || shouldContinue(classifiedPolicy) || FAILOVER_ERRORS.has(failureCode)) &&
              (explicitFailoverAllowed || !NON_RETRYABLE_GEMINI_CODES.has(failureCode))
            if (canFailover && attempts < maxTries) {
              excludedNodeKeys.add(formatNodeKey('gemini_env', id))
              continue
            }
            throw attachMeta(err)
          } finally {
            const remaining = (activeRequests.get(id) || 1) - 1
            if (remaining > 0) activeRequests.set(id, remaining)
            else activeRequests.delete(id)
          }
        }
        throw attachMeta(
          lastError || fail(503, 'gemini_upstream_unavailable', 'Gemini image request exhausted retries.'),
        )
      } finally {
        await releaseLeaseSafe({ outcome: signal?.aborted ? 'aborted' : 'error' })
        if (apiKeyRecord) {
          try {
            apiKeyStore?.release?.(apiKeyRecord)
          } catch {}
        }
      }
    },
  }
}
