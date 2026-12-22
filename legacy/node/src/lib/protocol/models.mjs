/**
 * Gateway model catalog.
 * Claude: console model-policy. GPT: gpt_model_policy from Codex /codex/models.
 * GET /v1/models returns the families the key's group_type may schedule. Never hop a slot worker `/internal/v1/models`.
 */

import {
  isModelEnabled,
  filterPublicModelIds,
  getModelEntry,
  getModelPolicy,
  getPolicyCatalogIds,
  loadModelPolicy,
  seedDefaultPolicy,
} from './model-policy.mjs'
import { hasClaudeCode1mSuffix, stripClaudeCode1mSuffix } from './context-1m.mjs'
import { isGptSeriesId } from './gpt-ids.mjs'
import { listGptFastAliases, listGptPolicyModels, listImageToolModels } from './gpt-model-policy.mjs'

const FAMILY_ALIASES = new Map([
  ['sonnet', 'sonnet'],
  ['opus', 'opus'],
  ['haiku', 'haiku'],
  ['fable', 'fable'],
])

/**
 * Claude catalog ids are hyphenated; the marketing form callers type is dotted
 * (claude-opus-5.5 → claude-opus-5-5). Normalize every dotted claude-* id here
 * instead of listing them one by one, so a new x.y model never has to be added
 * to a hardcoded map to stay routable. Only digit.digit inside a claude- id is
 * rewritten: gpt-/codex- ids keep their dots, and dated or already-hyphenated
 * ids (claude-haiku-4-5-20251001, claude-3-5-haiku) are returned unchanged.
 */
export function canonicalizeDottedClaudeId(raw) {
  const s = String(raw || '')
  if (!/^claude-/i.test(s)) return s
  return s.replace(/(\d)\.(\d)/g, '$1-$2')
}

/** @type {{ at: number, ids: string[], aliases: string[], source: string|null }} */
let cache = { at: 0, ids: [], aliases: [], source: null }

function catalogIsTestPinned() {
  return cache.source === 'go-slot-worker' && (cache.ids || []).length > 0
}

export function seedModelCatalog() {
  if (catalogIsTestPinned()) return cache
  let ids = [...SEED_MODEL_IDS]
  try {
    loadModelPolicy()
    const fromPolicy = getPolicyCatalogIds()
    if (fromPolicy.length) ids = fromPolicy
  } catch {}
  return setModelCatalog(ids, { source: 'model-policy' })
}

export function listGptPublicModels(mappingKeys = []) {
  try {
    const models = listGptPolicyModels().map((m) => ({
      id: m.id,
      object: 'model',
      type: 'model',
      display_name: m.display_name || m.label || m.id,
      owned_by: 'openai',
      family: 'codex',
      enabled: m.enabled !== false,
      source: 'gpt-model-policy',
    }))
    return [
      ...models,
      ...listGptFastAliases({ mappingKeys }).map((m) => ({
        ...m,
        object: 'model',
        type: 'model',
        owned_by: 'openai',
      })),
    ]
  } catch {
    return []
  }
}

/** Enabled GPT image models, listed like OpenAI's own /v1/models so clients can find them. */
function listImagePublicModels() {
  try {
    return listImageToolModels()
      .filter((m) => m.enabled)
      .map((m) => ({
        id: m.id,
        object: 'model',
        type: 'model',
        display_name: m.display_name,
        owned_by: 'openai',
        family: 'gpt-image',
        enabled: true,
        source: 'gpt-model-policy',
      }))
  } catch {
    return []
  }
}

/**
 * Local catalog for GET /v1/models and boot. Does not touch workers.
 * groupType is the key's group_type: openai lists GPT only, anthropic lists Claude only, all lists both.
 */
export function gatewayModelCatalog({ groupType = 'all', mappingKeys = [] } = {}) {
  seedModelCatalog()
  try {
    loadModelPolicy()
  } catch {}
  const gpt = groupType === 'anthropic' ? [] : [...listGptPublicModels(mappingKeys), ...listImagePublicModels()]
  const claude = groupType === 'openai' ? [] : listOfficialModels()
  return {
    object: 'list',
    data: [...gpt, ...claude],
    source: cache.source || 'model-policy',
  }
}

export function isCatalogModelId(id) {
  const s = String(id || '')
  if (s.endsWith('-') || s.endsWith('.')) return false
  if (/\.md$/i.test(s)) return false
  if (/^(gpt-[a-z0-9.-]+|codex-[a-z0-9.-]+)$/i.test(s)) return s.split(/[-.]/).length >= 2
  if (!/^claude-(opus|sonnet|haiku|fable|mythos|3)[a-z0-9.-]*$/i.test(s) && s !== 'auto') return false
  if (s === 'auto') return true
  return s.split('-').length >= 3
}

export function isCodexCatalogModel(id) {
  return isGptSeriesId(id)
}

/** Default seed = every id on the console models page (seedDefaultPolicy). */
export const SEED_MODEL_IDS = Object.freeze(
  Object.keys(seedDefaultPolicy().models || {}).filter((id) => isCatalogModelId(id)),
)

function modelRank(id) {
  const body = String(id).replace(/^claude-(opus|sonnet|haiku|fable|mythos|3)-/i, '')
  return body.split(/[-.]/).map((p) => {
    if (/^\d{8}$/.test(p)) return Number(p)
    if (/^\d+$/.test(p)) return Number(p)
    return -1
  })
}

function cmpRank(a, b) {
  const ra = modelRank(a)
  const rb = modelRank(b)
  const n = Math.max(ra.length, rb.length)
  for (let i = 0; i < n; i++) {
    const da = ra[i] ?? -1
    const db = rb[i] ?? -1
    if (db !== da) return db - da
  }
  return a.length - b.length
}

export function latestIdForFamily(family, ids) {
  const fam = String(family || '').toLowerCase()
  const preferred = (ids || []).filter((id) => {
    if (!id.toLowerCase().startsWith(`claude-${fam}-`)) return false
    if (/-fast$/i.test(id) || /-latest$/i.test(id) || /-v\d+$/i.test(id)) return false
    return true
  })
  preferred.sort(cmpRank)
  return preferred[0] || null
}

/** Anthropic calling alias: claude-haiku-4-5 → claude-haiku-4-5-20251001 */
export function undatedAliasOf(id) {
  return String(id || '').replace(/-\d{8}$/, '')
}

export function latestIdForUndatedAlias(raw, ids) {
  const lower = String(raw || '').toLowerCase()
  if (!lower) return null
  const hits = (ids || []).filter((id) => undatedAliasOf(id).toLowerCase() === lower)
  hits.sort(cmpRank)
  return hits[0] || null
}

function resolvePolicyAliasToCatalog(raw, ids) {
  try {
    loadModelPolicy()
    const policy = getModelPolicy()
    const lower = String(raw || '').toLowerCase()
    const candidates = []
    const top = policy.aliases?.[lower]
    if (top) candidates.push(String(top))
    for (const [id, cfg] of Object.entries(policy.models || {})) {
      if (id.toLowerCase() === lower) candidates.push(id)
      if ((cfg.aliases || []).some((a) => String(a).toLowerCase() === lower)) candidates.push(id)
    }
    for (const c of candidates) {
      const exact = (ids || []).find((x) => x.toLowerCase() === String(c).toLowerCase())
      if (exact) return exact
      const dated = latestIdForUndatedAlias(c, ids)
      if (dated) return dated
    }
  } catch {}
  return null
}

export function resolveCatalogModel(raw, ids = cache.ids) {
  const m = String(raw || '').trim()
  if (!m) return { ok: false, reason: 'empty' }
  const popped = m.split('/').filter(Boolean).pop() || m
  const want1m = hasClaudeCode1mSuffix(popped)
  const bare = canonicalizeDottedClaudeId(stripClaudeCode1mSuffix(popped))
  const lower = bare.toLowerCase()
  if (lower === 'auto') return { ok: true, model: 'auto' }
  if (FAMILY_ALIASES.has(lower)) {
    const fam = FAMILY_ALIASES.get(lower)
    // A higher point release must not promote a pinned family alias.
    if (lower === 'opus' || lower === 'sonnet') {
      const pinned = resolvePolicyAliasToCatalog(lower, ids)
      if (pinned) return { ok: true, model: pinned, alias: fam, want1m }
    }
    const latest = latestIdForFamily(fam, ids)
    if (latest) return { ok: true, model: latest, alias: fam, want1m }
  }
  const id = /^claude-/i.test(bare) ? bare : stripClaudeCode1mSuffix(m)
  if (ids.length && ids.some((x) => x.toLowerCase() === id.toLowerCase())) {
    return { ok: true, model: id, want1m }
  }
  const dated = latestIdForUndatedAlias(id, ids)
  if (dated) return { ok: true, model: dated, alias: id, want1m }
  const viaPolicy = resolvePolicyAliasToCatalog(id, ids)
  if (viaPolicy) return { ok: true, model: viaPolicy, alias: id, want1m }
  // Fail closed: empty catalog or unknown id → reject. Never passthrough unverified claude-*.
  return { ok: false, model: id, want1m, reason: ids.length ? 'not_in_catalog' : 'catalog_unavailable' }
}

/**
 * Replace the cached catalog. Production feed: Go slot worker models responses.
 * Tests inject a catalog with the same call.
 */
export function setModelCatalog(ids, { source = 'go-slot-worker' } = {}) {
  cache = {
    at: Date.now(),
    ids: [...new Set((ids || []).map(canonicalizeDottedClaudeId).filter((id) => isCatalogModelId(id)))],
    aliases: [...FAMILY_ALIASES.keys()],
    source,
  }
  return cache
}

/** Merge worker model list objects ({ data: [{id}] }) into the catalog. */
export function ingestWorkerModels(list) {
  const ids = (Array.isArray(list?.data) ? list.data : [])
    .map((m) => (typeof m === 'string' ? m : m?.id))
    .filter(Boolean)
  if (!ids.length) return cache
  return setModelCatalog([...new Set([...cache.ids, ...ids])], { source: 'go-slot-worker' })
}

export function getCatalogIds() {
  return [...(cache.ids || [])]
}

export function clearModelsCache() {
  cache = { at: 0, ids: [], aliases: [], source: null }
}

const PARITY_EFFORT_ORDER = Object.freeze(['minimal', 'low', 'medium', 'high', 'xhigh', 'max'])
const PARITY_EFFORT_SET = new Set(PARITY_EFFORT_ORDER)

function normalizeParityEfforts(rawList) {
  if (!Array.isArray(rawList)) return []
  const seen = new Set()
  const out = []
  for (const item of rawList) {
    const token = String(item || '')
      .trim()
      .toLowerCase()
    if (!token || !PARITY_EFFORT_SET.has(token) || seen.has(token)) continue
    seen.add(token)
    out.push(token)
  }
  return out
}

function readThinkingTypeSupported(spec, key) {
  if (!spec) return false
  if (Array.isArray(spec)) {
    return spec.some(
      (v) =>
        String(v || '')
          .trim()
          .toLowerCase() === key,
    )
  }
  if (typeof spec === 'object') {
    const val = spec[key]
    if (typeof val === 'boolean') return val
    if (val && typeof val === 'object') return val.supported === true
  }
  return false
}

/**
 * Format model capabilities in Anthropic 2026 `/v1/models` parity shape while preserving
 * existing flat gateway capability fields (`context_window`, `supports_1m`, `thinking_mode`, etc.).
 * Kept dependency-free from Gemini policy/catalog to avoid circular imports.
 */
export function formatAnthropicParityCapabilities(
  caps = {},
  { supportedEfforts = null, defaultEffort: _defaultEffort = null, thinkingTypes = null } = {},
) {
  const rawCaps = caps && typeof caps === 'object' ? caps : {}
  const rawEffortInput = Array.isArray(supportedEfforts)
    ? supportedEfforts
    : Array.isArray(rawCaps.supported_efforts)
      ? rawCaps.supported_efforts
      : null

  let efforts = []
  let effortSupported = false
  if (rawCaps.supports_effort !== false) {
    if (Array.isArray(rawEffortInput)) {
      efforts = normalizeParityEfforts(rawEffortInput)
      effortSupported = efforts.length > 0
    } else if (rawCaps.supports_effort === true) {
      efforts = ['low', 'medium', 'high', 'xhigh', 'max']
      effortSupported = true
    }
  }

  const supportsThinkingBase = rawCaps.supports_thinking !== false && rawCaps.thinking_mode !== 'none'
  let thinkingSupported = false
  let adaptiveSupported = false
  let enabledSupported = false
  if (thinkingTypes != null) {
    adaptiveSupported = supportsThinkingBase && readThinkingTypeSupported(thinkingTypes, 'adaptive')
    enabledSupported = supportsThinkingBase && readThinkingTypeSupported(thinkingTypes, 'enabled')
    thinkingSupported = supportsThinkingBase && (adaptiveSupported || enabledSupported)
  } else {
    thinkingSupported =
      supportsThinkingBase &&
      (rawCaps.supports_thinking === true ||
        Boolean(rawCaps.thinking_mode) ||
        rawCaps.supports_adaptive === true ||
        rawCaps.supports_interleaved === true)
    adaptiveSupported =
      thinkingSupported &&
      (rawCaps.supports_adaptive === true ||
        rawCaps.thinking_mode === 'adaptive_only' ||
        rawCaps.thinking_mode === 'adaptive_or_enabled')
    enabledSupported =
      thinkingSupported && rawCaps.thinking_mode !== 'adaptive_only' && rawCaps.requires_adaptive !== true
  }

  const effortHas = (key) => effortSupported && efforts.includes(key)
  const xhighSupported = effortHas('xhigh') || effortHas('max')

  return {
    ...rawCaps,
    ...(Array.isArray(supportedEfforts) ? { supported_efforts: normalizeParityEfforts(supportedEfforts) } : {}),
    thinking: {
      supported: thinkingSupported,
      types: {
        adaptive: { supported: adaptiveSupported },
        enabled: { supported: enabledSupported },
      },
    },
    effort: {
      supported: effortSupported,
      ...(effortHas('minimal') ? { minimal: { supported: true } } : {}),
      low: { supported: effortHas('low') },
      medium: { supported: effortHas('medium') },
      high: { supported: effortHas('high') },
      xhigh: { supported: xhighSupported },
      max: { supported: xhighSupported },
    },
  }
}

function resolveParityFeature(rawCaps, nestedKey, flatKeys, defaultSupported) {
  const nested = rawCaps?.[nestedKey]
  if (nested && typeof nested === 'object' && !Array.isArray(nested) && typeof nested.supported === 'boolean') {
    return { ...nested }
  }
  for (const key of flatKeys) {
    if (typeof rawCaps?.[key] === 'boolean') {
      return { supported: rawCaps[key] }
    }
  }
  return { supported: defaultSupported }
}

/**
 * Build an Anthropic 2026 `/v1/models` parity entry while retaining existing flat gateway fields.
 */
export function buildAnthropicParityModelEntry(meta = {}) {
  const m = meta && typeof meta === 'object' ? meta : {}
  const id = String(m.id || '').trim()
  const caps = m.capabilities && typeof m.capabilities === 'object' ? m.capabilities : {}
  const params = m.params && typeof m.params === 'object' ? m.params : {}
  const supportedEfforts = Array.isArray(m.supportedEfforts)
    ? m.supportedEfforts
    : Array.isArray(m.supported_efforts)
      ? m.supported_efforts
      : Array.isArray(caps.supported_efforts)
        ? caps.supported_efforts
        : null
  const defaultEffort = m.defaultEffort ?? m.default_effort ?? params.default_effort ?? null
  const thinkingTypes = m.thinkingTypes ?? m.thinking_types ?? null

  const maxInputRaw = Number(m.max_input_tokens ?? caps.max_input_tokens ?? caps.context_window)
  const maxInputTokens = Number.isFinite(maxInputRaw) && maxInputRaw > 0 ? maxInputRaw : null
  const maxTokensRaw = Number(
    m.max_tokens ?? caps.max_tokens ?? params.max_tokens_cap ?? params.max_tokens_default ?? params.default_max_tokens,
  )
  const maxTokens = Number.isFinite(maxTokensRaw) && maxTokensRaw > 0 ? maxTokensRaw : null
  const ownedBy = m.owned_by || (m.family === 'codex' ? 'openai' : m.family === 'gemini' ? 'google' : 'anthropic')
  const formattedCaps = formatAnthropicParityCapabilities(caps, {
    supportedEfforts,
    defaultEffort,
    thinkingTypes,
  })
  const capabilities =
    ownedBy === 'anthropic'
      ? {
          ...formattedCaps,
          image_input: resolveParityFeature(caps, 'image_input', ['supports_image', 'supports_image_input'], true),
          pdf_input: resolveParityFeature(caps, 'pdf_input', ['supports_pdf', 'supports_pdf_input'], true),
          structured_outputs: resolveParityFeature(caps, 'structured_outputs', ['supports_structured_outputs'], true),
          context_management: resolveParityFeature(caps, 'context_management', ['supports_context_management'], true),
        }
      : formattedCaps

  return {
    id,
    object: 'model',
    type: 'model',
    display_name: m.display_name || m.label || id,
    owned_by: ownedBy,
    ...(m.family != null ? { family: m.family } : {}),
    ...(typeof m.enabled === 'boolean' ? { enabled: m.enabled } : {}),
    ...(m.source != null ? { source: m.source } : {}),
    ...(m.created_at != null ? { created_at: m.created_at } : {}),
    ...(maxInputTokens != null ? { max_input_tokens: maxInputTokens } : {}),
    ...(maxTokens != null ? { max_tokens: maxTokens } : {}),
    capabilities,
  }
}

export function listOfficialModels() {
  try {
    loadModelPolicy()
  } catch {}
  const ids = filterPublicModelIds(cache.ids || [])
  return ids.map((id) => {
    let meta = {
      id,
      display_name: id,
      owned_by: 'anthropic',
      source: cache.source || 'model-policy',
    }
    try {
      const e = getModelEntry(id)
      meta = {
        id,
        display_name: e.display_name || id,
        owned_by: e.family === 'codex' ? 'openai' : 'anthropic',
        family: e.family,
        enabled: e.enabled !== false,
        source: cache.source || 'model-policy',
        capabilities: e.capabilities,
        params: e.params,
      }
    } catch {}
    return buildAnthropicParityModelEntry(meta)
  })
}

/**
 * Only names the worker catalog knows.
 * Provider prefixes (anthropic/…, openrouter/anthropic/…) are stripped first.
 * Family aliases (sonnet/opus/haiku/fable) resolve to the latest catalog id.
 */
export function validateOfficialModel(model) {
  const m = String(model || '').trim()
  if (!m) {
    return {
      ok: false,
      error: {
        message: 'model is required. Use a model from the gateway model catalog.',
        type: 'invalid_request_error',
        code: 'model_required',
      },
    }
  }

  const bare = stripClaudeCode1mSuffix(m.split('/').filter(Boolean).pop() || m)
  const id = canonicalizeDottedClaudeId(bare)

  if (
    /^(gemini|deepseek|mistral|grok|text-|davinci)/i.test(id) ||
    (/^(gpt-|o1|o3|o4)/i.test(id) && !isCodexCatalogModel(id))
  ) {
    return {
      ok: false,
      error: {
        message: `model '${m}' is not supported. Only official Claude and Codex models are accepted.`,
        type: 'invalid_request_error',
        code: 'model_not_supported',
        param: 'model',
      },
    }
  }

  if (!catalogIsTestPinned()) seedModelCatalog()
  const resolved = resolveCatalogModel(m, cache.ids)
  if (resolved.ok) {
    try {
      if (!isModelEnabled(resolved.model)) {
        return {
          ok: false,
          error: {
            message: `model '${m}' is disabled by gateway model policy.`,
            type: 'invalid_request_error',
            code: 'model_disabled',
            param: 'model',
          },
        }
      }
    } catch {}
    return { ok: true, model: resolved.model, alias: resolved.alias || null, want1m: !!resolved.want1m }
  }
  if (!cache.ids.length && isCatalogModelId(id)) {
    return { ok: true, model: id, alias: null, want1m: hasClaudeCode1mSuffix(m), source: 'worker_catalog_pending' }
  }

  return {
    ok: false,
    error: {
      message: `model '${m}' is not recognized by the gateway model catalog. Request rejected; no hop.`,
      type: 'invalid_request_error',
      code: 'model_not_supported',
      param: 'model',
    },
  }
}
