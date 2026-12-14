/**
 * Single source of truth for Antigravity model family classification, `ag-` prefixing,
 * Google Gemini base-model abstraction, upstream model resolution, and independent quota-group mapping.
 *
 * Public naming convention:
 *   - Google Gemini models are abstracted to clean base IDs: `gemini-4-neon`, `gemini-3.8-flash`
 *   - Non-Gemini Antigravity-derived models use platform-specific prefixes:
 *     Claude models use `anti-` (`anti-claude-sonnet-4-6`), while OpenAI OSS models
 *     use `ag-` (`ag-gpt-oss-120b-medium`).
 *   - Native Anthropic (`claude-*`) and OpenAI (`gpt-*`) models are never hijacked on `all` keys.
 */

export const ANTIGRAVITY_PREFIX = 'ag-'
export const ANTIGRAVITY_CLAUDE_PREFIX = 'anti-'
export const ANTIGRAVITY_PROVIDERS = new Set(['google', 'anthropic', 'openai'])
export const ANTIGRAVITY_QUOTA_GROUPS = new Set(['gemini', 'gemini-argon-wtu', '3p'])
export const GEMINI_EFFORT_ORDER = Object.freeze(['minimal', 'low', 'medium', 'high', 'xhigh'])
export const GEMINI_KNOWN_PREVIEW_BASE_FALLBACKS = Object.freeze({
  'gemini-3-pro-preview': 'gemini-3-pro',
  'gemini-3.1-pro-preview': 'gemini-3.1-pro',
  'gemini-3-flash-preview': 'gemini-3-flash',
  'gemini-3.1-flash-lite-preview': 'gemini-3.1-flash-lite',
})
const GEMINI_REVERSE_PREVIEW_FALLBACKS = Object.freeze(
  Object.fromEntries(Object.entries(GEMINI_KNOWN_PREVIEW_BASE_FALLBACKS).map(([k, v]) => [v, k])),
)

const GEMINI_EFFORT_RANK = new Map(GEMINI_EFFORT_ORDER.map((effort, index) => [effort, index]))
const MODEL_SLUG_RE = /^[a-z0-9][a-z0-9._-]{0,99}$/
const BLOCKED_UPSTREAM_MODEL_RE = /(?:^tab_|(?:-disabled)$)/i
const GEMINI_MODEL_ALIASES = Object.freeze({
  'nano-banana-3': 'gemini-nano-banana-3',
  'nano-banana-2': 'gemini-3.1-flash-image',
})
const EFFORT_SUFFIX_RE = /-(minimal|low|medium|high|xhigh|extra-high|extra_high|max|ultra)$/i
const PAREN_EFFORT_RE = /\(([^()]+)\)$/
const GEMINI_PAREN_TIER_RE = /\((minimal|min|low|medium|med|high|xhigh|extra-high|extra_high|max|ultra)\)$/i

export function normalizeGeminiEffortToken(raw) {
  const s = String(raw || '')
    .trim()
    .toLowerCase()
    .replace(/^thinking_level_/, '')
  if (!s) return ''
  if (s === 'minimal' || s === 'min') return 'minimal'
  if (s === 'low') return 'low'
  if (s === 'medium' || s === 'med') return 'medium'
  if (s === 'high') return 'high'
  if (s === 'xhigh' || s === 'extra_high' || s === 'extra-high' || s === 'max' || s === 'ultra') return 'xhigh'
  return ''
}

function isDisabledEffortToken(raw) {
  const s = String(raw || '')
    .trim()
    .toLowerCase()
    .replace(/^thinking_level_/, '')
  return s === 'off' || s === 'none' || s === 'disabled' || s === '0'
}

export function effortFromThinkingBudget(budget) {
  const n = typeof budget === 'number' ? budget : Number(budget)
  if (!Number.isFinite(n)) return ''
  if (n === 0) return 'none'
  if (n < 0) return 'medium'
  if (n <= 1024) return 'minimal'
  if (n <= 4096) return 'low'
  if (n <= 12288) return 'medium'
  if (n <= 24576) return 'high'
  return 'xhigh'
}

export function thinkingBudgetFromEffort(effort, { minBudget = 0, maxBudget = 24576 } = {}) {
  const raw = String(effort || '')
    .trim()
    .toLowerCase()
    .replace(/^thinking_level_/, '')
  if (!raw || isDisabledEffortToken(raw)) return 0
  let rawBudget
  switch (raw) {
    case 'minimal':
    case 'min':
      rawBudget = 1024
      break
    case 'low':
      rawBudget = 4096
      break
    case 'medium':
    case 'med':
    case 'auto':
    case 'adaptive':
      rawBudget = 8192
      break
    case 'high':
      rawBudget = 16384
      break
    case 'xhigh':
    case 'extra_high':
    case 'extra-high':
    case 'max':
    case 'ultra':
      rawBudget = 24576
      break
    default:
      rawBudget = 8192
      break
  }
  const lo = Number.isFinite(minBudget) && minBudget > 0 ? Math.round(minBudget) : 0
  const hi = Number.isFinite(maxBudget) && maxBudget > 0 ? Math.round(maxBudget) : 24576
  return Math.max(lo, Math.min(hi, rawBudget))
}

export function normalizeInboundEffortSignal(raw) {
  if (typeof raw === 'number') return effortFromThinkingBudget(raw)
  const s = String(raw ?? '')
    .trim()
    .toLowerCase()
    .replace(/^thinking_level_/, '')
  if (!s) return ''
  if (isDisabledEffortToken(s)) return 'none'
  if (s === 'auto' || s === 'adaptive') return 'auto'
  if (s === 'max') return 'max'
  const named = normalizeGeminiEffortToken(s)
  if (named) return named
  if (/^-?\d+$/.test(s)) {
    return effortFromThinkingBudget(Number(s))
  }
  return ''
}

function normalizeTierToken(raw) {
  const s = String(raw || '')
    .trim()
    .toLowerCase()
    .replace(/^thinking_level_/, '')
  if (!s || isDisabledEffortToken(s) || s === 'auto' || s === 'adaptive') {
    return ''
  }
  const named = normalizeGeminiEffortToken(s)
  if (named) return named
  if (/^\d+$/.test(s)) {
    const mapped = effortFromThinkingBudget(Number(s))
    return mapped === 'none' ? '' : mapped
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

export function inferDefaultGoogleEfforts(baseId, thinkingMode) {
  const lower = String(baseId || '').toLowerCase()
  if (thinkingMode === 'none') return []
  if (thinkingMode === 'budget') {
    return /flash/i.test(lower) ? ['minimal', 'low', 'medium', 'high'] : ['low', 'medium', 'high']
  }
  if (/(?:hydrogen|neon)/i.test(lower)) return ['low', 'medium', 'high', 'xhigh']
  if (/^gemini-3(?:\.1)?-flash/i.test(lower)) return ['minimal', 'low', 'medium', 'high']
  return ['low', 'medium', 'high']
}

function clampEffortToAvailable(targetEffort, availableEfforts) {
  const sorted = sortEfforts(availableEfforts)
  if (!sorted.length) return ''
  const normalizedTarget = normalizeGeminiEffortToken(targetEffort) || targetEffort
  if (sorted.includes(normalizedTarget)) return normalizedTarget
  const targetIdx = GEMINI_EFFORT_RANK.get(normalizedTarget)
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

export function clampEffortToSupported(effort, supportedEfforts) {
  if (!Array.isArray(supportedEfforts) || !supportedEfforts.length) return ''
  const raw = String(effort || '')
    .trim()
    .toLowerCase()
    .replace(/^thinking_level_/, '')
  if (!raw || isDisabledEffortToken(raw)) return ''
  const lowerList = supportedEfforts.map((item) =>
    String(item || '')
      .trim()
      .toLowerCase(),
  )
  if (raw === 'max' && lowerList.includes('max')) return 'max'
  const recognized = normalizeGeminiEffortToken(raw)
  // Semantic `auto` / `adaptive` and any unrecognized/invalid effort string fall back to `medium` (clamped to nearest supported tier).
  return clampEffortToAvailable(recognized || 'medium', lowerList)
}

export function canonicalizeAntigravityClaudeSlug(rawId) {
  const s = String(rawId || '').trim()
  if (!s) return ''
  const lower = s.toLowerCase()
  const prefixLen = lower.startsWith(ANTIGRAVITY_CLAUDE_PREFIX)
    ? ANTIGRAVITY_CLAUDE_PREFIX.length
    : lower.startsWith(ANTIGRAVITY_PREFIX)
      ? ANTIGRAVITY_PREFIX.length
      : 0
  const core = prefixLen ? s.slice(prefixLen) : s
  if (!/^claude-/i.test(core)) return s
  const normalized = core.replace(/(\d)\.(\d)/g, '$1-$2')
  return prefixLen ? `${s.slice(0, prefixLen)}${normalized}` : normalized
}

export function isGoogleGeminiBase(modelId) {
  if (typeof modelId !== 'string') return false
  const stripped = modelId.trim().replace(/^models\//i, '')
  if (!stripped) return false
  return /^gemini-[a-z0-9]/i.test(stripped)
}

export function isAntigravityClaudeBase(modelId) {
  if (typeof modelId !== 'string') return false
  const stripped = modelId.trim().replace(/^models\//i, '')
  if (!stripped) return false
  return /^(?:anti-)?claude-[a-z0-9]/i.test(stripped)
}

function stripAntigravityClaudeTierAndThinking(coreSlug) {
  let work = canonicalizeAntigravityClaudeSlug(coreSlug)
  let effort = ''
  let isTiered = false

  const parenMatch = GEMINI_PAREN_TIER_RE.exec(work)
  if (parenMatch && parenMatch.index > 0) {
    const norm = normalizeGeminiEffortToken(parenMatch[1])
    if (norm) {
      work = work.slice(0, parenMatch.index)
      effort = norm
      isTiered = true
    }
  } else {
    const dashMatch = EFFORT_SUFFIX_RE.exec(work)
    if (dashMatch && dashMatch.index > 0) {
      const norm = normalizeGeminiEffortToken(dashMatch[1])
      if (norm) {
        work = work.slice(0, dashMatch.index)
        effort = norm
        isTiered = true
      }
    }
  }

  if (/-thinking$/i.test(work) && work.length > '-thinking'.length) {
    work = work.slice(0, -'-thinking'.length)
  }

  if (!isTiered) {
    const dashMatch = EFFORT_SUFFIX_RE.exec(work)
    if (dashMatch && dashMatch.index > 0) {
      const norm = normalizeGeminiEffortToken(dashMatch[1])
      if (norm) {
        work = work.slice(0, dashMatch.index)
        effort = norm
        isTiered = true
      }
    }
  }

  return { baseCore: work, effort, isTiered }
}

/**
 * Abstract a raw upstream model ID into its canonical base ID and implied thinking tier.
 * - Google `gemini-*` (with optional `models/` prefix) strips trailing effort suffixes
 *   (`-(minimal|low|medium|high|xhigh|max)` or `(minimal|low|medium|high|xhigh|max)`).
 * - Antigravity Claude `claude-*` / `ag-claude-*` folds dotted versions (`4.6` -> `4-6`),
 *   effort suffixes, and trailing `-thinking` into its canonical base ID.
 * - OpenAI 3P models (e.g. `ag-gpt-oss-120b-medium`) and Google capability tags
 *   (`-lite`, `-image`, `-preview`, `-exp`, `-pro`, `-flash`) are never stripped.
 */
export function abstractGeminiModelId(rawId, providerHint = null) {
  const raw = String(rawId || '').trim()
  if (!raw) {
    return { rawId: '', baseId: '', effort: '', isTiered: false, provider: 'google' }
  }
  const withoutModels = raw.replace(/^models\//i, '').trim()
  const lower = withoutModels.toLowerCase()
  const hasAntiPrefix = lower.startsWith(ANTIGRAVITY_CLAUDE_PREFIX)
  const hasAgPrefix = lower.startsWith(ANTIGRAVITY_PREFIX)
  const unprefixed = stripAntigravityPrefix(withoutModels)
  const provider = normalizeProvider(providerHint) || inferProviderFromSlug(unprefixed)
  if (provider === 'anthropic' && /^claude-[a-z0-9]/i.test(unprefixed)) {
    const { baseCore, effort, isTiered } = stripAntigravityClaudeTierAndThinking(unprefixed)
    const baseId = hasAntiPrefix
      ? `${ANTIGRAVITY_CLAUDE_PREFIX}${baseCore}`
      : hasAgPrefix
        ? `${ANTIGRAVITY_PREFIX}${baseCore}`
        : baseCore
    return {
      rawId: raw,
      baseId,
      effort,
      isTiered,
      provider: 'anthropic',
    }
  }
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
  work = canonicalizeAntigravityClaudeSlug(work)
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
    if (/-thinking$/i.test(base) && base.length > '-thinking'.length) {
      base = base.replace(/-thinking$/i, '')
      hadDecorations = true
    }
  }
  if (isAntigravityClaudeBase(base) && /-thinking$/i.test(base) && base.length > '-thinking'.length) {
    base = base.replace(/-thinking$/i, '')
    hadDecorations = true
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
  const lower = s.toLowerCase()
  if (lower.startsWith(ANTIGRAVITY_CLAUDE_PREFIX)) {
    const rest = s.slice(ANTIGRAVITY_CLAUDE_PREFIX.length)
    return /^claude-/i.test(rest) ? rest : s
  }
  if (lower.startsWith(ANTIGRAVITY_PREFIX)) {
    const rest = s.slice(ANTIGRAVITY_PREFIX.length)
    return /^claude-/i.test(rest) ? s : rest
  }
  return s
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

export function resolveGeminiModelAlias(rawId, { aliasMap = null } = {}) {
  const s = String(rawId || '').trim()
  if (!s) return ''
  const tail = s.includes('/') ? s.split('/').filter(Boolean).pop() || s : s
  const lower = tail.toLowerCase()
  // Real model namespaces retain their routing identity even if a panel alias collides.
  if (/^(?:gemini-|anti-claude-|ag-|claude-|gpt-|chatgpt-|codex|o[134](?:-|$))/i.test(tail)) return s
  if (aliasMap && typeof aliasMap === 'object' && Object.hasOwn(aliasMap, lower) && aliasMap[lower]) {
    const target = aliasMap[lower]
    return typeof target === 'string' ? target : target.effort ? `${target.id}-${target.effort}` : target.id
  }
  return Object.hasOwn(GEMINI_MODEL_ALIASES, lower) ? GEMINI_MODEL_ALIASES[lower] : s
}

/**
 * Whether `model` belongs to the Antigravity routing namespace for `all`-group keys.
 * Only `gemini-*`, `anti-claude-*`, `ag-*` (excluding legacy `ag-claude-*`), and known
 * Gemini aliases (`nano-banana-2`) match; bare `claude-*` / `gpt-*` stay on native VM pools.
 */
export function isAntigravityRoutedModel(model, { aliasMap = null } = {}) {
  if (typeof model !== 'string') return false
  const stripped = model.trim().split('/').filter(Boolean).pop() || ''
  const lower = resolveGeminiModelAlias(stripped, { aliasMap }).toLowerCase()
  if (lower.startsWith('ag-claude-') || lower.startsWith('antigravity-claude-')) return false
  return (
    lower.startsWith('gemini-') ||
    lower.startsWith('anti-claude-') ||
    lower.startsWith(ANTIGRAVITY_PREFIX) ||
    Object.hasOwn(GEMINI_MODEL_ALIASES, lower)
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
  } else if (provider === 'anthropic') {
    const folded = isAntigravityClaudeBase(base)
      ? abstractGeminiModelId(base, 'anthropic').baseId
      : canonicalizeAntigravityClaudeSlug(base)
    public_id = folded.toLowerCase().startsWith(ANTIGRAVITY_CLAUDE_PREFIX)
      ? folded
      : `${ANTIGRAVITY_CLAUDE_PREFIX}${folded.replace(/^ag-/i, '')}`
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
 * - Google `gemini-*` and Antigravity Claude `claude-*` tiered/thinking variants
 *   are folded into clean base entries (`gemini-4-neon`, `ag-claude-sonnet-4-6`,
 *   `ag-claude-opus-4-6`) with merged sorted `supported_efforts`.
 * - Other non-Google 3P models keep their `ag-` prefix and literal slug (`ag-gpt-oss-120b-medium`).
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
    const isClaude = classified.provider === 'anthropic' && isAntigravityClaudeBase(rawId)
    const abs = isGoogleGemini
      ? abstractGeminiModelId(rawId, 'google')
      : isClaude
        ? abstractGeminiModelId(stripAntigravityPrefix(rawId), 'anthropic')
        : null
    const publicId = classified.public_id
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

/**
 * Per-environment scheduler `model_allowlist` for Gemini nodes, keyed by environment id.
 *
 * Gemini nodes are registered with an empty `supported_models` (wildcard), so the Rust
 * scheduler used to place a `gemini-4-neon` / `gemini-4-carbon-high` request on an account
 * whose catalog has only `gemini-4-hydrogen-*` (Antigravity Starter / AI Pro trial). That
 * account's worker answers 404 "requested model tier '...' is unavailable in worker catalog"
 * and the attempt stops without trying another account.
 *
 * Only an environment whose catalog lacks a Google model that another environment serves
 * gets an allowlist: every usable raw id it lists (blocked `*-disabled` / `tab_*` slugs dropped), the public ids those collapse into, and the
 * aliases that resolve to them. Every other environment (and one with no catalog yet) stays
 * a wildcard, so model names the catalog does not spell (aliases, prefixes) keep routing
 * exactly as before; at worst they skip the restricted accounts.
 */
export function geminiEnvModelAllowlists(envs) {
  const perEnv = new Map()
  const googleUnion = new Set()
  for (const env of Array.isArray(envs) ? envs : []) {
    const id = String(env?.id ?? env?.env_id ?? env?.name ?? '').trim()
    if (!id) continue
    const raw = Array.isArray(env?.models) ? env.models : Array.isArray(env?.account?.models) ? env.account.models : []
    // Blocked slugs (`gemini-4-neon-disabled`, `tab_*`) never serve anything, and kin-scheduler's
    // prefix-safe allowlist match would read `gemini-4-neon-disabled` as covering `gemini-4-neon`.
    const models = [
      ...new Set(
        raw
          .filter((m) => typeof m === 'string' && m.trim())
          .map((m) => m.trim())
          .filter((m) => !isBlockedUpstreamGeminiModel(m)),
      ),
    ]
    if (!models.length) continue
    const collapsed = collapseAntigravityModels(models, { catalogIndex: indexAccountModelCatalog(env?.account) })
    const googlePublic = new Set()
    for (const entry of collapsed) {
      if (entry.provider === 'google') {
        googlePublic.add(entry.publicId.toLowerCase())
        googleUnion.add(entry.publicId.toLowerCase())
      }
    }
    perEnv.set(id, { models, collapsed, googlePublic })
  }
  const out = new Map()
  for (const [id, { models, collapsed, googlePublic }] of perEnv) {
    let complete = true
    for (const publicId of googleUnion) {
      if (!googlePublic.has(publicId)) {
        complete = false
        break
      }
    }
    if (complete) continue
    const allow = new Set(models)
    for (const entry of collapsed) allow.add(entry.publicId)
    for (const [alias, target] of Object.entries(GEMINI_MODEL_ALIASES)) {
      if (allow.has(target)) allow.add(alias)
    }
    out.set(id, [...allow])
  }
  return out
}

function parseInboundRequestModel(rawRequested, aliasMap = null) {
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
    const stem = work.slice(0, pm.index).trim()
    const token = pm[1].trim()
    if (isDisabledEffortToken(token)) {
      parenDisabled = true
      work = stem
    } else {
      const parsed = normalizeTierToken(token)
      if (parsed) {
        parenEffort = parsed
        work = stem
      } else if (
        /^(?:auto|adaptive|-1)$/i.test(token) ||
        isGoogleGeminiBase(stem) ||
        isGoogleGeminiBase(resolveGeminiModelAlias(stem, { aliasMap }))
      ) {
        // Strip explicit `(auto)`/`(adaptive)` or invalid parenthesized effort on Google Gemini models -> semantic `auto` fallback.
        work = stem
      }
    }
  }
  work = resolveGeminiModelAlias(work, { aliasMap })
  return { raw, work, parenEffort, parenDisabled }
}

function inferDefaultClaudeEfforts(baseId) {
  const lower = String(baseId || '').toLowerCase()
  if (/haiku/i.test(lower)) return []
  if (/opus/i.test(lower)) return ['low', 'medium', 'high', 'xhigh']
  return ['low', 'medium', 'high']
}

function resolveBucketCandidate(
  bucket,
  {
    publicId,
    modelTiers = [],
    explicitEffort = '',
    isDisabled = false,
    normDefaultEffort = '',
    preferThinkingHit = false,
  } = {},
) {
  const availableTiers = sortEfforts([...bucket.tieredByEffort.keys()])

  if (availableTiers.length > 0) {
    const lowestTier = availableTiers[0]
    let resolvedExplicit = explicitEffort
    const allowedTiers = sortEfforts([...modelTiers, ...availableTiers])
    // Normalize levels absent from the model's capability table, never levels merely absent on this account.
    if (resolvedExplicit && allowedTiers.length && !allowedTiers.includes(resolvedExplicit)) {
      resolvedExplicit = clampEffortToAvailable(resolvedExplicit, allowedTiers)
    }

    if (resolvedExplicit) {
      const tierHit = bucket.tieredByEffort.get(resolvedExplicit)
      if (!tierHit) return null
      return {
        publicId,
        upstreamModel: tierHit.id,
        provider: tierHit.provider,
        owned_by: tierHit.owned_by,
        quotaGroup: tierHit.quota_group,
        resolvedEffort: isDisabled ? 'off' : resolvedExplicit,
        supportedEfforts: availableTiers,
        upstreamIsTiered: true,
      }
    }

    if (isDisabled || normDefaultEffort === 'off') {
      if (bucket.bareHit) {
        return {
          publicId,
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
        publicId,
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
      publicId,
      upstreamModel: tierHit.id,
      provider: tierHit.provider,
      owned_by: tierHit.owned_by,
      quotaGroup: tierHit.quota_group,
      resolvedEffort: targetTier,
      supportedEfforts: availableTiers,
      upstreamIsTiered: true,
    }
  }

  // Account exposes ONLY untiered slug(s) for this base ID.
  const offRequested = isDisabled || normDefaultEffort === 'off'
  const hit = offRequested
    ? bucket.bareHit || bucket.thinkingHit
    : preferThinkingHit
      ? bucket.thinkingHit || bucket.bareHit
      : bucket.bareHit || bucket.thinkingHit
  if (!hit) return null
  const resolvedEffort = isDisabled
    ? 'off'
    : explicitEffort || (normDefaultEffort && normDefaultEffort !== 'auto' ? normDefaultEffort : '')
  return {
    publicId,
    upstreamModel: hit.id,
    provider: hit.provider,
    owned_by: hit.owned_by,
    quotaGroup: hit.quota_group,
    resolvedEffort,
    supportedEfforts: [],
    upstreamIsTiered: false,
  }
}

/**
 * Resolve a client-requested model ID against an account's raw discovered upstream model slugs.
 *
 * - Google Gemini models (`gemini-*`, `gemini-4-neon-high`, `gemini-4-neon(high)`) always
 *   return clean base `publicId` while selecting the best upstream slug according to
 *   `thinkingDisabled` > `requestedEffort` / implied effort > `defaultEffort` > lowest tier.
 * - Antigravity Claude models (`ag-claude-opus-4-6`, `ag-claude-sonnet-4-6`, `ag-claude-haiku-4-5`)
 *   preserve `ag-` and fold `-thinking` / `-tier` / dotted forms to clean base `publicId`.
 * - Other non-Google 3P models (`ag-gpt-oss-120b-medium`) preserve `ag-*`.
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
    aliasMap = null,
  } = {},
) {
  if (typeof requestedId !== 'string' || !requestedId.trim()) return null
  if (isBlockedUpstreamGeminiModel(requestedId)) return null
  if (!Array.isArray(availableRawModels) || !availableRawModels.length) return null

  const rawByLower = new Map()
  const publicByLower = new Map()
  const googleBuckets = new Map()
  const claudeBuckets = new Map()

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
          thinkingHit: null,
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
    } else if (classified.provider === 'anthropic' && isAntigravityClaudeBase(raw)) {
      const abs = abstractGeminiModelId(stripAntigravityPrefix(raw), 'anthropic')
      const baseKey = abs.baseId.toLowerCase()
      let bucket = claudeBuckets.get(baseKey)
      if (!bucket) {
        bucket = {
          baseId: abs.baseId,
          publicId: classified.public_id,
          bareHit: null,
          thinkingHit: null,
          tieredByEffort: new Map(),
        }
        claudeBuckets.set(baseKey, bucket)
      }
      if (abs.isTiered && abs.effort) {
        if (!bucket.tieredByEffort.has(abs.effort)) {
          bucket.tieredByEffort.set(abs.effort, classified)
        }
      } else if (/-thinking(?:$|[-()])/i.test(raw)) {
        if (!bucket.thinkingHit) bucket.thinkingHit = classified
      } else if (!bucket.bareHit) {
        bucket.bareHit = classified
      }
    }
  }

  const parsed = parseInboundRequestModel(requestedId, aliasMap)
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
    const explicitEffort = impliedEffort || optExplicitEffort
    return resolveBucketCandidate(bucket, {
      publicId: bucket.baseId,
      modelTiers: inferDefaultGoogleEfforts(bucket.baseId, 'level'),
      explicitEffort,
      isDisabled,
      normDefaultEffort,
    })
  }

  const tryResolveClaudeBucket = (candidateWork) => {
    if (!isAntigravityClaudeBase(candidateWork)) return null
    const unprefixedWork = stripAntigravityPrefix(candidateWork)
    const abs = abstractGeminiModelId(unprefixedWork, 'anthropic')
    const baseKey = abs.baseId.toLowerCase()
    const bucket = claudeBuckets.get(baseKey)
    if (!bucket) return null
    const impliedEffort = parsed.parenEffort || abs.effort
    const explicitEffort = impliedEffort || optExplicitEffort
    const hadThinkingSuffix = /-thinking(?:$|[-()])/i.test(unprefixedWork)
    return resolveBucketCandidate(bucket, {
      publicId: bucket.publicId,
      modelTiers: inferDefaultClaudeEfforts(bucket.baseId),
      explicitEffort,
      isDisabled,
      normDefaultEffort,
      preferThinkingHit:
        hadThinkingSuffix || Boolean(explicitEffort) || Boolean(normDefaultEffort && normDefaultEffort !== 'off'),
    })
  }

  const tryResolveGoogleWithPreviewFallback = (candidate) => {
    const direct = tryResolveGoogleBucket(candidate)
    if (direct) return direct
    if (!isGoogleGeminiBase(candidate)) return null
    const strippedDecor = candidate.replace(/-latest$/i, '').replace(/-thinking$/i, '')
    if (strippedDecor !== candidate) {
      const decorHit = tryResolveGoogleBucket(strippedDecor)
      if (decorHit) return decorHit
    }
    const abs = abstractGeminiModelId(strippedDecor, 'google')
    const baseLower = abs.baseId.toLowerCase()
    const altBase =
      GEMINI_KNOWN_PREVIEW_BASE_FALLBACKS[baseLower] || GEMINI_REVERSE_PREVIEW_FALLBACKS[baseLower] || null
    if (altBase) {
      return tryResolveGoogleBucket(altBase, abs.effort)
    }
    return null
  }

  const directGoogle = tryResolveGoogleWithPreviewFallback(parsed.work)
  if (directGoogle) return directGoogle
  if (isGoogleGeminiBase(parsed.work)) return null

  const workCanonical = canonicalizeAntigravityClaudeSlug(parsed.work)
  const candidateWorks =
    workCanonical && workCanonical.toLowerCase() !== parsed.work.toLowerCase()
      ? [parsed.work, workCanonical]
      : [parsed.work]

  const nonTieredResolvedEffort = isDisabled
    ? 'off'
    : optExplicitEffort ||
      parsed.parenEffort ||
      (normDefaultEffort && normDefaultEffort !== 'auto' ? normDefaultEffort : '')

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

  for (const candidate of candidateWorks) {
    const candLower = candidate.toLowerCase()

    // Legacy `ag-claude-*` / `antigravity-claude-*` is strictly rejected.
    if (candLower.startsWith('ag-claude-') || candLower.startsWith('antigravity-claude-')) {
      return null
    }

    // Explicit `anti-claude-*` prefix stripped to resolve Antigravity Claude models.
    if (candLower.startsWith(ANTIGRAVITY_CLAUDE_PREFIX)) {
      const stripped = candidate.slice(ANTIGRAVITY_CLAUDE_PREFIX.length)
      if (/^claude-/i.test(stripped)) {
        const antiClaude = tryResolveClaudeBucket(stripped)
        if (antiClaude) return antiClaude
      }
      const publicHit = publicByLower.get(candLower)
      if (publicHit) return formatNonTieredHit(publicHit)
    }

    // Explicit `ag-` prefix stripped to match Google or OpenAI/other non-Claude 3P slugs.
    if (candLower.startsWith(ANTIGRAVITY_PREFIX)) {
      const stripped = candidate.slice(ANTIGRAVITY_PREFIX.length)
      const agGoogle = tryResolveGoogleWithPreviewFallback(stripped)
      if (agGoogle) return agGoogle
      const publicHit = publicByLower.get(candLower)
      if (publicHit) return formatNonTieredHit(publicHit)
      const rawHit = rawByLower.get(stripped.toLowerCase())
      if (rawHit && rawHit.provider !== 'anthropic') return formatNonTieredHit(rawHit)
    }

    // Google non-gemini-* public aliases (`nano-banana-2` -> `gemini-3.1-flash-image`).
    const publicHit = publicByLower.get(candLower)
    if (publicHit && publicHit.provider === 'google') {
      return formatNonTieredHit(publicHit)
    }

    // Dedicated `gemini` key backward compatibility for bare non-Claude 3P slugs (never bare `claude-*`).
    if (allowUnprefixedNonGemini && !/^claude-/i.test(candLower)) {
      const rawHit = rawByLower.get(candLower)
      if (rawHit && rawHit.provider !== 'anthropic') return formatNonTieredHit(rawHit)
    }
  }

  return null
}
