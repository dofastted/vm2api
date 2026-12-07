/**
 * OpenAI-compatible `POST /v1/images/{generations,edits}` handler for the Gemini / Antigravity channel.
 *
 * Delegates scheduling, remote image materialization, and UDS dispatch to
 * `geminiScheduler.images()` (which posts JSON to CRAGGemini
 * `POST /internal/v1/accounts/:id/images/{generations,edits}`).
 */

import { getGeminiPolicyAliasMap } from '../protocol/gemini-model-policy.mjs'
import { deriveCredentialKey } from '../stats/credential-lifecycle-tracker.mjs'
import { canonicalSlotId } from '../vm/slot-code.mjs'
import { resolveGeminiModelAlias } from './model-catalog.mjs'
import { normalizeGeminiRouting } from './routing-config.mjs'
export const DEFAULT_GEMINI_IMAGE_MODEL = 'gemini-3.1-flash-image'

function errorTypeForStatus(status) {
  if (status === 401) return 'authentication_error'
  if (status === 403) return 'permission_error'
  if (status === 429) return 'rate_limit_error'
  if (status >= 400 && status < 500) return 'invalid_request_error'
  return 'server_error'
}

export async function handleGeminiImages({
  req,
  res,
  kind = 'generations',
  body,
  logBag,
  stats,
  json,
  routing = {},
  geminiScheduler = null,
  ownerScope = null,
  allowedEnvIds = null,
  poolAccess = null,
  originPoolId = null,
  schedulerRuntime = null,
  inboundIdentity = null,
  slotRegistry = null,
  lifecycleTracker = null,
  materializeRemoteImages = null,
}) {
  logBag.via = 'gemini-images'
  const reject = (status, code, message, details = null) => {
    stats.errors++
    logBag.error_code = code
    logBag.error_message = message
    if (details) logBag.error_details = details
    logBag.final_state = 'rejected'
    return json(res, status, {
      error: {
        type: errorTypeForStatus(status),
        code,
        message,
        ...(details ? { details } : {}),
      },
    })
  }

  const geminiRouting = normalizeGeminiRouting(routing?.gemini)
  if (!geminiRouting.enabled) {
    return reject(400, 'gemini_disabled', 'Gemini routing is disabled.')
  }
  if (!body || typeof body !== 'object' || Array.isArray(body)) {
    return reject(400, 'gemini_invalid_request', 'Images request body must be a JSON object.')
  }
  if (!geminiScheduler || typeof geminiScheduler.images !== 'function') {
    return reject(503, 'gemini_host_unavailable', 'Gemini image scheduling is unavailable.')
  }

  const rawModel = typeof body.model === 'string' ? body.model.trim() : ''
  const effectiveModel = rawModel || DEFAULT_GEMINI_IMAGE_MODEL
  const aliasMap = getGeminiPolicyAliasMap()
  const resolvedModel = resolveGeminiModelAlias(effectiveModel, { aliasMap })
  logBag.requested_model = effectiveModel
  logBag.model = effectiveModel
  logBag.image_model = resolvedModel

  const applyAccountLogMeta = (accountId) => {
    if (!accountId) return
    const slotId = canonicalSlotId(accountId, 'gemini')
    const activeLc = lifecycleTracker?.getSlotLifecycleSummary?.(slotId) || null
    const slotIdent =
      slotRegistry?.resolveSlotIdentity?.(slotId) || slotRegistry?.resolveSlotIdentity?.(accountId) || null
    logBag.account_id = accountId
    logBag.final_account_id = accountId
    logBag.vm_id = slotId
    logBag.auth_method = 'oauth'
    logBag.provider = 'gemini'
    logBag.usage_account_id =
      activeLc?.credential_key ||
      deriveCredentialKey({
        provider: 'gemini',
        email: slotIdent?.email || null,
        authMethod: 'oauth',
      }) ||
      `gemini:slot:${accountId}`
    const slotCode = slotIdent?.slot_code || activeLc?.slot_code || null
    if (slotCode) logBag.slot_code = slotCode
  }
  const ac = new AbortController()
  const onClose = () => {
    if (!res?.writableEnded) ac.abort()
  }
  if (typeof res?.once === 'function') res.once('close', onClose)

  if (stats) {
    stats.requests = (stats.requests || 0) + 1
    if (stats.by_route && typeof stats.by_route === 'object') {
      stats.by_route['openai.images'] = (stats.by_route['openai.images'] || 0) + 1
    }
  }

  try {
    const result = await geminiScheduler.images({
      kind: kind === 'edits' ? 'edits' : 'generations',
      body,
      model: effectiveModel,
      requestId: res?._kinRequestId || undefined,
      ownerScope,
      allowedEnvIds,
      apiKeyKind: req?.apiKeyKind || null,
      apiKeyRecord: req?.apiKeyRecord || null,
      poolAccess,
      originPoolId,
      schedulerRuntime,
      inboundIdentity,
      signal: ac.signal,
      ...(typeof materializeRemoteImages === 'function' ? { materializeRemoteImages } : {}),
    })
    if (result.account_id) applyAccountLogMeta(result.account_id)
    else logBag.account_id = null
    logBag.upstream_model = result.upstream_model || resolvedModel
    logBag.upstream_status = result.upstream_status ?? 200
    logBag.attempt_count = result.attempt_count ?? 1
    logBag.stop_reason = 'end_turn'
    logBag.final_state = 'verified'
    if (result.usage && typeof result.usage === 'object') {
      logBag.usage = result.usage
    }
    return json(res, result.status || 200, result.body)
  } catch (err) {
    stats.errors++
    const status =
      Number.isInteger(err?.status) && err.status >= 400
        ? err.status
        : err?.code === 'scheduler_unavailable'
          ? 503
          : 502
    const code = typeof err?.code === 'string' && err.code ? err.code : 'gemini_inference_failed'
    const message = String(err?.message || 'Gemini image request failed.')
    if (err?.accountId) applyAccountLogMeta(err.accountId)
    if (err?.upstreamModel) logBag.upstream_model = err.upstreamModel
    if (err?.upstreamStatus != null) logBag.upstream_status = err.upstreamStatus
    if (err?.attemptCount != null) logBag.attempt_count = err.attemptCount
    logBag.error_code = code
    logBag.error_message = message
    if (err?.details && typeof err.details === 'object') logBag.error_details = err.details
    logBag.final_state = 'failed'
    if (Number.isFinite(err?.retryAfter) && err.retryAfter > 0 && typeof res?.setHeader === 'function') {
      res.setHeader('Retry-After', String(Math.ceil(err.retryAfter)))
    }
    return json(res, status, {
      error: {
        type: errorTypeForStatus(status),
        code,
        message,
        ...(err?.details && typeof err.details === 'object' ? { details: err.details } : {}),
      },
    })
  } finally {
    if (typeof res?.off === 'function') res.off('close', onClose)
    else if (typeof res?.removeListener === 'function') res.removeListener('close', onClose)
  }
}
