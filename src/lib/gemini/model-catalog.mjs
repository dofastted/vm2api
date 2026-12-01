/**
 * Single source of truth for Antigravity model family classification, `ag-` prefixing,
 * Google Gemini base-model abstraction, upstream model resolution, and independent quota-group mapping.
 *
 * Public naming convention:
 *   - Google Gemini models are abstracted to clean base IDs: `gemini-4-neon`, `gemini-3.8-flash`
 *   - Non-Gemini Antigravity-derived models (Anthropic Claude, OpenAI OSS, etc.)
 *     are exposed with the `ag-` prefix: `ag-claude-sonnet-4-6-high`, `ag-gpt-oss-120b-medium`
 *   - Native Anthropic (`claude-*`) and OpenAI (`gpt-*`) models are never hijacked on `all` keys.
 */

export const ANTIGRAVITY_PREFIX = 'ag-'
export const ANTIGRAVITY_PROVIDERS = new Set(['google', 'anthropic', 'openai'])
export const ANTIGRAVITY_QUOTA_GROUPS = new Set(['gemini', 'gemini-argon-wtu', '3p'])
export const GEMINI_EFFORT_ORDER = Object.freeze(['minimal', 'low', 'medium', 'high', 'xhigh'])

const GEMINI_EFFORT_RANK = new Map(GEMINI_EFFORT_ORDER.map((effort, index) => [effort, index]))
const MODEL_SLUG_RE = /^[a-z0-9][a-z0-9._-]{0,99}$/
const BLOCKED_UPSTREAM_MODEL_RE = /(?:^tab_|(?:-disabled)$)/i
const GEMINI_MODEL_ALIASES = Object.freeze({
  'nano-banana-2': 'gemini-3.1-flash-image',
})
const EFFORT_SUFFIX_RE = /-(minimal|low|medium|high|xhigh|extra-high|max)$/i
const PAREN_EFFORT_RE = /\(([^()]+)\)$/
const GEMINI_PAREN_TIER_RE = /\((minimal|low|medium|high|xhigh|extra-high|max)\)$/i

function normalizeGeminiEffortToken(raw) {
  const s = String(raw || '')
    .trim()
    .toLowerCase()
    .replace(/^thinking_level_/, '')
  if (!s) return ''
  if (s === 'minimal') return 'minimal'
  if (s === 'low') return 'low'
  if (s === 'medium' || s === 'med') return 'medium'
  if (s === 'high') return 'high'
  if (s === 'xhigh' || s === 'extra_high' || s === 'extra-high' || s === 'max') return 'xhigh'
  return ''
}

function isDisabledEffortToken(raw) {
  const s = String(raw || '')
    .trim()
    .toLowerCase()
    .replace(/^thinking_level_/, '')
  return s === 'off' || s === 'none' || s === 'disabled' || s === '0'
}

function normalizeTierToken(raw) {
  const s = String(raw || '')
    .trim()
    .toLowerCase()
    .replace(/^thinking_level_/, '')
  if (!s || s === 'off' || s === 'none' || s === 'disabled' || s === '0' || s === 'auto' || s === 'adaptive') {
    return ''
  }
  const named = normalizeGeminiEffortToken(s)
  if (named) return named
  if (/^\d+$/.test(s)) {
    const n = Number(s)
    if (n === 0) return ''
    if (n <= 1024) return 'minimal'
    if (n <= 4096) return 'low'
    if (n <= 12288) return 'medium'
    if (n <= 24576) return 'high'
    return 'xhigh'
  }
  return ''
}

export function sortEfforts(tiers) {
  if (!tiers) return []
  const set = new Set()
  for (const tier of tiers) {
    const norm = normalizeGeminiEffortToken(tier)
    if (norm && GEMINI_EFFORT_RANK.has(norm)) set.add(norm)
  }
  return [...set].sort((a, b) => GEMINI_EFFORT_RANK.get(a) - GEMINI_EFFORT_RANK.get(b))
}

export function lowestEffortFromTiers(tiers) {
  return sortEfforts(tiers)[0] || ''
}

function clampEffortToAvailable(targetEffort, availableEfforts) {
  const sorted = sortEfforts(availableEfforts)
  if (!sorted.length) return ''
  if (sorted.includes(targetEffort)) return targetEffort
  const targetIdx = GEMINI_EFFORT_RANK.get(targetEffort)
  if (targetIdx == null) return sorted[0]
  let best = sorted[0]
  let bestDist = Math.abs(GEMINI_EFFORT_RANK.get(best) - targetIdx)
  for (let i = 1; i < sorted.length; i += 1) {
    const candidate = sorted[i]
    const dist = Math.abs(GEMINI_EFFORT_RANK.get(candidate) - targetIdx)
    if (dist < bestDist) {
      best = candidate
      bestDist = dist
    }
  }
  return best
}

export function isGoogleGeminiBase(modelId) {
  if (typeof modelId !== 'string') return false
  const stripped = modelId.trim().replace(/^models\//i, '')
  if (!stripped) return false
  return /^gemini-[a-z0-9]/i.test(stripped)
}

/**
 * Abstract a raw upstream model ID into its canonical base ID and implied thinking tier.
 * Only Google `gemini-*` (with optional `models/` prefix) strips trailing effort suffixes
 * (`-(minimal|low|medium|high|xhigh|max)` or `(minimal|low|medium|high|xhigh|max)`).
 * Non-Google 3P models (e.g. `ag-gpt-oss-120b-medium`) and capability tags
 * (`-lite`, `-image`, `-preview`, `-exp`, `-pro`, `-flash`) are never stripped.
 */
export function abstractGeminiModelId(rawId, providerHint = null) {
  const raw = String(rawId || '').trim()
  if (!raw) {
    return { rawId: '', baseId: '', effort: '', isTiered: false, provider: 'google' }
  }
  const withoutModels = raw.replace(/^models\//i, '').trim()
  const unprefixed = stripAntigravityPrefix(withoutModels)
  const provider = normalizeProvider(providerHint) || inferProviderFromSlug(unprefixed)
  if (provider !== 'google' || !isGoogleGeminiBase(withoutModels)) {
    return {
      rawId: raw,
      baseId: withoutModels,
      effort: '',
      isTiered: false,
      provider,
    }
  }

  let baseId = withoutModels
  let effort = ''
  let isTiered = false

  const parenMatch = GEMINI_PAREN_TIER_RE.exec(baseId)
  if (parenMatch && parenMatch.index > 0) {
    const norm = normalizeGeminiEffortToken(parenMatch[1])
    if (norm) {
      baseId = baseId.slice(0, parenMatch.index)
      effort = norm
      isTiered = true
    }
  } else {
    const dashMatch = EFFORT_SUFFIX_RE.exec(baseId)
    if (dashMatch && dashMatch.index > 0) {
      const norm = normalizeGeminiEffortToken(dashMatch[1])
      if (norm) {
        baseId = baseId.slice(0, dashMatch.index)
        effort = norm
        isTiered = true
      }
    }
  }

  return {
    rawId: raw,
    baseId,
    effort,
    isTiered,
    provider: 'google',
  }
}

export function parseAntigravityModelSpec(rawId) {
  const raw = String(rawId || '').trim()
  if (!raw) return { raw: '', cleaned: '', base: '', impliedEffort: '', hadDecorations: false }
  let hadDecorations = false
  let work = raw
  if (work.includes('/')) {
    const tail = work.split('/').filter(Boolean).pop()
    if (tail && tail !== work) {
      work = tail
      hadDecorations = true
    }
  }
  if (/\[1m\]$/i.test(work)) {
    work = work.replace(/\[1m\]$/i, '')
    hadDecorations = true
  }
  let parenEffort = ''
  const pm = PAREN_EFFORT_RE.exec(work)
  if (pm) {
    parenEffort = normalizeTierToken(pm[1])
    work = work.slice(0, pm.index)
    hadDecorations = true
  }
  if (/-latest$/i.test(work) && work.length > '-latest'.length) {
    work = work.replace(/-latest$/i, '')
    hadDecorations = true
  }
  if (/-thinking$/i.test(work) && work.length > '-thinking'.length) {
    work = work.replace(/-thinking$/i, '')
    hadDecorations = true
  }
  const cleaned = work
  let base = cleaned
  let suffixEffort = ''
  const sm = EFFORT_SUFFIX_RE.exec(cleaned)
  if (sm && sm.index > 0) {
    base = cleaned.slice(0, sm.index)
    suffixEffort = normalizeTierToken(sm[1])
  }
  return {
    raw,
    cleaned,
    base,
    impliedEffort: parenEffort || suffixEffort,
    hadDecorations,
  }
}

function normalizeProvider(value) {
  if (typeof value !== 'string') return null
  const lower = value.trim().toLowerCase()
  if (lower === 'google' || lower === 'model_provider_google') return 'google'
  if (lower === 'anthropic' || lower === 'claude' || lower === 'model_provider_anthropic') return 'anthropic'
  if (lower === 'openai' || lower === 'gpt' || lower === 'model_provider_openai') return 'openai'
  return null
}

function inferProviderFromSlug(rawId) {
  const lower = String(rawId || '')
    .trim()
    .toLowerCase()
  if (lower.startsWith('claude-')) return 'anthropic'
  if (/^(gpt-|o[1-9]|chatgpt|codex-)/.test(lower)) return 'openai'
  return 'google'
}

export function stripAntigravityPrefix(model) {
  const s = String(model || '').trim()
  if (!s) return ''
  return s.toLowerCase().startsWith(ANTIGRAVITY_PREFIX) ? s.slice(ANTIGRAVITY_PREFIX.length) : s
}

/**
 * Upstream placeholder/internal slugs that must never be exposed or routed:
 *   - `*-disabled` (e.g. `gemini-4-neon-disabled`, `gemini-4-argon-disabled`)
 *   - `tab_*` (e.g. `tab_flash_lite_preview`, `tab_jump_flash_lite_preview`)
 */
export function isBlockedUpstreamGeminiModel(rawId) {
  if (typeof rawId !== 'string') return false
  const stripped = rawId.trim().split('/').filter(Boolean).pop() || ''
  if (!stripped) return false
  const cleaned = stripped
    .replace(/\[1m\]$/i, '')
    .replace(PAREN_EFFORT_RE, '')
    .trim()
  const unprefixed = stripAntigravityPrefix(cleaned)
  return BLOCKED_UPSTREAM_MODEL_RE.test(cleaned) || BLOCKED_UPSTREAM_MODEL_RE.test(unprefixed)
}

export function resolveGeminiModelAlias(rawId) {
  const s = String(rawId || '').trim()
  if (!s) return ''
  const tail = s.includes('/') ? s.split('/').filter(Boolean).pop() || s : s
  const lower = tail.toLowerCase()
  return Object.hasOwn(GEMINI_MODEL_ALIASES, lower) ? GEMINI_MODEL_ALIASES[lower] : s
}

/**
 * Whether `model` belongs to the Antigravity routing namespace for `all`-group keys.
 * Only `gemini-*`, `ag-*`, and known Gemini aliases (`nano-banana-2`) match;
 * bare `claude-*` / `gpt-*` stay on native VM pools.
 */
export function isAntigravityRoutedModel(model) {
  if (typeof model !== 'string') return false
  const stripped = model.trim().split('/').filter(Boolean).pop() || ''
  const lower = stripped.toLowerCase()
  return (
    lower.startsWith('gemini-') || lower.startsWith(ANTIGRAVITY_PREFIX) || Object.hasOwn(GEMINI_MODEL_ALIASES, lower)
  )
}

export function quotaGroupForModel(rawId, providerHint = null) {
  const base = stripAntigravityPrefix(rawId).toLowerCase()
  const provider = normalizeProvider(providerHint) || inferProviderFromSlug(base)
  if (provider !== 'google') return '3p'
  if (base.includes('argon')) return 'gemini-argon-wtu'
  return 'gemini'
}

export function classifyAntigravityModel(rawId, providerHint = null, quotaGroupHint = null) {
  const id = String(rawId || '').trim()
  const base = stripAntigravityPrefix(id)
  const provider = normalizeProvider(providerHint) || inferProviderFromSlug(base)
  const quota_group = ANTIGRAVITY_QUOTA_GROUPS.has(quotaGroupHint) ? quotaGroupHint : quotaGroupForModel(base, provider)
  let public_id
  if (provider === 'google') {
    public_id = isGoogleGeminiBase(id) ? abstractGeminiModelId(id, 'google').baseId : id
  } else {
    public_id = id.toLowerCase().startsWith(ANTIGRAVITY_PREFIX) ? id : `${ANTIGRAVITY_PREFIX}${id}`
  }
  return {
    id,
    public_id,
    provider,
    owned_by: provider,
    quota_group,
  }
}

/**
 * Build a Map<rawModelId, { provider, quota_group }> from `environment.account.model_catalog`.
 */
export function indexAccountModelCatalog(account) {
  const map = new Map()
  const entries = account?.model_catalog
  if (!Array.isArray(entries)) return map
  for (const item of entries) {
    if (!item || typeof item !== 'object') continue
    const id = typeof item.id === 'string' && MODEL_SLUG_RE.test(item.id) ? item.id : null
    if (!id) continue
    const provider = normalizeProvider(item.provider) || inferProviderFromSlug(id)
    const quota_group = ANTIGRAVITY_QUOTA_GROUPS.has(item.quota_group)
      ? item.quota_group
      : quotaGroupForModel(id, provider)
    map.set(id, { provider, quota_group })
  }
  return map
}

/**
 * Collapse raw upstream Antigravity models into canonical public entries.
 * - Google `gemini-*` tiered variants (`-low`, `-medium`, `-high`, `-xhigh`, `(high)`, etc.)
 *   are folded into one clean base entry with merged sorted `supported_efforts`.
 * - Non-Google 3P models keep their `ag-` prefix and literal slug (`ag-gpt-oss-120b-medium`).
 * - Blocked upstream slugs (`*-disabled`, `tab_*`) are excluded.
 */
export function collapseAntigravityModels(
  rawModels,
  { catalogIndex = null, allowThirdParty = true, isEnabled = null } = {},
) {
  if (!Array.isArray(rawModels) || !rawModels.length) return []
  const grouped = new Map()

  for (const rawItem of rawModels) {
    const rawId = typeof rawItem === 'string' ? rawItem.trim() : String(rawItem?.id || '').trim()
    if (!rawId || isBlockedUpstreamGeminiModel(rawId)) continue

    const metaHint = catalogIndex?.get?.(rawId) || null
    const classified = classifyAntigravityModel(rawId, metaHint?.provider, metaHint?.quota_group)
    if (allowThirdParty === false && classified.provider !== 'google') continue

    const isGoogleGemini = classified.provider === 'google' && isGoogleGeminiBase(rawId)
    const abs = isGoogleGemini ? abstractGeminiModelId(rawId, 'google') : null
    const publicId = abs ? abs.baseId : classified.public_id
    const key = publicId.toLowerCase()

    let bucket = grouped.get(key)
    if (!bucket) {
      bucket = {
        id: publicId,
        publicId,
        public_id: publicId,
        provider: classified.provider,
        owned_by: classified.owned_by,
        quota_group: classified.quota_group,
        quotaGroup: classified.quota_group,
        efforts: [],
        raw_models: [],
        rawSeen: new Set(),
        upstream_is_tiered: false,
        has_bare: false,
      }
      grouped.set(key, bucket)
    }
    if (!bucket.rawSeen.has(rawId)) {
      bucket.rawSeen.add(rawId)
      bucket.raw_models.push(rawId)
    }
    if (abs?.isTiered && abs.effort) {
      bucket.efforts.push(abs.effort)
      bucket.upstream_is_tiered = true
    } else {
      bucket.has_bare = true
    }
  }

  const result = []
  for (const bucket of grouped.values()) {
    const supportedEfforts = sortEfforts(bucket.efforts)
    const entry = {
      id: bucket.id,
      publicId: bucket.publicId,
      public_id: bucket.public_id,
      provider: bucket.provider,
      owned_by: bucket.owned_by,
      quota_group: bucket.quota_group,
      quotaGroup: bucket.quotaGroup,
      supported_efforts: supportedEfforts,
      supportedEfforts,
      raw_models: bucket.raw_models,
      upstream_is_tiered: bucket.upstream_is_tiered,
      has_bare: bucket.has_bare,
    }
    if (typeof isEnabled === 'function' && !isEnabled(entry.publicId, entry)) continue
    result.push(entry)
  }
  return result
}

function parseInboundRequestModel(rawRequested) {
  const raw = String(rawRequested || '').trim()
  if (!raw) return null
  let work = raw
  if (work.includes('/')) {
    const tail = work.split('/').filter(Boolean).pop()
    if (tail) work = tail
  }
  work = work.replace(/\[1m\]$/i, '').trim()
  let parenEffort = ''
  let parenDisabled = false
  const pm = PAREN_EFFORT_RE.exec(work)
  if (pm && pm.index > 0) {
    const token = pm[1].trim()
    if (isDisabledEffortToken(token)) {
      parenDisabled = true
      work = work.slice(0, pm.index).trim()
    } else {
      const parsed = normalizeTierToken(token)
      if (parsed) {
        parenEffort = parsed
        work = work.slice(0, pm.index).trim()
      } else if (/^(?:auto|adaptive)$/i.test(token)) {
        work = work.slice(0, pm.index).trim()
      }
    }
  }
  const aliasKey = work.toLowerCase()
  if (Object.hasOwn(GEMINI_MODEL_ALIASES, aliasKey)) {
    work = GEMINI_MODEL_ALIASES[aliasKey]
  }
  return { raw, work, parenEffort, parenDisabled }
}

/**
 * Resolve a client-requested model ID against an account's raw discovered upstream model slugs.
 *
 * - Google Gemini models (`gemini-*`, `gemini-4-neon-high`, `gemini-4-neon(high)`) always
 *   return clean base `publicId` while selecting the best upstream slug according to
 *   `thinkingDisabled` > `requestedEffort` / implied effort > `defaultEffort` > lowest tier.
 * - Non-Google 3P models (`ag-claude-sonnet-4-6-high`, `ag-gpt-oss-120b-medium`) preserve `ag-*`.
 * - Bare `claude-*` / `gpt-*` is only accepted when `allowUnprefixedNonGemini` is true
 *   (dedicated `gemini` API keys for backwards compatibility; NEVER for `all` keys).
 */
export function resolveUpstreamModel(
  requestedId,
  availableRawModels,
  {
    allowUnprefixedNonGemini = false,
    catalogIndex = null,
    requestedEffort = null,
    defaultEffort = null,
    thinkingDisabled = false,
  } = {},
) {
  if (typeof requestedId !== 'string' || !requestedId.trim()) return null
  if (isBlockedUpstreamGeminiModel(requestedId)) return null
  if (!Array.isArray(availableRawModels) || !availableRawModels.length) return null

  const rawByLower = new Map()
  const publicByLower = new Map()
  const googleBuckets = new Map()

  for (const rawItem of availableRawModels) {
    const raw = typeof rawItem === 'string' ? rawItem.trim() : String(rawItem?.id || '').trim()
    if (!raw || isBlockedUpstreamGeminiModel(raw)) continue
    const metaHint = catalogIndex?.get?.(raw) || null
    const classified = classifyAntigravityModel(raw, metaHint?.provider, metaHint?.quota_group)
    rawByLower.set(raw.toLowerCase(), classified)
    if (!publicByLower.has(classified.public_id.toLowerCase())) {
      publicByLower.set(classified.public_id.toLowerCase(), classified)
    }

    if (classified.provider === 'google' && isGoogleGeminiBase(raw)) {
      const abs = abstractGeminiModelId(raw, 'google')
      const baseKey = abs.baseId.toLowerCase()
      let bucket = googleBuckets.get(baseKey)
      if (!bucket) {
        bucket = {
          baseId: abs.baseId,
          bareHit: null,
          tieredByEffort: new Map(),
        }
        googleBuckets.set(baseKey, bucket)
      }
      if (abs.isTiered && abs.effort) {
        if (!bucket.tieredByEffort.has(abs.effort)) {
          bucket.tieredByEffort.set(abs.effort, classified)
        }
      } else if (!bucket.bareHit) {
        bucket.bareHit = classified
      }
    }
  }

  const parsed = parseInboundRequestModel(requestedId)
  if (!parsed || !parsed.work) return null

  const isDisabled = Boolean(thinkingDisabled) || isDisabledEffortToken(requestedEffort) || parsed.parenDisabled
  const optExplicitEffort = normalizeGeminiEffortToken(requestedEffort)
  const normDefaultEffort = isDisabledEffortToken(defaultEffort)
    ? 'off'
    : /^(?:auto|adaptive)$/i.test(String(defaultEffort || '').trim())
      ? 'auto'
      : normalizeGeminiEffortToken(defaultEffort)

  // Handle Google Gemini models (including legacy `-tier` / `(tier)` / `-latest` / `-thinking` forms).
  const tryResolveGoogleBucket = (candidateWork, inheritedEffort = '') => {
    if (!isGoogleGeminiBase(candidateWork)) return null
    const abs = abstractGeminiModelId(candidateWork, 'google')
    const baseKey = abs.baseId.toLowerCase()
    const bucket = googleBuckets.get(baseKey)
    if (!bucket) return null

    const impliedEffort = parsed.parenEffort || abs.effort || inheritedEffort
    const explicitEffort = optExplicitEffort || impliedEffort
    const availableTiers = sortEfforts([...bucket.tieredByEffort.keys()])

    if (availableTiers.length > 0) {
      const lowestTier = availableTiers[0]

      if (isDisabled) {
        if (bucket.bareHit) {
          return {
            publicId: bucket.baseId,
            upstreamModel: bucket.bareHit.id,
            provider: bucket.bareHit.provider,
            owned_by: bucket.bareHit.owned_by,
            quotaGroup: bucket.bareHit.quota_group,
            resolvedEffort: 'off',
            supportedEfforts: availableTiers,
            upstreamIsTiered: false,
          }
        }
        const lowestHit = bucket.tieredByEffort.get(lowestTier)
        return {
          publicId: bucket.baseId,
          upstreamModel: lowestHit.id,
          provider: lowestHit.provider,
          owned_by: lowestHit.owned_by,
          quotaGroup: lowestHit.quota_group,
          resolvedEffort: 'off',
          supportedEfforts: availableTiers,
          upstreamIsTiered: true,
        }
      }

      if (explicitEffort) {
        const clamped = clampEffortToAvailable(explicitEffort, availableTiers)
        const tierHit = bucket.tieredByEffort.get(clamped)
        return {
          publicId: bucket.baseId,
          upstreamModel: tierHit.id,
          provider: tierHit.provider,
          owned_by: tierHit.owned_by,
          quotaGroup: tierHit.quota_group,
          resolvedEffort: clamped,
          supportedEfforts: availableTiers,
          upstreamIsTiered: true,
        }
      }

      if (normDefaultEffort === 'off') {
        if (bucket.bareHit) {
          return {
            publicId: bucket.baseId,
            upstreamModel: bucket.bareHit.id,
            provider: bucket.bareHit.provider,
            owned_by: bucket.bareHit.owned_by,
            quotaGroup: bucket.bareHit.quota_group,
            resolvedEffort: 'off',
            supportedEfforts: availableTiers,
            upstreamIsTiered: false,
          }
        }
        const lowestHit = bucket.tieredByEffort.get(lowestTier)
        return {
          publicId: bucket.baseId,
          upstreamModel: lowestHit.id,
          provider: lowestHit.provider,
          owned_by: lowestHit.owned_by,
          quotaGroup: lowestHit.quota_group,
          resolvedEffort: 'off',
          supportedEfforts: availableTiers,
          upstreamIsTiered: true,
        }
      }

      const targetTier =
        normDefaultEffort && normDefaultEffort !== 'auto' && bucket.tieredByEffort.has(normDefaultEffort)
          ? normDefaultEffort
          : lowestTier
      const tierHit = bucket.tieredByEffort.get(targetTier)
      return {
        publicId: bucket.baseId,
        upstreamModel: tierHit.id,
        provider: tierHit.provider,
        owned_by: tierHit.owned_by,
        quotaGroup: tierHit.quota_group,
        resolvedEffort: targetTier,
        supportedEfforts: availableTiers,
        upstreamIsTiered: true,
      }
    }

    // Account exposes ONLY untiered bare model for this Google base ID.
    const bareHit = bucket.bareHit
    if (!bareHit) return null
    const resolvedEffort = isDisabled
      ? 'off'
      : explicitEffort || (normDefaultEffort && normDefaultEffort !== 'auto' ? normDefaultEffort : '')
    return {
      publicId: bucket.baseId,
      upstreamModel: bareHit.id,
      provider: bareHit.provider,
      owned_by: bareHit.owned_by,
      quotaGroup: bareHit.quota_group,
      resolvedEffort,
      supportedEfforts: [],
      upstreamIsTiered: false,
    }
  }

  const directGoogle = tryResolveGoogleBucket(parsed.work)
  if (directGoogle) return directGoogle

  if (isGoogleGeminiBase(parsed.work)) {
    const strippedDecor = parsed.work.replace(/-latest$/i, '').replace(/-thinking$/i, '')
    if (strippedDecor !== parsed.work) {
      const fallbackGoogle = tryResolveGoogleBucket(strippedDecor)
      if (fallbackGoogle) return fallbackGoogle
    }
  }

  const workLower = parsed.work.toLowerCase()
  const nonTieredResolvedEffort = isDisabled
    ? 'off'
    : optExplicitEffort || (normDefaultEffort && normDefaultEffort !== 'auto' ? normDefaultEffort : '')

  const formatNonTieredHit = (hit) => ({
    publicId: hit.public_id,
    upstreamModel: hit.id,
    provider: hit.provider,
    owned_by: hit.owned_by,
    quotaGroup: hit.quota_group,
    resolvedEffort: nonTieredResolvedEffort,
    supportedEfforts: [],
    upstreamIsTiered: false,
  })

  // Canonical match against public ID (`ag-*` or non-gemini-* Google aliases like `nano-banana-2` -> `gemini-3.1-flash-image`).
  const publicHit = publicByLower.get(workLower)
  if (publicHit) {
    return formatNonTieredHit(publicHit)
  }

  // Explicit `ag-` prefix stripped to match raw upstream slug.
  if (workLower.startsWith(ANTIGRAVITY_PREFIX)) {
    const stripped = parsed.work.slice(ANTIGRAVITY_PREFIX.length)
    const agGoogle = tryResolveGoogleBucket(stripped)
    if (agGoogle) return agGoogle
    const rawHit = rawByLower.get(stripped.toLowerCase())
    if (rawHit) return formatNonTieredHit(rawHit)
  }

  // Dedicated `gemini` key backward compatibility for bare non-Gemini slugs (e.g. `claude-sonnet-4-6-high`).
  if (allowUnprefixedNonGemini) {
    const rawHit = rawByLower.get(workLower)
    if (rawHit) return formatNonTieredHit(rawHit)
  }

  return null
}
