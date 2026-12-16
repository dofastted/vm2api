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
import { isAntigravityRoutedModel, resolveGeminiModelAlias } from './model-catalog.mjs'
import { normalizeGeminiRouting } from './routing-config.mjs'
export const DEFAULT_GEMINI_IMAGE_MODEL = 'gemini-nano-banana-3'

export const AGY_IMAGE_ASPECT_RATIOS = Object.freeze(['1:1', '2:3', '3:2', '3:4', '4:3', '9:16', '16:9'])
const AGY_IMAGE_ASPECT_RATIO_PAIRS = Object.freeze([
  ['1:1', 1],
  ['2:3', 2 / 3],
  ['3:2', 3 / 2],
  ['3:4', 3 / 4],
  ['4:3', 4 / 3],
  ['9:16', 9 / 16],
  ['16:9', 16 / 9],
])
export const MAX_GEMINI_IMAGE_REFERENCES = 3
export const MAX_GEMINI_IMAGE_N = 4

export function isGeminiRoutedImageModel(model, { aliasMap = null } = {}) {
  if (typeof model !== 'string') return false
  const stripped = model.trim().split('/').filter(Boolean).pop() || ''
  if (!stripped) return false
  const lower = stripped.toLowerCase()
  if (lower.startsWith('imagen-') || lower.startsWith('nano-banana-') || lower.startsWith('gemini-nano-banana-'))
    return true
  return isAntigravityRoutedModel(stripped, { aliasMap })
}

export function isGeminiDedicatedImageModel(model) {
  if (typeof model !== 'string') return false
  const bare = (model.trim().split('/').filter(Boolean).pop() || '').toLowerCase()
  return (
    bare === 'gemini-nano-banana-3' ||
    bare.startsWith('gemini-nano-banana-') ||
    bare === 'gemini-3.1-flash-image' ||
    bare === 'gemini-3.1-flash-lite-image' ||
    bare === 'gemini-2.5-flash-image' ||
    bare === 'gemini-3-pro-image' ||
    bare === 'nano-banana-3' ||
    bare === 'nano-banana-2' ||
    bare.startsWith('nano-banana-') ||
    bare.startsWith('imagen-')
  )
}

export function canonicalizeGeminiImageModel(rawModel, { aliasMap = null } = {}) {
  const trimmed = String(rawModel || '').trim()
  if (!trimmed) return DEFAULT_GEMINI_IMAGE_MODEL
  const bare = trimmed.split('/').filter(Boolean).pop() || trimmed
  const lower = bare.toLowerCase()
  if (lower === 'nano-banana-3') return DEFAULT_GEMINI_IMAGE_MODEL
  if (lower === 'nano-banana-2') return 'gemini-3.1-flash-image'
  return resolveGeminiModelAlias(bare, { aliasMap }) || DEFAULT_GEMINI_IMAGE_MODEL
}

export function mapImageSizeOrRatioToAgyAspectRatio(raw) {
  if (typeof raw !== 'string') return null
  const trimmed = raw.trim()
  if (!trimmed || trimmed.toLowerCase() === 'auto') return null
  const match = /^([0-9]+(?:\.[0-9]+)?)\s*[:xX×]\s*([0-9]+(?:\.[0-9]+)?)$/.exec(trimmed)
  if (!match) return null
  const w = Number(match[1])
  const h = Number(match[2])
  if (!Number.isFinite(w) || !Number.isFinite(h) || w <= 0 || h <= 0) return null
  const target = Math.log(w / h)
  let best = AGY_IMAGE_ASPECT_RATIO_PAIRS[0][0]
  let bestDist = Infinity
  for (const [label, ratio] of AGY_IMAGE_ASPECT_RATIO_PAIRS) {
    const dist = Math.abs(Math.log(ratio) - target)
    if (dist < bestDist) {
      best = label
      bestDist = dist
    }
  }
  return best
}

function normalizeImageRefEntry(entry) {
  if (typeof entry === 'string') {
    const trimmed = entry.trim()
    return trimmed ? { image_url: trimmed } : null
  }
  if (entry && typeof entry === 'object' && !Array.isArray(entry)) {
    const rawUrl =
      typeof entry.image_url === 'string'
        ? entry.image_url.trim()
        : typeof entry.url === 'string'
          ? entry.url.trim()
          : ''
    if (rawUrl) {
      const { url: _dropUrl, ...rest } = entry
      return { ...rest, image_url: rawUrl }
    }
    if (
      entry.source &&
      typeof entry.source === 'object' &&
      typeof entry.source.data === 'string' &&
      entry.source.data.trim()
    ) {
      return { ...entry }
    }
  }
  return null
}

export function normalizeGeminiImageOutboundBody(body, effectiveModel, { aliasMap = null } = {}) {
  if (!body || typeof body !== 'object' || Array.isArray(body)) {
    return { ok: false, message: 'Images request body must be a JSON object.' }
  }
  const out = { ...body }
  out.model = canonicalizeGeminiImageModel(effectiveModel || out.model, { aliasMap })

  const explicitRatio =
    typeof out.aspect_ratio === 'string' && out.aspect_ratio.trim()
      ? out.aspect_ratio
      : typeof out.aspectRatio === 'string' && out.aspectRatio.trim()
        ? out.aspectRatio
        : null
  delete out.aspectRatio
  if (explicitRatio) {
    const mapped = mapImageSizeOrRatioToAgyAspectRatio(explicitRatio)
    if (mapped) out.aspect_ratio = mapped
  } else if (typeof out.size === 'string' && out.size.trim()) {
    const mapped = mapImageSizeOrRatioToAgyAspectRatio(out.size)
    if (mapped) out.aspect_ratio = mapped
  }

  if (out.n !== undefined && out.n !== null) {
    if (typeof out.n !== 'number' || !Number.isInteger(out.n) || out.n < 1) {
      return { ok: false, message: "Image parameter 'n' must be an integer >= 1" }
    }
    out.n = Math.min(out.n, MAX_GEMINI_IMAGE_N)
  }

  if ('images' in out || 'image' in out || 'reference_images' in out) {
    const refs = []
    for (const key of ['images', 'image', 'reference_images']) {
      if (!(key in out)) continue
      const val = out[key]
      delete out[key]
      if (Array.isArray(val)) {
        for (const item of val) {
          const norm = normalizeImageRefEntry(item)
          if (norm) refs.push(norm)
        }
      } else {
        const norm = normalizeImageRefEntry(val)
        if (norm) refs.push(norm)
      }
    }
    const maskCount = out.mask !== undefined && normalizeImageRefEntry(out.mask) ? 1 : 0
    if (refs.length + maskCount > MAX_GEMINI_IMAGE_REFERENCES) {
      return {
        ok: false,
        message: `Gemini image generation supports at most ${MAX_GEMINI_IMAGE_REFERENCES} reference images`,
      }
    }
    if (refs.length > 0) out.images = refs
  }

  return { ok: true, body: out }
}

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
  const resolvedModel = canonicalizeGeminiImageModel(effectiveModel, { aliasMap })
  const normalized = normalizeGeminiImageOutboundBody(body, effectiveModel, { aliasMap })
  if (!normalized.ok) {
    return reject(400, 'invalid_image_request', normalized.message)
  }
  const normalizedBody = normalized.body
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
      body: normalizedBody,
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
