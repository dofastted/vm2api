/**
 * Google / Antigravity model catalog and default thinking policy (SSOT, Policy v6).
 * Persisted in settings key "gemini_model_policy" — isolated from Claude
 * `model_policy` and OpenAI `gpt_model_policy`.
 *
 * Scope: Google Gemini series (`gemini-*`) and Antigravity 3P models (`anti-claude-*`, `ag-gpt-*`).
 * Stored policy entries are folded to clean base model IDs;
 * default thinking effort is `medium` when available, otherwise the lowest discovered tier, unless disabled/pinned.
 */
import { SettingsRepo } from '../db/repos/settings-repo.mjs'
import {
  ANTIGRAVITY_CLAUDE_PREFIX,
  ANTIGRAVITY_PREFIX,
  abstractGeminiModelId,
  canonicalizeAntigravityClaudeSlug,
  clampEffortToSupported,
  effortFromThinkingBudget,
  isAntigravityClaudeBase,
  isGoogleGeminiBase,
  inferDefaultGoogleEfforts,
  lowestEffortFromTiers,
  normalizeGeminiEffortToken,
  normalizeInboundEffortSignal,
  resolveGeminiModelAlias,
  sortEfforts,
  stripAntigravityPrefix,
  thinkingBudgetFromEffort,
} from '../gemini/model-catalog.mjs'
import { buildAnthropicParityModelEntry, formatAnthropicParityCapabilities } from './models.mjs'

export {
  canonicalizeAntigravityClaudeSlug,
  clampEffortToSupported,
  effortFromThinkingBudget,
  normalizeGeminiEffortToken,
  normalizeInboundEffortSignal,
  thinkingBudgetFromEffort,
}

const SETTINGS_KEY = 'gemini_model_policy'

export const GEMINI_SEED_VERSION = 7
export const DEFAULT_GEMINI_EFFORT = 'medium'
export const GEMINI_EFFORT_VALUES = Object.freeze(['off', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max'])
const GEMINI_EFFORT_SET = new Set(GEMINI_EFFORT_VALUES)

export const ANTIGRAVITY_INLINE_IMAGE_MIMES = Object.freeze(['image/png', 'image/jpeg', 'image/webp', 'image/gif'])
const ANTIGRAVITY_IMAGE_MIME_SET = new Set(ANTIGRAVITY_INLINE_IMAGE_MIMES)
export const DIRECT_GEMINI_INLINE_EXACT_MIMES = Object.freeze(['application/pdf'])
export const DIRECT_GEMINI_INLINE_MEDIA_PREFIXES = Object.freeze(['image/', 'audio/', 'video/'])
export const INLINE_TEXT_APPLICATION_MIMES = Object.freeze([
  'application/json',
  'application/ld+json',
  'application/problem+json',
  'application/vnd.api+json',
  'application/jsonl',
  'application/x-jsonl',
  'application/ndjson',
  'application/x-ndjson',
  'application/xml',
  'application/xhtml+xml',
  'application/rss+xml',
  'application/atom+xml',
  'application/yaml',
  'application/x-yaml',
  'application/toml',
  'application/x-toml',
  'application/javascript',
  'application/x-javascript',
  'application/ecmascript',
  'application/typescript',
  'application/x-typescript',
  'application/sql',
  'application/graphql',
  'application/x-sh',
  'application/x-shellscript',
  'application/csv',
  'application/x-csv',
  'application/x-www-form-urlencoded',
])
const INLINE_TEXT_APP_SET = new Set(INLINE_TEXT_APPLICATION_MIMES)

export const GEMINI_IMAGE_ASPECT_RATIOS = Object.freeze([
  '1:1',
  '2:3',
  '3:2',
  '3:4',
  '4:3',
  '4:5',
  '5:4',
  '9:16',
  '16:9',
  '21:9',
  '1:4',
  '4:1',
  '1:8',
  '8:1',
])
export const GEMINI_IMAGE_SIZES = Object.freeze(['1K', '2K', '4K'])
export const GEMINI_FUNCTION_CALLING_MODES = Object.freeze(['AUTO', 'NONE', 'ANY', 'VALIDATED'])
export const ANTIGRAVITY_ALLOWED_TOOL_CHOICE_TYPES = Object.freeze([
  'auto',
  'none',
  'required',
  'any',
  'tool',
  'function',
  'custom',
])
export const ANTIGRAVITY_ALLOWED_SERVER_TOOLS = Object.freeze(['googleSearch', 'googleSearchRetrieval'])
export const ANTIGRAVITY_WIRE_SERVER_TOOLS = Object.freeze(['googleSearch', 'googleSearchRetrieval', 'urlContext'])
export const DIRECT_GEMINI_ALLOWED_SERVER_TOOLS = Object.freeze([
  'googleSearch',
  'googleSearchRetrieval',
  'urlContext',
  'codeExecution',
  'googleMaps',
  'fileSearch',
  'enterpriseWebSearch',
  'computerUse',
  'retrieval',
])

export function normalizeGeminiMediaMime(mimeType) {
  const normalized = String(mimeType || '')
    .trim()
    .toLowerCase()
    .split(';')[0]
    .trim()
  return normalized === 'image/jpg' ? 'image/jpeg' : normalized
}

/**
 * Canonicalize RFC 4648 base64 (standard or URL-safe, optional whitespace, optional `=` padding)
 * into strict padded standard base64 accepted by `agy` (`base64.StdEncoding`).
 * Returns `null` when invalid or mixing standard (`+`/`/`) and URL-safe (`-`/`_`) alphabets.
 */
export function canonicalizeInlineBase64(raw) {
  if (typeof raw !== 'string') return null
  const compact = /\s/.test(raw) ? raw.replace(/\s+/g, '') : raw
  if (!compact) return null
  const noPad = compact.replace(/=+$/, '')
  const padLen = compact.length - noPad.length
  if (padLen > 2 || !noPad || noPad.length % 4 === 1) return null
  if (padLen > 0 && compact.length % 4 !== 0) return null
  const hasStd = /[+/]/.test(noPad)
  const hasUrl = /[-_]/.test(noPad)
  if (hasStd && hasUrl) return null
  if (!/^[A-Za-z0-9+/_-]+$/.test(noPad)) return null
  const std = hasUrl ? noPad.replaceAll('-', '+').replaceAll('_', '/') : noPad
  const rem = std.length % 4
  return rem === 0 ? std : std + '='.repeat(4 - rem)
}

/**
 * Parse a `data:` URL (leading/trailing whitespace and case-insensitive `DATA:` / `;BASE64` allowed),
 * stripping MIME `;param` attributes, aliasing `image/jpg` -> `image/jpeg`, and canonicalizing base64.
 */
export function parseInlineDataUrl(rawUrl) {
  if (typeof rawUrl !== 'string') return null
  const trimmed = rawUrl.trim()
  if (!/^data:/i.test(trimmed)) return null
  const commaIdx = trimmed.indexOf(',')
  if (commaIdx < 0) return null
  const meta = trimmed.slice(5, commaIdx)
  const payload = trimmed.slice(commaIdx + 1)
  const tokens = meta
    .split(';')
    .map((t) => t.trim())
    .filter(Boolean)
  const isBase64 = tokens.length > 0 && tokens[tokens.length - 1].toLowerCase() === 'base64'
  const firstToken = isBase64 ? (tokens.length > 1 ? tokens[0] : '') : tokens[0] || ''
  const rawMime = firstToken.includes('/') ? firstToken : ''
  const mimeType = rawMime ? normalizeGeminiMediaMime(rawMime) : 'application/octet-stream'
  if (isBase64) {
    const canonical = canonicalizeInlineBase64(payload)
    return {
      mimeType,
      data: canonical ?? payload,
      validBase64: canonical !== null,
      isBase64: true,
    }
  }
  try {
    return {
      mimeType,
      data: Buffer.from(decodeURIComponent(payload), 'utf8').toString('base64'),
      validBase64: true,
      isBase64: false,
    }
  } catch {
    return null
  }
}

export function isDecodableInlineTextMime(mimeType) {
  const m = normalizeGeminiMediaMime(mimeType)
  if (!m) return false
  if (m.startsWith('text/')) return true
  if (INLINE_TEXT_APP_SET.has(m)) return true
  if (m.startsWith('application/') && (m.endsWith('+json') || m.endsWith('+xml') || m.endsWith('+yaml'))) {
    return true
  }
  return false
}

export function isSupportedGeminiInlineBinaryMime(mimeType, { target = 'gemini' } = {}) {
  const m = normalizeGeminiMediaMime(mimeType)
  if (!m) return false
  if (target === 'antigravity') return ANTIGRAVITY_IMAGE_MIME_SET.has(m)
  if (m === 'application/pdf') return true
  return m.startsWith('image/') || m.startsWith('audio/') || m.startsWith('video/')
}

export function classifyGeminiInlineMediaMime(mimeType, { target = 'gemini' } = {}) {
  const mime = normalizeGeminiMediaMime(mimeType)
  if (!mime) {
    return { mime: '', kind: 'unsupported', supportedAsBinary: false, decodableAsText: false }
  }
  if (target === 'antigravity') {
    if (ANTIGRAVITY_IMAGE_MIME_SET.has(mime)) {
      return { mime, kind: 'native_image', supportedAsBinary: true, decodableAsText: false }
    }
    if (isDecodableInlineTextMime(mime)) {
      return { mime, kind: 'decodable_text', supportedAsBinary: false, decodableAsText: true }
    }
    return { mime, kind: 'unsupported', supportedAsBinary: false, decodableAsText: false }
  }
  if (mime.startsWith('image/')) {
    return { mime, kind: 'native_image', supportedAsBinary: true, decodableAsText: false }
  }
  if (mime === 'application/pdf' || mime.startsWith('audio/') || mime.startsWith('video/')) {
    return { mime, kind: 'native_binary', supportedAsBinary: true, decodableAsText: false }
  }
  if (isDecodableInlineTextMime(mime)) {
    return { mime, kind: 'decodable_text', supportedAsBinary: false, decodableAsText: true }
  }
  return { mime, kind: 'unsupported', supportedAsBinary: false, decodableAsText: false }
}

const GEMINI_MODEL_RE = /^gemini-[a-z0-9][a-z0-9._-]{0,95}$/i
const GEMINI_NON_CHAT_RE = /(?:^|[-_])(embedding|aqa|tts|live|audio|robotics|computer-use|imagen|veo)(?:$|[-_])/i
const GEMINI_BLOCKED_UPSTREAM_RE = /(?:^tab_|(?:-disabled)$)/i
const GEMINI_DEFAULT_SUPPORTED_4_RE = /^gemini-4-(?:neon|hydrogen|argon|carbon)(?:-(?:low|medium|high|xhigh))?$/i
const GEMINI_DEFAULT_SUPPORTED_3_FLASH_RE = /^gemini-3\.(?:6|7|8)-flash(?:-(?:minimal|low|medium|high))?$/i
const GEMINI_DEFAULT_SUPPORTED_31_PRO_RE = /^gemini-3\.1-pro(?:-(?:low|medium|high))?$/i
const AG_DEFAULT_SUPPORTED_CLAUDE_RE =
  /^anti-claude-(?:opus-4[-.]6|sonnet-4[-.]6|haiku-4[-.]5)(?:-thinking)?(?:-(?:minimal|low|medium|high|xhigh|extra-high|extra_high|max))?$/i
const AG_DEFAULT_SUPPORTED_GPT_OSS_RE = /^ag-gpt-oss-120b-medium$/i
const THIRD_PARTY_SERIES_RE =
  /^(?:(?:anti-)?claude-[a-z0-9][a-z0-9._-]{0,95}|(?:ag-)?(?:gpt-|chatgpt-|codex-|o[1-9](?:-|$))[a-z0-9._-]{0,95})$/i
const GEMINI_NANO_BANANA_3_IDS = new Set(['gemini-nano-banana-3', 'nano-banana-3'])
const GEMINI_NANO_BANANA_2_IDS = new Set(['gemini-3.1-flash-image', 'nano-banana-2'])
const GEMINI_VARIANT_SUFFIX_RE = /-(?:thinking|minimal|low|medium|high|xhigh|extra-high|max|ultra|latest)$/i
const GEMINI_PREVIEW_SUFFIX_RE = /-preview(?:-\d{2}-\d{2})?$/i
const MODEL_PAREN_EFFORT_RE = /\(([^()]+)\)$/
const MODEL_TIER_SUFFIX_RE = /-(minimal|low|medium|high|xhigh|extra-high|max|ultra)$/i

function normalizeImpliedEffortToken(raw) {
  const s = String(raw || '')
    .trim()
    .toLowerCase()
  if (!s) return null
  if (s === 'none' || s === 'off' || s === 'disabled' || s === '0') return 'none'
  if (s === 'minimal') return 'minimal'
  if (s === 'low') return 'low'
  if (s === 'medium' || s === 'med' || s === 'auto' || s === 'adaptive') return 'medium'
  if (s === 'high') return 'high'
  if (s === 'xhigh' || s === 'extra_high' || s === 'extra-high' || s === 'max' || s === 'ultra') return 'xhigh'
  if (/^\d+$/.test(s)) {
    const budget = Number(s)
    if (budget === 0) return 'none'
    if (budget <= 1024) return 'minimal'
    if (budget <= 4096) return 'low'
    if (budget <= 12288) return 'medium'
    if (budget <= 24576) return 'high'
    return 'xhigh'
  }
  return null
}

export function extractImpliedModelEffort(raw) {
  let s = String(raw || '').trim()
  if (!s) return null
  s = (s.split('/').filter(Boolean).pop() || s).replace(/^models\//i, '').trim()
  s = s.replace(/\[1m\]$/i, '')
  const parenMatch = MODEL_PAREN_EFFORT_RE.exec(s)
  if (parenMatch) {
    const parsed = normalizeImpliedEffortToken(parenMatch[1])
    if (parsed) return parsed
    s = s.slice(0, parenMatch.index)
  }
  s = s.replace(/-latest$/i, '').replace(/-thinking$/i, '')
  const tierMatch = MODEL_TIER_SUFFIX_RE.exec(s)
  if (tierMatch) {
    return normalizeImpliedEffortToken(tierMatch[1])
  }
  return null
}

const CAP_GEMINI = Object.freeze({
  context_window: 1_000_000,
  supports_1m: true,
  thinking_mode: 'level',
  supports_thinking: true,
  supports_adaptive: false,
  requires_adaptive: false,
  supports_interleaved: false,
  supports_effort: true,
  supports_context_management: false,
})

function bareModelId(raw) {
  const s = String(raw || '').trim()
  if (!s) return ''
  let bare = (s.split('/').filter(Boolean).pop() || s).replace(/^models\//i, '').trim()
  bare = bare.replace(/\[1m\]$/i, '')
  const parenMatch = MODEL_PAREN_EFFORT_RE.exec(bare)
  if (parenMatch && normalizeImpliedEffortToken(parenMatch[1])) {
    bare = bare.slice(0, parenMatch.index)
  }
  return bare.trim()
}

function isBlockedUpstreamId(raw) {
  const bare = bareModelId(raw)
  if (!bare) return false
  const stripped = stripAntigravityPrefix(bare)
  return GEMINI_BLOCKED_UPSTREAM_RE.test(bare) || GEMINI_BLOCKED_UPSTREAM_RE.test(stripped)
}

export function isGeminiSeriesId(id) {
  const bare = bareModelId(id)
  if (!bare) return false
  if (bare.endsWith('-') || bare.endsWith('.')) return false
  return GEMINI_MODEL_RE.test(bare)
}

export function isAntigravityThirdPartyId(id) {
  const raw = String(id || '').trim()
  if (raw.includes('/') && !/^(?:publishers\/[^/]+\/)?models\//i.test(raw)) return false
  const bare = bareModelId(raw)
  if (!bare || isBlockedUpstreamId(bare)) return false
  if (/^(?:ag|antigravity)-claude-/i.test(bare)) return false
  if (bare.endsWith('-') || bare.endsWith('.')) return false
  return THIRD_PARTY_SERIES_RE.test(bare)
}

export function isAntigravityPolicyModelId(id) {
  const bare = bareModelId(id)
  if (!bare || isBlockedUpstreamId(bare)) return false
  if (isGeminiSeriesId(bare)) return true
  if (/^(?:ag|antigravity)-claude-/i.test(bare)) return false
  return (/^anti-claude-/i.test(bare) || /^ag-/i.test(bare)) && isAntigravityThirdPartyId(bare)
}

export function canonicalGeminiPolicyId(rawId) {
  const bare = bareModelId(rawId)
  if (!bare || isBlockedUpstreamId(bare)) return ''
  if (isGoogleGeminiBase(bare)) return abstractGeminiModelId(bare, 'google').baseId
  if (GEMINI_NANO_BANANA_3_IDS.has(bare.toLowerCase())) return 'gemini-nano-banana-3'
  if (GEMINI_NANO_BANANA_2_IDS.has(bare.toLowerCase())) return 'gemini-3.1-flash-image'
  if (isGeminiSeriesId(bare)) return bare
  if (isAntigravityThirdPartyId(bare)) {
    const stripped = stripAntigravityPrefix(bare)
    if (isAntigravityClaudeBase(stripped)) {
      return `${ANTIGRAVITY_CLAUDE_PREFIX}${abstractGeminiModelId(stripped, 'anthropic').baseId}`
    }
    return bare.toLowerCase().startsWith(ANTIGRAVITY_PREFIX) ? bare : `${ANTIGRAVITY_PREFIX}${bare}`
  }
  return ''
}

export function isDefaultSupportedGeminiModel(modelId) {
  const bare = bareModelId(modelId).toLowerCase()
  if (!bare || isBlockedUpstreamId(bare)) return false
  if (GEMINI_NANO_BANANA_3_IDS.has(bare) || GEMINI_NANO_BANANA_2_IDS.has(bare)) return true
  return (
    GEMINI_DEFAULT_SUPPORTED_4_RE.test(bare) ||
    GEMINI_DEFAULT_SUPPORTED_3_FLASH_RE.test(bare) ||
    GEMINI_DEFAULT_SUPPORTED_31_PRO_RE.test(bare) ||
    AG_DEFAULT_SUPPORTED_CLAUDE_RE.test(bare) ||
    AG_DEFAULT_SUPPORTED_GPT_OSS_RE.test(bare)
  )
}

export function isSyncableGeminiCatalogId(id) {
  const raw = String(id || '').trim()
  if (raw.includes('/') && !/^(?:publishers\/[^/]+\/)?models\//i.test(raw)) return false
  const bare = bareModelId(raw)
  if (isBlockedUpstreamId(bare)) return false
  if (GEMINI_NON_CHAT_RE.test(bare)) return false
  if (isGeminiSeriesId(bare)) return true
  return isAntigravityThirdPartyId(raw)
}

export function normalizeGeminiDefaultEffort(value, fallback = DEFAULT_GEMINI_EFFORT) {
  if (value == null) return fallback
  const s = String(value).trim().toLowerCase()
  if (!s) return fallback
  return GEMINI_EFFORT_SET.has(s) ? s : fallback
}

export function preferredDefaultEffort(tiers) {
  const efforts = sortEfforts(tiers || [])
  if (efforts.includes('medium')) return 'medium'
  return lowestEffortFromTiers(efforts) || DEFAULT_GEMINI_EFFORT
}

function supportsGeminiModelThinking(modelId) {
  const lower = String(modelId || '')
    .trim()
    .toLowerCase()
  if (!lower) return false
  if (GEMINI_NON_CHAT_RE.test(lower)) return false
  if (/-image(?:$|-)/i.test(lower) || lower.includes('nano-banana')) return false
  if (/gemini-1[.-]/.test(lower)) return false
  if (/gemini-2\.0(?![0-9])/.test(lower) && !lower.includes('thinking')) return false
  return true
}

function stripVariantSuffixes(id) {
  let cur = String(id || '').trim()
  for (let i = 0; i < 3; i += 1) {
    const next = cur.replace(GEMINI_VARIANT_SUFFIX_RE, '').replace(GEMINI_PREVIEW_SUFFIX_RE, '')
    if (next === cur) break
    cur = next
  }
  return cur
}

function cleanAliases(list) {
  if (!Array.isArray(list)) return []
  const seen = new Set()
  const out = []
  for (const item of list) {
    const s = typeof item === 'string' ? item.trim() : ''
    if (!s) continue
    const lower = s.toLowerCase()
    if (seen.has(lower)) continue
    seen.add(lower)
    out.push(s)
  }
  return out
}

function policyModelProviderOf(id) {
  const core = stripAntigravityPrefix(String(id || '')).toLowerCase()
  if (core.startsWith('claude-')) return 'anthropic'
  if (/^(?:gpt-|chatgpt-|codex-|o[1-9](?:-|$))/.test(core)) return 'openai'
  return 'google'
}

function defaultCapabilitiesForPolicyModel(id) {
  const provider = policyModelProviderOf(id)
  if (provider === 'anthropic') {
    const core = stripAntigravityPrefix(String(id || '')).toLowerCase()
    const isHaiku = /haiku/i.test(core)
    const isOpus = /opus/i.test(core)
    const is46Plus = !isHaiku && /^claude-(?:sonnet|opus)-(?:4-[6-9]|[5-9])/i.test(core)
    const supportsEffort = !isHaiku && (is46Plus || /^claude-opus-4-5/i.test(core))
    return {
      context_window: 200_000,
      supports_1m: false,
      thinking_mode: is46Plus ? 'adaptive_or_enabled' : 'enabled_only',
      supports_thinking: true,
      supports_adaptive: is46Plus,
      requires_adaptive: false,
      supports_interleaved: true,
      supports_effort: supportsEffort,
      supports_context_management: !isHaiku,
      supported_efforts: supportsEffort
        ? isOpus
          ? ['low', 'medium', 'high', 'xhigh']
          : ['low', 'medium', 'high']
        : [],
    }
  }
  if (provider === 'openai') {
    return {
      context_window: 131_072,
      supports_1m: false,
      thinking_mode: 'effort_only',
      supports_thinking: true,
      supports_adaptive: false,
      requires_adaptive: false,
      supports_interleaved: false,
      supports_effort: true,
      supports_context_management: false,
      supported_efforts: ['low', 'medium', 'high'],
    }
  }
  return CAP_GEMINI
}

function entry(id, extra = {}) {
  const rawCaps = extra.capabilities && typeof extra.capabilities === 'object' ? extra.capabilities : {}
  const rawParams = extra.params && typeof extra.params === 'object' ? extra.params : {}
  const provider = policyModelProviderOf(id)
  const defaults = defaultCapabilitiesForPolicyModel(id)
  const mergedRawCaps = {
    ...defaults,
    ...rawCaps,
  }
  const supportsThinking =
    mergedRawCaps.supports_thinking !== false &&
    mergedRawCaps.thinking_mode !== 'none' &&
    supportsGeminiModelThinking(id)
  const supportsEffort = supportsThinking && mergedRawCaps.supports_effort !== false
  const supportedEfforts = supportsThinking && supportsEffort ? sortEfforts(mergedRawCaps.supported_efforts || []) : []
  const minEffort = supportsEffort ? lowestEffortFromTiers(supportedEfforts) : ''

  const defaultEffort =
    !supportsThinking || !supportsEffort
      ? 'off'
      : normalizeGeminiDefaultEffort(rawParams.default_effort, preferredDefaultEffort(supportedEfforts))
  const pinned = rawParams.default_effort_pinned === true || extra.default_effort_pinned === true
  const maxTokensDefault =
    Number(rawParams.max_tokens_default ?? rawParams.default_max_tokens ?? extra.default_max_tokens) || 16384
  const maxTokensCap = Number(rawParams.max_tokens_cap ?? extra.max_tokens_cap) || 65536

  const baseCaps = {
    ...mergedRawCaps,
    supports_thinking: supportsThinking,
    supports_effort: supportsEffort,
    thinking_mode: supportsThinking ? mergedRawCaps.thinking_mode || 'level' : 'none',
    supported_efforts: supportedEfforts,
    min_effort: minEffort,
  }
  const thinkingTypes =
    provider === 'anthropic'
      ? { adaptive: supportsThinking && baseCaps.supports_adaptive === true, enabled: supportsThinking }
      : provider === 'openai'
        ? { adaptive: false, enabled: supportsThinking }
        : { adaptive: supportsThinking, enabled: supportsThinking }
  const capabilities = formatAnthropicParityCapabilities(baseCaps, {
    supportedEfforts,
    defaultEffort,
    thinkingTypes,
  })
  const family = extra.family || (provider === 'anthropic' ? 'claude' : provider === 'openai' ? 'openai' : 'gemini')

  return {
    id,
    display_name: extra.display_name || extra.label || id,
    family,
    enabled: extra.enabled !== false,
    sort: Number.isFinite(Number(extra.sort)) ? Number(extra.sort) : 80,
    capabilities,
    params: {
      max_tokens_default: maxTokensDefault,
      max_tokens_cap: maxTokensCap,
      default_effort: defaultEffort,
      ...(pinned ? { default_effort_pinned: true } : {}),
    },
    aliases: cleanAliases(extra.aliases),
    effort_overrides: normalizeEffortOverrides(extra),
  }
}

export function seedGeminiPolicy() {
  const models = {}
  for (const [id, extra] of [
    [
      'gemini-4-neon',
      {
        display_name: 'Gemini 4 Neon',
        sort: 10,
        capabilities: { supported_efforts: ['low', 'medium', 'high', 'xhigh'] },
      },
    ],
    [
      'gemini-4-argon',
      {
        display_name: 'Gemini 4 Argon',
        sort: 12,
        capabilities: { supported_efforts: ['low', 'medium', 'high'] },
      },
    ],
    [
      'gemini-4-hydrogen',
      {
        display_name: 'Gemini 4 Hydrogen',
        sort: 14,
        capabilities: { supported_efforts: ['low', 'medium', 'high', 'xhigh'] },
      },
    ],
    [
      'gemini-4-carbon',
      {
        display_name: 'Gemini 4 Carbon',
        sort: 15,
        capabilities: { supported_efforts: ['low', 'medium', 'high'] },
      },
    ],
    [
      'gemini-3.8-flash',
      {
        display_name: 'Gemini 3.8 Flash',
        sort: 20,
        capabilities: { supported_efforts: ['low', 'medium', 'high'] },
      },
    ],
    [
      'gemini-3.7-flash',
      {
        display_name: 'Gemini 3.7 Flash',
        sort: 22,
        capabilities: { supported_efforts: ['low', 'medium', 'high'] },
      },
    ],
    [
      'gemini-3.6-flash',
      {
        display_name: 'Gemini 3.6 Flash',
        sort: 24,
        capabilities: { supported_efforts: ['low', 'medium', 'high'] },
      },
    ],
    [
      'gemini-3.1-pro',
      {
        display_name: 'Gemini 3.1 Pro',
        sort: 26,
        capabilities: { supported_efforts: ['low', 'medium', 'high'] },
      },
    ],
    [
      'gemini-nano-banana-3',
      {
        display_name: 'Nano Banana 3',
        sort: 29,
        aliases: ['nano-banana-3'],
        capabilities: {
          supports_thinking: false,
          supports_effort: false,
          thinking_mode: 'none',
          supported_efforts: [],
        },
        params: { default_effort: 'off' },
      },
    ],
    [
      'gemini-3.1-flash-image',
      {
        display_name: 'Nano Banana 2',
        sort: 30,
        aliases: ['nano-banana-2'],
        capabilities: {
          supports_thinking: false,
          supports_effort: false,
          thinking_mode: 'none',
          supported_efforts: [],
        },
        params: { default_effort: 'off' },
      },
    ],
    [
      'anti-claude-opus-4-6',
      {
        display_name: 'Claude Opus 4.6',
        family: 'claude',
        sort: 32,
        capabilities: { supported_efforts: ['low', 'medium', 'high', 'xhigh'] },
      },
    ],
    [
      'anti-claude-sonnet-4-6',
      {
        display_name: 'Claude Sonnet 4.6',
        family: 'claude',
        sort: 34,
        capabilities: { supported_efforts: ['low', 'medium', 'high'] },
      },
    ],
    [
      'anti-claude-haiku-4-5',
      {
        display_name: 'Claude Haiku 4.5',
        family: 'claude',
        sort: 36,
        capabilities: {
          thinking_mode: 'enabled_only',
          supports_thinking: true,
          supports_adaptive: false,
          supports_effort: false,
          supported_efforts: [],
        },
        params: { default_effort: 'off' },
      },
    ],
    [
      'ag-gpt-oss-120b-medium',
      {
        display_name: 'GPT-OSS 120B (Medium)',
        family: 'openai',
        sort: 38,
        capabilities: { supported_efforts: ['low', 'medium', 'high'] },
      },
    ],
    [
      'gemini-2.5-pro',
      {
        display_name: 'Gemini 2.5 Pro',
        sort: 50,
        enabled: false,
        capabilities: { thinking_mode: 'budget', supported_efforts: ['low', 'medium', 'high'] },
      },
    ],
    [
      'gemini-2.5-flash',
      {
        display_name: 'Gemini 2.5 Flash',
        sort: 52,
        enabled: false,
        capabilities: { thinking_mode: 'budget', supported_efforts: ['minimal', 'low', 'medium', 'high'] },
      },
    ],
    [
      'gemini-2.5-flash-lite',
      {
        display_name: 'Gemini 2.5 Flash Lite',
        sort: 54,
        enabled: false,
        capabilities: { thinking_mode: 'budget', supported_efforts: ['minimal', 'low', 'medium', 'high'] },
      },
    ],
  ]) {
    models[id] = entry(id, extra)
  }
  return {
    version: 1,
    seed_version: GEMINI_SEED_VERSION,
    updated_at: new Date().toISOString(),
    source: 'seed',
    platform: 'google',
    allow_third_party_models: true,
    models,
  }
}

let policy = seedGeminiPolicy()
let loaded = false
let injectedSettings = null

export function setGeminiModelPolicyTestHooks(hooks = null) {
  injectedSettings = hooks?.settings ?? null
  loaded = false
  policy = seedGeminiPolicy()
}

function settingsRepo() {
  if (injectedSettings) return injectedSettings
  return new SettingsRepo()
}

function persist() {
  try {
    settingsRepo().set(SETTINGS_KEY, policy)
  } catch (e) {
    console.warn('[gemini-model-policy] persist failed', e?.message || e)
  }
}

function stripStaleNestedCaps(rawCaps) {
  if (!rawCaps || typeof rawCaps !== 'object') return {}
  const { thinking: _t, effort: _e, ...rest } = rawCaps
  return rest
}

function normalizeEffortOverrides(baseRow, tieredRows = []) {
  const out = {}
  for (const [rawEffort, row] of Object.entries(baseRow?.effort_overrides || {})) {
    const effort = normalizeGeminiEffortToken(rawEffort)
    if (effort && row && typeof row === 'object') {
      out[effort] = { enabled: row.enabled !== false, aliases: cleanAliases(row.aliases) }
    }
  }
  for (const { effort, row } of tieredRows) {
    out[effort] = { enabled: row.enabled !== false, aliases: cleanAliases(row.aliases) }
  }
  return out
}

function normalizeStoredModels(rawModels, { mergeSeed = true, preserveSavedDefaults = false } = {}) {
  const seed = seedGeminiPolicy().models
  const out = {}
  if (mergeSeed) {
    for (const [id, row] of Object.entries(seed)) {
      out[id] = entry(id, row)
    }
  }
  if (!rawModels || typeof rawModels !== 'object') return out

  const grouped = new Map()
  for (const [rawId, row] of Object.entries(rawModels)) {
    if (!row || typeof row !== 'object') continue
    const bare = bareModelId(rawId)
    if (!bare || isBlockedUpstreamId(rawId) || isBlockedUpstreamId(bare)) continue
    const isGoogle = isGoogleGeminiBase(bare)
    const baseId = canonicalGeminiPolicyId(rawId)
    if (!baseId || !isAntigravityPolicyModelId(baseId) || isBlockedUpstreamId(baseId)) continue
    const abs = isGoogle
      ? abstractGeminiModelId(bare, 'google')
      : isAntigravityClaudeBase(bare)
        ? abstractGeminiModelId(stripAntigravityPrefix(bare), 'anthropic')
        : null
    const key = baseId.toLowerCase()
    let group = grouped.get(key)
    if (!group) {
      group = {
        id: out[baseId]?.id || seed[baseId]?.id || baseId,
        baseRow: null,
        tieredRows: [],
        efforts: [],
      }
      grouped.set(key, group)
    }
    if (abs?.isTiered && abs.effort) {
      group.efforts.push(abs.effort)
      group.tieredRows.push({ effort: abs.effort, row })
    } else if (!group.baseRow) {
      group.baseRow = row
    }
    if (Array.isArray(row.capabilities?.supported_efforts)) {
      group.efforts.push(...row.capabilities.supported_efforts)
    }
  }

  for (const group of grouped.values()) {
    const id = group.id
    const seedRow = seed[id] || seed[id.toLowerCase()] || null
    const base = out[id] || seedRow || null
    const primary = group.baseRow || group.tieredRows[0]?.row || {}
    const anyEnabled = group.baseRow
      ? group.baseRow.enabled !== false
      : group.tieredRows.some(({ row }) => row.enabled !== false)

    const mergedEfforts = sortEfforts([...(base?.capabilities?.supported_efforts || []), ...group.efforts])
    const baseCaps = stripStaleNestedCaps(base?.capabilities)
    const primaryCaps = stripStaleNestedCaps(primary.capabilities)
    const mergedParams = {
      ...(base?.params || {}),
      ...(primary.params || {}),
    }
    const pinned =
      (preserveSavedDefaults && Object.hasOwn(primary.params || {}, 'default_effort')) ||
      primary.params?.default_effort_pinned === true ||
      primary.default_effort_pinned === true ||
      base?.params?.default_effort_pinned === true
    if (pinned) mergedParams.default_effort_pinned = true

    const displayName =
      group.baseRow?.display_name || seedRow?.display_name || primary.display_name || base?.display_name || id

    const aliases =
      Array.isArray(group.baseRow?.aliases) && group.baseRow.aliases.length
        ? group.baseRow.aliases
        : group.baseRow
          ? base?.aliases || []
          : []

    const merged = entry(id, {
      ...(base || {}),
      ...primary,
      id,
      display_name: displayName,
      enabled: anyEnabled,
      capabilities: {
        ...baseCaps,
        ...primaryCaps,
        ...(mergedEfforts.length ? { supported_efforts: mergedEfforts } : {}),
      },
      params: mergedParams,
      aliases,
      effort_overrides: normalizeEffortOverrides(group.baseRow, group.tieredRows),
    })
    if (primary.catalog && typeof primary.catalog === 'object') {
      merged.catalog = primary.catalog
    } else if (base?.catalog && typeof base.catalog === 'object') {
      merged.catalog = base.catalog
    }
    out[id] = merged
  }
  return out
}

function migratePreferredDefaults(models) {
  for (const [id, row] of Object.entries(models)) {
    const caps = row.capabilities || {}
    const tiers = sortEfforts(caps.supported_efforts || [])
    const current = row.params?.default_effort
    const preferred = preferredDefaultEffort(tiers)
    if (
      row.enabled === false ||
      caps.supports_thinking === false ||
      caps.supports_effort === false ||
      !tiers.length ||
      current === 'off' ||
      current !== lowestEffortFromTiers(tiers) ||
      current === preferred
    ) {
      continue
    }
    // v4 pinned even automatically chosen defaults; retain that flag while repairing the value once.
    models[id] = {
      ...row,
      ...entry(id, { ...row, params: { ...row.params, default_effort: preferred } }),
    }
  }
}

function migrateLegacyAgClaudePolicyModels(rawModels) {
  if (!rawModels || typeof rawModels !== 'object') return {}
  const migrated = { ...rawModels }
  for (const [rawId, row] of Object.entries(rawModels)) {
    const trimmed = String(rawId || '').trim()
    if (!/^ag-claude-/i.test(trimmed)) continue
    const suffix = trimmed.slice('ag-claude-'.length)
    const nextId = `${ANTIGRAVITY_CLAUDE_PREFIX}claude-${suffix}`
    if (!Object.hasOwn(migrated, nextId) && row && typeof row === 'object') {
      migrated[nextId] = { ...row, id: nextId }
    }
    delete migrated[rawId]
  }
  return migrated
}

export function loadGeminiModelPolicy({ force = false } = {}) {
  if (loaded && !force) return structuredClone(policy)
  try {
    const stored = settingsRepo().get(SETTINGS_KEY, null)
    if (stored && typeof stored === 'object' && stored.models && typeof stored.models === 'object') {
      const storedSeedVersion = Number(stored.seed_version) || 0
      const needsMigration = storedSeedVersion < GEMINI_SEED_VERSION
      const rawStoredModels = storedSeedVersion < 6 ? migrateLegacyAgClaudePolicyModels(stored.models) : stored.models
      const isPanelSource = stored.source === 'panel'
      const isLegacySeedMigration = storedSeedVersion < 3
      const shouldMigrateDefaults = isLegacySeedMigration && !isPanelSource
      if (shouldMigrateDefaults) {
        const seed = seedGeminiPolicy()
        const normalized = normalizeStoredModels(rawStoredModels, {
          mergeSeed: true,
        })
        for (const [id, row] of Object.entries(normalized)) {
          row.enabled = isDefaultSupportedGeminiModel(id)
          const seedRow = seed.models[id]
          if (seedRow) {
            if (!row.aliases?.length && seedRow.aliases?.length) {
              row.aliases = [...seedRow.aliases]
            }
            if (id === 'gemini-3.1-flash-image' || id === 'gemini-nano-banana-3') {
              row.display_name = row.display_name || seedRow.display_name
              normalized[id] = entry(id, {
                ...row,
                capabilities: {
                  ...stripStaleNestedCaps(row.capabilities),
                  ...stripStaleNestedCaps(seedRow.capabilities),
                },
                params: { ...row.params, default_effort: seedRow.params.default_effort },
              })
            }
          }
        }
        if (storedSeedVersion < 5) migratePreferredDefaults(normalized)
        if (storedSeedVersion < 7 && !Object.hasOwn(normalized, 'gemini-nano-banana-3') && seed.models['gemini-nano-banana-3']) {
          normalized['gemini-nano-banana-3'] = entry('gemini-nano-banana-3', seed.models['gemini-nano-banana-3'])
        }
        policy = {
          ...seed,
          ...stored,
          platform: 'google',
          seed_version: GEMINI_SEED_VERSION,
          allow_third_party_models: true,
          models: normalized,
          updated_at: new Date().toISOString(),
        }
        policy.source = policy.source || 'settings'
        persist()
      } else if (needsMigration) {
        const seed = seedGeminiPolicy()
        const normalized = normalizeStoredModels(rawStoredModels, {
          mergeSeed: false,
          preserveSavedDefaults: storedSeedVersion < 4,
        })
        if (storedSeedVersion < 4) {
          for (const [id, seedRow] of Object.entries(seed.models)) {
            if (!Object.hasOwn(normalized, id) && isDefaultSupportedGeminiModel(id)) {
              normalized[id] = entry(id, seedRow)
            }
          }
        }
        if (storedSeedVersion < 5) migratePreferredDefaults(normalized)
        if (storedSeedVersion < 7 && !Object.hasOwn(normalized, 'gemini-nano-banana-3') && seed.models['gemini-nano-banana-3']) {
          normalized['gemini-nano-banana-3'] = entry('gemini-nano-banana-3', seed.models['gemini-nano-banana-3'])
        }
        policy = {
          ...seed,
          ...stored,
          platform: 'google',
          seed_version: GEMINI_SEED_VERSION,
          allow_third_party_models: isLegacySeedMigration ? true : stored.allow_third_party_models !== false,
          models: normalized,
          updated_at: new Date().toISOString(),
        }
        policy.source = isPanelSource ? 'panel' : stored.source || 'settings'
        persist()
      } else {
        const live = (stored.source === 'google' || stored.source === 'panel') && Object.keys(stored.models).length > 0
        policy = {
          ...seedGeminiPolicy(),
          ...stored,
          platform: 'google',
          seed_version: GEMINI_SEED_VERSION,
          allow_third_party_models: stored.allow_third_party_models !== false,
          models: normalizeStoredModels(stored.models, {
            mergeSeed: !live,
          }),
        }
        policy.source = policy.source || 'settings'
      }
    } else {
      policy = seedGeminiPolicy()
      persist()
    }
  } catch {
    policy = seedGeminiPolicy()
  }
  loaded = true
  return structuredClone(policy)
}

function ensureLoadedPolicy() {
  if (!loaded) loadGeminiModelPolicy()
  return policy
}

export function getGeminiModelPolicy() {
  return structuredClone(ensureLoadedPolicy())
}

export function saveGeminiModelPolicy(next) {
  if (!loaded) loadGeminiModelPolicy()
  const seed = seedGeminiPolicy()
  const models = {}
  const incoming = next?.models && typeof next.models === 'object' ? next.models : {}
  const baseSource = Object.keys(incoming).length ? incoming : seed.models

  const grouped = new Map()
  for (const [rawId, row] of Object.entries(baseSource)) {
    if (!row || typeof row !== 'object') continue
    const bare = bareModelId(rawId)
    if (!bare || isBlockedUpstreamId(rawId) || isBlockedUpstreamId(bare)) continue
    const isGoogle = isGoogleGeminiBase(bare)
    const id = canonicalGeminiPolicyId(rawId)
    if (!id || !isAntigravityPolicyModelId(id) || isBlockedUpstreamId(id)) continue
    const abs = isGoogle
      ? abstractGeminiModelId(bare, 'google')
      : isAntigravityClaudeBase(bare)
        ? abstractGeminiModelId(stripAntigravityPrefix(bare), 'anthropic')
        : null
    const key = id.toLowerCase()
    let group = grouped.get(key)
    if (!group) {
      group = { id, baseRow: null, tieredRows: [], efforts: [] }
      grouped.set(key, group)
    }
    if (abs?.isTiered && abs.effort) {
      group.efforts.push(abs.effort)
      group.tieredRows.push({ effort: abs.effort, row })
    } else if (!group.baseRow) {
      group.baseRow = row
    }
    if (Array.isArray(row.capabilities?.supported_efforts)) {
      group.efforts.push(...row.capabilities.supported_efforts)
    }
  }

  for (const group of grouped.values()) {
    const id = group.id
    const row = group.baseRow || group.tieredRows[0]?.row || {}
    const { catalog: _drop, ...edits } = row
    const prev = policy.models?.[id] || seed.models[id] || null
    const prevCaps = stripStaleNestedCaps(prev?.capabilities)
    const editCaps = stripStaleNestedCaps(edits.capabilities)
    const mergedEfforts = sortEfforts([
      ...(prevCaps.supported_efforts || []),
      ...(editCaps.supported_efforts || []),
      ...group.efforts,
    ])
    const editParams = edits.params && typeof edits.params === 'object' ? { ...edits.params } : {}
    const prevMaxDefault = prev?.params?.max_tokens_default
    const aliasMaxDefault = editParams.default_max_tokens ?? edits.default_max_tokens
    if (
      aliasMaxDefault !== undefined &&
      (editParams.max_tokens_default === undefined || editParams.max_tokens_default === prevMaxDefault)
    ) {
      editParams.max_tokens_default = aliasMaxDefault
    }
    delete editParams.default_max_tokens
    if (edits.max_tokens_cap !== undefined && editParams.max_tokens_cap === undefined) {
      editParams.max_tokens_cap = edits.max_tokens_cap
    }

    let pinned
    if (Object.hasOwn(editParams, 'default_effort_pinned')) {
      pinned = editParams.default_effort_pinned === true
    } else if (typeof edits.default_effort_pinned === 'boolean') {
      pinned = edits.default_effort_pinned
    } else if (
      Object.hasOwn(editParams, 'default_effort') &&
      prev &&
      normalizeGeminiDefaultEffort(editParams.default_effort) !==
        normalizeGeminiDefaultEffort(prev.params?.default_effort)
    ) {
      pinned = true
    } else {
      pinned = prev?.params?.default_effort_pinned === true
    }

    const mergedParams = {
      ...(prev?.params || {}),
      ...editParams,
      default_effort_pinned: pinned,
    }
    if (!pinned) delete mergedParams.default_effort_pinned

    const mergedAliases = group.baseRow
      ? Array.isArray(edits.aliases)
        ? edits.aliases
        : prev?.aliases || []
      : prev?.aliases || []
    models[id] = entry(id, {
      ...(prev || {}),
      ...edits,
      id,
      capabilities: {
        ...prevCaps,
        ...editCaps,
        ...(mergedEfforts.length ? { supported_efforts: mergedEfforts } : {}),
      },
      params: mergedParams,
      aliases: mergedAliases,
      enabled: group.baseRow ? edits.enabled !== false : group.tieredRows.some(({ row }) => row.enabled !== false),
      effort_overrides: normalizeEffortOverrides({ ...prev, ...group.baseRow }, group.tieredRows),
    })
    if (prev?.catalog) models[id].catalog = prev.catalog
  }

  const allowThirdParty =
    next && typeof next === 'object' && Object.hasOwn(next, 'allow_third_party_models')
      ? next.allow_third_party_models === true
      : policy.allow_third_party_models !== false
  policy = {
    ...seed,
    ...next,
    allow_third_party_models: allowThirdParty,
    models,
    platform: 'google',
    seed_version: GEMINI_SEED_VERSION,
    updated_at: new Date().toISOString(),
    source: 'panel',
  }
  loaded = true
  persist()
  return structuredClone(policy)
}

export function resetGeminiModelPolicy() {
  policy = seedGeminiPolicy()
  loaded = true
  persist()
  return structuredClone(policy)
}

export function listGeminiPolicyModels() {
  const active = ensureLoadedPolicy()
  return Object.entries(active.models || {})
    .filter(([id]) => isAntigravityPolicyModelId(id) && isGeminiCatalogModelEnabled(active, id))
    .map(([id, cfg]) => ({
      id,
      ...structuredClone(cfg),
      family:
        cfg.family ||
        (policyModelProviderOf(id) === 'anthropic'
          ? 'claude'
          : policyModelProviderOf(id) === 'openai'
            ? 'openai'
            : 'gemini'),
    }))
    .sort((a, b) => (a.sort ?? 80) - (b.sort ?? 80) || String(a.id).localeCompare(String(b.id)))
}

export function getGeminiPolicyCatalogIds({ enabledOnly = false } = {}) {
  const active = ensureLoadedPolicy()
  return Object.entries(active.models || {})
    .filter(
      ([id]) =>
        isAntigravityPolicyModelId(id) &&
        !isBlockedUpstreamId(id) &&
        (!enabledOnly || isGeminiCatalogModelEnabled(active, id)),
    )
    .map(([id]) => id)
}

function findPolicyRow(modelId, activePolicy = null) {
  const targetPolicy = activePolicy && typeof activePolicy === 'object' ? activePolicy : ensureLoadedPolicy()
  const bare = bareModelId(modelId)
  if (!bare || isBlockedUpstreamId(bare)) return null
  const lower = bare.toLowerCase()
  const models = targetPolicy.models || {}
  if (models[bare]) return models[bare]
  for (const [id, row] of Object.entries(models)) {
    if (id.toLowerCase() === lower) return row
  }
  if (isGoogleGeminiBase(bare)) {
    const absBase = abstractGeminiModelId(bare, 'google').baseId
    if (absBase && absBase.toLowerCase() !== lower) {
      if (models[absBase]) return models[absBase]
      const absLower = absBase.toLowerCase()
      for (const [id, row] of Object.entries(models)) {
        if (id.toLowerCase() === absLower) return row
      }
    }
  } else if (isAntigravityThirdPartyId(bare)) {
    const canonical = canonicalGeminiPolicyId(bare)
    if (canonical) {
      if (models[canonical]) return models[canonical]
      const canLower = canonical.toLowerCase()
      for (const [id, row] of Object.entries(models)) {
        if (id.toLowerCase() === canLower) return row
      }
    }
  }
  for (const row of Object.values(models)) {
    if (!Array.isArray(row?.aliases)) continue
    if (
      row.aliases.some(
        (alias) =>
          String(alias || '')
            .trim()
            .toLowerCase() === lower,
      )
    ) {
      return row
    }
  }
  if (!isGeminiSeriesId(bare)) return null
  const stripped = stripVariantSuffixes(lower)
  if (stripped && stripped !== lower) {
    for (const [id, row] of Object.entries(models)) {
      if (id.toLowerCase() === stripped) return row
    }
  }
  return null
}

export function resolveGeminiPolicyEntry(modelId) {
  return findPolicyRow(modelId)
}

/**
 * Fail-closed gate for Gemini / Antigravity models.
 * Accepts either `(modelId)` or `(policyObj, modelId)`.
 *
 * - Always rejects blocked upstream placeholders (`*-disabled`, `tab_*`).
 * - Google Gemini models (abstracted to base ID) & configured aliases
 *   (`nano-banana-2` -> `gemini-3.1-flash-image`) must be explicitly enabled in policy.
 * - Non-Google Antigravity 3P models (`ag-*`, `claude-*`, `gpt-*`) are rejected when
 *   `policy.allow_third_party_models !== true` or explicitly disabled in policy.
 */
export function isGeminiModelEnabled(policyOrModelId, maybeModelId, { effort = null } = {}) {
  let activePolicy
  let rawModelId
  if (maybeModelId !== undefined || (policyOrModelId !== null && typeof policyOrModelId === 'object')) {
    activePolicy =
      policyOrModelId && typeof policyOrModelId === 'object' && policyOrModelId.models
        ? policyOrModelId
        : ensureLoadedPolicy()
    rawModelId = maybeModelId
  } else {
    activePolicy = ensureLoadedPolicy()
    rawModelId = policyOrModelId
  }
  const bare = bareModelId(rawModelId)
  if (!bare || isBlockedUpstreamId(bare) || /^(?:ag|antigravity)-claude-/i.test(bare)) return false
  const canonical = resolveCanonicalGeminiModelId(bare, { policy: activePolicy })
  if (canonical.provider !== 'google' && activePolicy?.allow_third_party_models !== true) {
    return false
  }
  const row =
    findPolicyRow(canonical.canonicalId || canonical.baseId, activePolicy) ||
    findPolicyRow(canonical.baseId, activePolicy)
  if (row) {
    const tier = canonical.impliedEffort || normalizeGeminiEffortToken(effort)
    const override = tier && row.effort_overrides?.[tier]
    return override ? override.enabled === true : row.enabled === true
  }
  if (canonical.provider === 'google' || isGeminiSeriesId(bare) || GEMINI_NANO_BANANA_2_IDS.has(bare.toLowerCase())) {
    return false
  }
  if (GEMINI_NON_CHAT_RE.test(bare)) return false
  return true
}

export function isGeminiCatalogModelEnabled(activePolicy, modelId) {
  if (isGeminiModelEnabled(activePolicy, modelId)) return true
  const row = findPolicyRow(modelId, activePolicy)
  return Object.values(row?.effort_overrides || {}).some((override) => override.enabled === true)
}

/**
 * Resolve default thinking effort for a Gemini / Antigravity policy model.
 * Returns `null` for models absent from policy that are not Google Gemini series;
 * otherwise resolves `params.default_effort` (`'off'` disables injection),
 * aligning to `availableTiers` when provided.
 */
export function resolveGeminiDefaultEffort(modelId, { policy: customPolicy = null, availableTiers = null } = {}) {
  const bare = bareModelId(modelId)
  if (!bare || isBlockedUpstreamId(bare)) return null
  const activePolicy = customPolicy && typeof customPolicy === 'object' && customPolicy.models ? customPolicy : null
  const row = findPolicyRow(bare, activePolicy)
  if (!row && !isGeminiSeriesId(bare)) return null
  if (
    row?.capabilities?.supports_thinking === false ||
    row?.capabilities?.supports_effort === false ||
    row?.capabilities?.thinking_mode === 'none' ||
    !supportsGeminiModelThinking(bare)
  ) {
    return 'off'
  }
  const rawConfigured = row?.params?.default_effort
  const configured =
    rawConfigured != null
      ? normalizeGeminiDefaultEffort(rawConfigured, DEFAULT_GEMINI_EFFORT)
      : preferredDefaultEffort(row?.capabilities?.supported_efforts)
  if (configured === 'off') return 'off'

  const tiers = sortEfforts(
    Array.isArray(availableTiers) ? availableTiers : row?.capabilities?.supported_efforts || [],
  ).filter((tier) => row?.effort_overrides?.[tier]?.enabled !== false)
  if (tiers.length > 0) {
    const normalizedConfigured = configured === 'max' ? 'xhigh' : configured
    if (tiers.includes(normalizedConfigured)) return normalizedConfigured
    return preferredDefaultEffort(tiers)
  }

  return configured || DEFAULT_GEMINI_EFFORT
}

/**
 * Build an Anthropic-2026-aligned `/v1/models` entry for a Google base model or 3P `ag-*` model.
 */
export function buildGeminiPublicModelEntry(
  baseId,
  { policy: customPolicy = null, ownedBy = null, supportedEfforts = null, defaultEffort = null } = {},
) {
  const raw = String(baseId || '').trim()
  if (!raw) return null
  const activePolicy =
    customPolicy && typeof customPolicy === 'object' && customPolicy.models ? customPolicy : ensureLoadedPolicy()

  const lowerRaw = raw.toLowerCase()
  const isGoogle =
    isGoogleGeminiBase(raw) ||
    (!lowerRaw.startsWith('ag-') &&
      (isGeminiSeriesId(raw) || GEMINI_NANO_BANANA_3_IDS.has(lowerRaw) || GEMINI_NANO_BANANA_2_IDS.has(lowerRaw)))

  if (isGoogle) {
    const abs = isGoogleGeminiBase(raw) ? abstractGeminiModelId(raw, 'google') : null
    const id = abs
      ? abs.baseId
      : GEMINI_NANO_BANANA_3_IDS.has(lowerRaw)
        ? 'gemini-nano-banana-3'
        : lowerRaw === 'nano-banana-2'
          ? 'gemini-3.1-flash-image'
          : raw
    const row = findPolicyRow(id, activePolicy) || seedGeminiPolicy().models[id] || null
    const supportsThinking = row
      ? row.capabilities?.supports_thinking !== false && row.capabilities?.thinking_mode !== 'none'
      : supportsGeminiModelThinking(id)
    const callerEfforts = Array.isArray(supportedEfforts) ? sortEfforts(supportedEfforts) : []
    const policyEfforts = sortEfforts(row?.capabilities?.supported_efforts || [])
    const efforts = supportsThinking
      ? (callerEfforts.length ? callerEfforts : policyEfforts).filter(
          (tier) =>
            row?.effort_overrides?.[tier]?.enabled !== false &&
            (row?.enabled !== false ||
              !Object.keys(row?.effort_overrides || {}).length ||
              row.effort_overrides[tier]?.enabled === true),
        )
      : []
    const resolvedDefault =
      defaultEffort !== null && defaultEffort !== undefined
        ? defaultEffort
        : resolveGeminiDefaultEffort(id, { policy: activePolicy, availableTiers: efforts })
    const rawCaps = stripStaleNestedCaps(row?.capabilities || CAP_GEMINI)
    const supportsEffort = supportsThinking && efforts.length > 0

    return buildAnthropicParityModelEntry({
      id,
      display_name: row?.display_name || id,
      owned_by: ownedBy || 'google',
      family: 'gemini',
      capabilities: {
        ...rawCaps,
        supports_thinking: supportsThinking,
        supports_effort: supportsEffort,
        thinking_mode: supportsThinking ? rawCaps.thinking_mode || 'level' : 'none',
        supported_efforts: efforts,
        min_effort: lowestEffortFromTiers(efforts),
      },
      params: {
        ...(row?.params || {}),
        default_effort: resolvedDefault || row?.params?.default_effort || DEFAULT_GEMINI_EFFORT,
      },
      supportedEfforts: efforts,
      defaultEffort: resolvedDefault,
      thinkingTypes: { adaptive: supportsThinking, enabled: supportsThinking },
    })
  }

  const resolvedOwnedBy =
    ownedBy ||
    (lowerRaw.startsWith('anti-claude-') || lowerRaw.startsWith('claude-')
      ? 'anthropic'
      : lowerRaw.startsWith('ag-gpt-') ||
          lowerRaw.startsWith('ag-o') ||
          lowerRaw.startsWith('ag-chatgpt') ||
          lowerRaw.startsWith('ag-codex-') ||
          /^(gpt-|o[1-9]|chatgpt|codex-)/.test(lowerRaw)
        ? 'openai'
        : 'google')
  const family = resolvedOwnedBy === 'anthropic' ? 'claude' : resolvedOwnedBy === 'openai' ? 'openai' : 'gemini'
  const canonical = resolveCanonicalGeminiModelId(raw, { policy: activePolicy })
  const publicId =
    canonical?.canonicalId && canonical.provider !== 'google'
      ? canonical.canonicalId
      : resolvedOwnedBy === 'anthropic'
        ? raw.toLowerCase().startsWith(ANTIGRAVITY_CLAUDE_PREFIX)
          ? raw
          : `${ANTIGRAVITY_CLAUDE_PREFIX}${raw}`
        : raw.toLowerCase().startsWith(ANTIGRAVITY_PREFIX)
          ? raw
          : `${ANTIGRAVITY_PREFIX}${raw}`
  const seed = seedGeminiPolicy().models
  const row = findPolicyRow(publicId, activePolicy) || seed[publicId] || null
  const unprefixedLower = canonicalizeAntigravityClaudeSlug(stripAntigravityPrefix(publicId)).toLowerCase()
  const isClaudeHaiku = resolvedOwnedBy === 'anthropic' && /haiku/i.test(unprefixedLower)
  const isClaudeAdaptive46Plus =
    resolvedOwnedBy === 'anthropic' &&
    !isClaudeHaiku &&
    /^claude-(?:sonnet|opus)-(?:4-[6-9]|[5-9])/i.test(unprefixedLower)
  const supportsThinking = row
    ? row.capabilities?.supports_thinking !== false && row.capabilities?.thinking_mode !== 'none'
    : true
  const supportsAdaptive3p = resolvedOwnedBy === 'anthropic' && !isClaudeHaiku && isClaudeAdaptive46Plus
  const supportsEnabled3p = resolvedOwnedBy === 'anthropic'
  const callerEfforts = Array.isArray(supportedEfforts) ? sortEfforts(supportedEfforts) : []
  const policyEfforts = sortEfforts(row?.capabilities?.supported_efforts || [])
  const efforts =
    isClaudeHaiku || !supportsThinking
      ? []
      : (callerEfforts.length ? callerEfforts : policyEfforts).filter(
          (tier) =>
            row?.effort_overrides?.[tier]?.enabled !== false &&
            (row?.enabled !== false ||
              !Object.keys(row?.effort_overrides || {}).length ||
              row.effort_overrides[tier]?.enabled === true),
        )
  const supportsEffort =
    !isClaudeHaiku && supportsThinking && row?.capabilities?.supports_effort !== false && efforts.length > 0
  const resolvedDefault =
    defaultEffort !== null && defaultEffort !== undefined
      ? defaultEffort
      : row
        ? resolveGeminiDefaultEffort(publicId, { policy: activePolicy, availableTiers: efforts }) || ''
        : ''
  const rawCaps = stripStaleNestedCaps(row?.capabilities || defaultCapabilitiesForPolicyModel(publicId))
  return buildAnthropicParityModelEntry({
    id: publicId,
    display_name: row?.display_name || publicId,
    owned_by: resolvedOwnedBy,
    family: row?.family || family,
    capabilities: {
      ...rawCaps,
      context_window: rawCaps.context_window ?? 200_000,
      supports_1m: Boolean(rawCaps.supports_1m),
      thinking_mode: supportsAdaptive3p
        ? 'adaptive_or_enabled'
        : resolvedOwnedBy === 'anthropic'
          ? 'enabled_only'
          : rawCaps.thinking_mode || 'effort_only',
      supports_thinking: supportsThinking,
      supports_adaptive: supportsAdaptive3p,
      supports_effort: supportsEffort,
      supported_efforts: efforts,
      min_effort: lowestEffortFromTiers(efforts),
    },
    params: {
      max_tokens_default: 16384,
      max_tokens_cap: 65536,
      ...(row?.params || {}),
      ...(resolvedDefault ? { default_effort: resolvedDefault } : {}),
    },
    supportedEfforts: efforts,
    defaultEffort: resolvedDefault || '',
    thinkingTypes: { adaptive: supportsAdaptive3p, enabled: supportsEnabled3p || resolvedOwnedBy !== 'anthropic' },
  })
}

/**
 * Merge newly discovered Antigravity / Gemini models into `gemini_model_policy`.
 * Tiered Google & Antigravity Claude slugs fold to canonical base IDs with merged
 * `capabilities.supported_efforts` and `capabilities.min_effort`. Live `agy` slot
 * discoveries (`default_enabled: true`) default to enabled for newly added/seeded models.
 */
export function syncGeminiIdsIntoPolicy(
  items = [],
  { displayNameOf = null, contextOf = null, source = 'google' } = {},
) {
  if (!loaded) loadGeminiModelPolicy()
  const grouped = new Map()
  for (const raw of items || []) {
    const rawId = typeof raw === 'string' ? raw : raw?.id
    const bare = bareModelId(rawId)
    if (!bare || isBlockedUpstreamId(rawId) || isBlockedUpstreamId(bare)) continue
    if (!isSyncableGeminiCatalogId(rawId)) continue
    const isGoogle = isGoogleGeminiBase(bare)
    const id = canonicalGeminiPolicyId(rawId)
    if (!id || !isAntigravityPolicyModelId(id) || isBlockedUpstreamId(id)) continue
    const abs = isGoogle
      ? abstractGeminiModelId(bare, 'google')
      : isAntigravityClaudeBase(bare)
        ? abstractGeminiModelId(stripAntigravityPrefix(bare), 'anthropic')
        : null

    const key = id.toLowerCase()
    let group = grouped.get(key)
    if (!group) {
      group = {
        id,
        display_name: '',
        context: null,
        catalog: null,
        efforts: [],
        supportsThinking: null,
        defaultEnabled: false,
      }
      grouped.set(key, group)
    }
    if (abs?.isTiered && abs.effort) {
      group.efforts.push(abs.effort)
    }
    if (typeof raw === 'object' && raw) {
      if (raw.default_enabled === true || raw.from_agy_slot === true) {
        group.defaultEnabled = true
      }
      if (Array.isArray(raw.supported_efforts)) group.efforts.push(...raw.supported_efforts)
      if (Array.isArray(raw.capabilities?.supported_efforts)) group.efforts.push(...raw.capabilities.supported_efforts)
      if (typeof raw.capabilities?.supports_thinking === 'boolean') {
        group.supportsThinking = raw.capabilities.supports_thinking
      } else if (typeof raw.supports_thinking === 'boolean') {
        group.supportsThinking = raw.supports_thinking
      }
      const dnRaw = String(raw.display_name || '').trim()
      const dn = abs?.isTiered ? dnRaw.replace(/\s*\((?:Minimal|Low|Medium|High|XHigh|Max)\)\s*$/i, '').trim() : dnRaw
      if (dn && (!abs?.isTiered || !group.display_name)) {
        group.display_name = dn
      }
      if (Number.isFinite(Number(raw.context)) && Number(raw.context) > 0) {
        group.context = Math.max(group.context || 0, Number(raw.context))
      }
      if (raw.catalog && typeof raw.catalog === 'object') {
        group.catalog = raw.catalog
      }
    }
  }
  const incoming = [...grouped.values()]
  if (!incoming.length) {
    return { ok: true, synced: 0, added: [], ids: listGeminiPolicyModels().map((m) => m.id) }
  }
  const seed = seedGeminiPolicy().models
  const next = normalizeStoredModels(policy.models || {}, {
    mergeSeed: false,
  })
  const added = []
  const nowIso = new Date().toISOString()
  for (const row of incoming) {
    const existingKey = Object.keys(next).find((k) => k.toLowerCase() === row.id.toLowerCase())
    const key = existingKey || row.id
    const seedRow = seed[row.id] || seed[row.id.toLowerCase()] || null
    const prev = existingKey ? next[key] : seedRow
    if (!existingKey) added.push(row.id)
    const provider = policyModelProviderOf(key)
    const defaultCaps = defaultCapabilitiesForPolicyModel(key)
    const ctxWin =
      row.context || contextOf?.(row.id) || prev?.capabilities?.context_window || defaultCaps.context_window
    const enabled = existingKey
      ? prev.enabled !== false
      : row.defaultEnabled === true
        ? true
        : seedRow
          ? seedRow.enabled !== false
          : isDefaultSupportedGeminiModel(row.id)

    const supportsThinking =
      row.supportsThinking === false ||
      prev?.capabilities?.supports_thinking === false ||
      prev?.capabilities?.thinking_mode === 'none'
        ? false
        : supportsGeminiModelThinking(row.id)
    const supportsEffort =
      supportsThinking && defaultCaps.supports_effort !== false && prev?.capabilities?.supports_effort !== false
    const discoveredEfforts = sortEfforts(row.efforts)
    const prevEfforts = sortEfforts(prev?.capabilities?.supported_efforts || [])
    const defaultEfforts = sortEfforts(defaultCaps.supported_efforts || [])
    const supportedEfforts =
      !supportsThinking || !supportsEffort
        ? []
        : discoveredEfforts.length > 0
          ? discoveredEfforts
          : prevEfforts.length > 0
            ? prevEfforts
            : defaultEfforts
    const minEffort = supportsThinking && supportsEffort ? lowestEffortFromTiers(supportedEfforts) : ''
    const pinned = prev?.params?.default_effort_pinned === true
    let defaultEffort
    if (!supportsThinking || !supportsEffort) {
      defaultEffort = 'off'
    } else if (pinned) {
      defaultEffort = normalizeGeminiDefaultEffort(
        prev?.params?.default_effort,
        preferredDefaultEffort(supportedEfforts),
      )
    } else if (prev?.params?.default_effort === 'off') {
      defaultEffort = 'off'
    } else {
      defaultEffort = preferredDefaultEffort(supportedEfforts)
    }

    const prevCaps = stripStaleNestedCaps(prev?.capabilities || defaultCaps)
    const prevDisplay = prev?.display_name && prev.display_name !== key ? prev.display_name : ''
    next[key] = entry(key, {
      ...(prev || {}),
      display_name: prevDisplay || row.display_name || displayNameOf?.(row.id) || prev?.display_name || key,
      enabled,
      capabilities: {
        ...prevCaps,
        context_window: ctxWin,
        supports_1m: provider === 'google' && ctxWin >= 1_000_000,
        supports_thinking: supportsThinking,
        supports_effort: supportsEffort,
        thinking_mode: supportsThinking ? prevCaps.thinking_mode || defaultCaps.thinking_mode || 'level' : 'none',
        supported_efforts: supportedEfforts,
        min_effort: minEffort,
      },
      params: {
        ...(prev?.params || {}),
        default_effort: defaultEffort,
        ...(pinned ? { default_effort_pinned: true } : {}),
      },
      aliases: prev?.aliases?.length ? prev.aliases : seedRow?.aliases || [],
    })
    const catalog = row.catalog
      ? { ...row.catalog, synced_at: nowIso }
      : prev?.catalog
        ? { ...prev.catalog, synced_at: nowIso }
        : { context_window: ctxWin, synced_at: nowIso }
    next[key].catalog = catalog
  }
  policy = {
    ...policy,
    allow_third_party_models: policy.allow_third_party_models !== false,
    models: next,
    platform: 'google',
    seed_version: GEMINI_SEED_VERSION,
    updated_at: nowIso,
    source,
  }
  persist()
  return {
    ok: true,
    synced: incoming.length,
    added,
    ids: listGeminiPolicyModels().map((m) => m.id),
  }
}

export function getGeminiPolicyAliasMap(customPolicy = null) {
  const activePolicy =
    customPolicy && typeof customPolicy === 'object' && customPolicy.models ? customPolicy : ensureLoadedPolicy()
  const out = {}
  for (const [id, row] of Object.entries(activePolicy?.models || {})) {
    if (row?.enabled !== true) continue
    const add = (alias, effort = '') => {
      const key = String(alias || '')
        .trim()
        .toLowerCase()
      if (key && !Object.hasOwn(out, key)) out[key] = { id, effort }
    }
    for (const alias of row.aliases || []) add(alias)
    for (const [effort, override] of Object.entries(row.effort_overrides || {})) {
      if (override.enabled !== true) continue
      for (const alias of override.aliases || []) add(alias, effort)
    }
  }
  return out
}

function geminiMajorGeneration(modelId) {
  const m = /(?:^|\/)gemini-(\d+)/i.exec(String(modelId || ''))
  return m ? Number.parseInt(m[1], 10) : 0
}

export function resolveCanonicalGeminiModelId(rawModelId, { policy: customPolicy = null } = {}) {
  const raw = String(rawModelId || '').trim()
  if (!raw) {
    return {
      rawId: '',
      canonicalId: '',
      baseId: '',
      provider: 'google',
      family: 'gemini',
      impliedEffort: null,
      isTiered: false,
    }
  }
  const activePolicy =
    customPolicy && typeof customPolicy === 'object' && customPolicy.models ? customPolicy : ensureLoadedPolicy()
  const aliasMap = getGeminiPolicyAliasMap(activePolicy)
  const impliedEffort = extractImpliedModelEffort(raw)
  const bare = bareModelId(raw)
  const aliased = resolveGeminiModelAlias(bare, { aliasMap })
  const lowerAliased = aliased.toLowerCase()

  if (/^(?:ag|antigravity)-claude-/i.test(lowerAliased)) {
    return {
      rawId: raw,
      canonicalId: '',
      baseId: '',
      provider: 'anthropic',
      family: 'claude',
      impliedEffort: null,
      isTiered: false,
    }
  }

  if (
    isGoogleGeminiBase(aliased) ||
    (!lowerAliased.startsWith('ag-') &&
      !lowerAliased.startsWith('anti-') &&
      (isGeminiSeriesId(aliased) || GEMINI_NANO_BANANA_2_IDS.has(lowerAliased)))
  ) {
    const abs = isGoogleGeminiBase(aliased) ? abstractGeminiModelId(aliased, 'google') : null
    const candidateBase = abs ? abs.baseId : aliased
    const row = findPolicyRow(candidateBase, activePolicy)
    const baseId = row?.id || candidateBase
    return {
      rawId: raw,
      canonicalId: baseId,
      baseId,
      provider: 'google',
      family: 'gemini',
      impliedEffort: impliedEffort || (abs?.effort ? abs.effort : null),
      isTiered: Boolean(abs?.isTiered),
    }
  }

  const canonical3p = canonicalizeAntigravityClaudeSlug(aliased)
  const unprefixed = stripAntigravityPrefix(canonical3p)
  const lowerUnprefixed = unprefixed.toLowerCase()
  const provider = lowerUnprefixed.startsWith('claude-')
    ? 'anthropic'
    : /^(gpt-|o[1-9]|chatgpt|codex-)/.test(lowerUnprefixed)
      ? 'openai'
      : 'google'
  const family = provider === 'anthropic' ? 'claude' : provider === 'openai' ? 'openai' : 'gemini'
  if (provider === 'anthropic' && isAntigravityClaudeBase(unprefixed)) {
    const abs = abstractGeminiModelId(unprefixed, 'anthropic')
    return {
      rawId: raw,
      canonicalId: `${ANTIGRAVITY_CLAUDE_PREFIX}${abs.baseId}`,
      baseId: abs.baseId,
      provider,
      family,
      impliedEffort: impliedEffort || (abs.effort ? abs.effort : null),
      isTiered: Boolean(abs.isTiered),
    }
  }
  const publicId =
    provider === 'google'
      ? canonical3p
      : canonical3p.toLowerCase().startsWith('ag-')
        ? canonical3p
        : `ag-${canonical3p}`
  return {
    rawId: raw,
    canonicalId: publicId,
    baseId: unprefixed,
    provider,
    family,
    impliedEffort,
    isTiered: Boolean(MODEL_TIER_SUFFIX_RE.test(unprefixed)),
  }
}

/**
 * Structured SSOT capability & parameter format profile for any Google Gemini or
 * Antigravity-routed 3P (`ag-*` / `claude-*` / `gpt-*`) model on `'gemini'` or `'antigravity'`.
 */
export function resolveGeminiModelFormatProfile(
  modelId,
  { target = 'gemini', policy: customPolicy = null, availableTiers = null } = {},
) {
  const effectiveTarget = target === 'antigravity' ? 'antigravity' : 'gemini'
  const activePolicy =
    customPolicy && typeof customPolicy === 'object' && customPolicy.models ? customPolicy : ensureLoadedPolicy()
  const resolved = resolveCanonicalGeminiModelId(modelId, { policy: activePolicy })
  const baseId = resolved.baseId || String(modelId || '').trim()
  const lowerBase = baseId.toLowerCase()

  const buildMediaAndTools = ({ isImageOutputModel = false, isNonChat = false } = {}) => ({
    media: {
      supports_inline_images: !isNonChat,
      allowed_image_mimes: effectiveTarget === 'antigravity' ? [...ANTIGRAVITY_INLINE_IMAGE_MIMES] : [],
      allowed_binary_mimes:
        effectiveTarget === 'antigravity' ? [...ANTIGRAVITY_INLINE_IMAGE_MIMES] : [...DIRECT_GEMINI_INLINE_EXACT_MIMES],
      allowed_binary_mime_prefixes: effectiveTarget === 'antigravity' ? [] : [...DIRECT_GEMINI_INLINE_MEDIA_PREFIXES],
      decodable_text_mime_prefixes: ['text/'],
      decodable_text_exact_mimes: [...INLINE_TEXT_APPLICATION_MIMES],
      supports_external_file_uri: effectiveTarget === 'gemini',
      supports_image_output: isImageOutputModel,
      allowed_response_modalities: isImageOutputModel ? ['TEXT', 'IMAGE'] : ['TEXT'],
      allowed_image_aspect_ratios: isImageOutputModel ? [...GEMINI_IMAGE_ASPECT_RATIOS] : [],
      allowed_image_sizes: isImageOutputModel ? [...GEMINI_IMAGE_SIZES] : [],
      max_candidate_count: isImageOutputModel ? 8 : 1,
    },
    tools: {
      supported: !isNonChat && !isImageOutputModel,
      plain_json_schema: effectiveTarget === 'antigravity',
      avoid_agy_bridge_collisions: effectiveTarget === 'antigravity',
      supports_parallel_tool_choice_disable: true,
      allowed_tool_choice_types: [...ANTIGRAVITY_ALLOWED_TOOL_CHOICE_TYPES],
      allowed_function_calling_modes: [...GEMINI_FUNCTION_CALLING_MODES],
      omit_tools_when_choice_none: effectiveTarget === 'antigravity',
      allowed_server_tools:
        effectiveTarget === 'antigravity'
          ? [...ANTIGRAVITY_ALLOWED_SERVER_TOOLS]
          : [...DIRECT_GEMINI_ALLOWED_SERVER_TOOLS],
      allowed_wire_server_tools:
        effectiveTarget === 'antigravity'
          ? [...ANTIGRAVITY_WIRE_SERVER_TOOLS]
          : [...DIRECT_GEMINI_ALLOWED_SERVER_TOOLS],
    },
  })

  if (resolved.provider === 'google') {
    const seed = seedGeminiPolicy().models
    const row = findPolicyRow(baseId, activePolicy) || seed[baseId] || seed[lowerBase] || null
    const isImageOutputModel = /-image(?:$|-)/i.test(lowerBase) || GEMINI_NANO_BANANA_3_IDS.has(lowerBase) || GEMINI_NANO_BANANA_2_IDS.has(lowerBase)
    const isNonChat = GEMINI_NON_CHAT_RE.test(lowerBase)
    const gen = geminiMajorGeneration(lowerBase)
    const supportsThinking = row
      ? row.capabilities?.supports_thinking !== false &&
        row.capabilities?.thinking_mode !== 'none' &&
        supportsGeminiModelThinking(baseId)
      : supportsGeminiModelThinking(baseId) &&
        (gen >= 3 || /gemini-2\.5/.test(lowerBase) || lowerBase.includes('thinking'))

    let thinkingMode = 'none'
    if (supportsThinking) {
      if (row?.capabilities?.thinking_mode === 'budget' || (gen > 0 && gen < 3)) {
        thinkingMode = 'budget'
      } else {
        thinkingMode = 'level'
      }
    }

    const callerEfforts = Array.isArray(availableTiers) ? sortEfforts(availableTiers) : []
    const policyEfforts = sortEfforts(row?.capabilities?.supported_efforts || [])
    const supportedEfforts = !supportsThinking
      ? []
      : callerEfforts.length
        ? callerEfforts
        : policyEfforts.length
          ? policyEfforts
          : inferDefaultGoogleEfforts(baseId, thinkingMode)

    const allowedLevels =
      thinkingMode === 'level'
        ? supportedEfforts.length
          ? supportedEfforts
          : inferDefaultGoogleEfforts(baseId, 'level')
        : []

    const defaultEff = supportsThinking
      ? resolveGeminiDefaultEffort(baseId, { policy: activePolicy, availableTiers: supportedEfforts }) ||
        DEFAULT_GEMINI_EFFORT
      : 'off'

    const { media, tools } = buildMediaAndTools({ isImageOutputModel, isNonChat })
    return {
      id: resolved.canonicalId || baseId,
      base_id: baseId,
      provider: 'google',
      family: 'gemini',
      target: effectiveTarget,
      thinking: {
        supported: supportsThinking,
        mode: thinkingMode,
        wire_param: thinkingMode === 'level' ? 'thinkingLevel' : thinkingMode === 'budget' ? 'thinkingBudget' : 'none',
        supports_level: thinkingMode === 'level',
        supports_budget: thinkingMode === 'budget',
        supports_adaptive: supportsThinking,
        supports_enabled: supportsThinking,
        supports_effort: supportsThinking && supportedEfforts.length > 0,
        supports_include_thoughts: supportsThinking,
        can_disable: true,
        disable_strategy: !supportsThinking
          ? 'omit_or_strip'
          : thinkingMode === 'level'
            ? 'low_without_thoughts'
            : 'budget_zero',
        supported_efforts: supportedEfforts,
        allowed_levels: allowedLevels,
        min_effort: lowestEffortFromTiers(supportedEfforts),
        max_effort: supportedEfforts.length ? supportedEfforts[supportedEfforts.length - 1] : '',
        default_effort: defaultEff,
        budget_range: !supportsThinking
          ? null
          : thinkingMode === 'budget'
            ? { min: 0, max: 24576, dynamic: -1, zero_disables: true }
            : { min: 0, max: 128000, dynamic: null, zero_disables: true },
      },
      media,
      tools,
    }
  }

  if (resolved.provider === 'anthropic') {
    const isHaiku = /haiku/i.test(lowerBase)
    const is46Plus = !isHaiku && /^claude-(?:sonnet|opus)-(?:4-[6-9]|[5-9])/i.test(lowerBase)
    const isOpus = /opus/i.test(lowerBase)
    const supportsAdaptive = is46Plus
    const supportsEffort = is46Plus || /^claude-opus-4-5/i.test(lowerBase)
    const row = findPolicyRow(resolved.canonicalId || baseId, activePolicy) || null
    const callerEfforts = Array.isArray(availableTiers) && availableTiers.length ? sortEfforts(availableTiers) : null
    const supportedEfforts = !supportsEffort
      ? []
      : callerEfforts ||
        (is46Plus
          ? isOpus
            ? ['low', 'medium', 'high', 'xhigh', 'max']
            : ['low', 'medium', 'high', 'max']
          : ['low', 'medium', 'high'])
    const maxBudget = is46Plus ? 128000 : 64000
    const rowDefaultEffort =
      supportsEffort && row
        ? resolveGeminiDefaultEffort(resolved.canonicalId || baseId, {
            policy: activePolicy,
            availableTiers: supportedEfforts,
          }) || ''
        : ''
    const { media, tools } = buildMediaAndTools({ isImageOutputModel: false, isNonChat: false })
    return {
      id: resolved.canonicalId || String(modelId || '').trim(),
      base_id: baseId,
      provider: 'anthropic',
      family: 'claude',
      target: effectiveTarget,
      thinking: {
        supported: true,
        mode: supportsAdaptive ? 'adaptive_or_enabled' : 'enabled_only',
        wire_param: effectiveTarget === 'antigravity' ? 'anthropic_thinking' : 'thinkingBudget',
        supports_level: false,
        supports_budget: true,
        supports_adaptive: supportsAdaptive,
        supports_enabled: true,
        supports_effort: supportsEffort,
        supports_include_thoughts: true,
        can_disable: true,
        disable_strategy: 'disabled_object',
        supported_efforts: supportedEfforts,
        allowed_levels: [],
        min_effort: supportedEfforts[0] || '',
        max_effort: supportedEfforts.length ? supportedEfforts[supportedEfforts.length - 1] : '',
        default_effort:
          resolved.impliedEffort && resolved.impliedEffort !== 'none' ? resolved.impliedEffort : rowDefaultEffort,
        budget_range: { min: 1024, max: maxBudget, dynamic: null, zero_disables: true },
      },
      media,
      tools,
    }
  }

  // OpenAI-on-Antigravity (`ag-gpt-*`, `ag-o*`, etc.)
  const callerEfforts = Array.isArray(availableTiers) && availableTiers.length ? sortEfforts(availableTiers) : null
  const supportedEfforts = callerEfforts || ['low', 'medium', 'high']
  const { media, tools } = buildMediaAndTools({ isImageOutputModel: false, isNonChat: false })
  return {
    id: resolved.canonicalId || String(modelId || '').trim(),
    base_id: baseId,
    provider: 'openai',
    family: 'openai',
    target: effectiveTarget,
    thinking: {
      supported: true,
      mode: 'effort_only',
      wire_param: 'reasoning_effort',
      supports_level: false,
      supports_budget: false,
      supports_adaptive: false,
      supports_enabled: false,
      supports_effort: true,
      supports_include_thoughts: false,
      can_disable: true,
      disable_strategy: 'omit_or_strip',
      supported_efforts: supportedEfforts,
      allowed_levels: [],
      min_effort: supportedEfforts[0] || 'low',
      max_effort: supportedEfforts[supportedEfforts.length - 1] || 'high',
      default_effort: resolved.impliedEffort && resolved.impliedEffort !== 'none' ? resolved.impliedEffort : '',
      budget_range: null,
    },
    media,
    tools,
  }
}

/**
 * Convert arbitrary inbound thinking / effort / budget signals into the exact parameters
 * supported by the resolved target model, safely clamping or stripping unsupported forms.
 */
export function resolveThinkingFormatForModel(
  modelId,
  input = {},
  { target = 'gemini', policy: customPolicy = null, availableTiers = null, defaultEffort = undefined } = {},
) {
  const profile = resolveGeminiModelFormatProfile(modelId, {
    target,
    policy: customPolicy,
    availableTiers,
  })
  const th = profile.thinking
  const rawType = String(input?.thinkingType || input?.type || '')
    .trim()
    .toLowerCase()
  const rawEffortInput = input?.effort ?? input?.explicitEffort
  const hasRawEffortInput =
    rawEffortInput !== undefined && rawEffortInput !== null && String(rawEffortInput).trim() !== ''
  const rawEffortSignal = normalizeInboundEffortSignal(rawEffortInput ?? '')
  const rawImpliedSignal = normalizeInboundEffortSignal(
    input?.impliedEffort ?? extractImpliedModelEffort(input?.requestedModel || modelId) ?? '',
  )
  const hasRawBudgetInput = input?.budgetTokens !== undefined && input?.budgetTokens !== null
  const parsedBudget = hasRawBudgetInput ? Number(input.budgetTokens) : null
  const rawBudget = parsedBudget !== null && Number.isFinite(parsedBudget) ? parsedBudget : null
  const hasInvalidBudget = hasRawBudgetInput && (rawBudget === null || rawBudget < -1)
  const hasInvalidEffort = hasRawEffortInput && !rawEffortSignal
  const hasInvalidType = Boolean(rawType && !['enabled', 'adaptive', 'disabled', 'off', 'none'].includes(rawType))
  const hasInvalidInput = Boolean(
    input?.invalidFallback === true || hasInvalidEffort || hasInvalidBudget || hasInvalidType,
  )
  const hasExplicitInput = Boolean(
    input?.disabled === true ||
      rawType ||
      rawEffortSignal ||
      rawBudget !== null ||
      input?.enabled === true ||
      hasInvalidInput,
  )
  const explicitDisabled =
    input?.disabled === true ||
    rawType === 'disabled' ||
    rawType === 'off' ||
    rawType === 'none' ||
    rawEffortSignal === 'none' ||
    rawBudget === 0 ||
    (!hasExplicitInput && rawImpliedSignal === 'none')

  if (!th.supported) {
    return {
      supported: false,
      mode: 'none',
      disabled: true,
      effectiveEffort: '',
      thinkingConfig: null,
      anthropicThinking: null,
      outputEffort: null,
      reasoningEffort: null,
      strippedUnsupportedAdaptive: rawType === 'adaptive',
      strippedUnsupportedThinking: hasExplicitInput,
      profile,
    }
  }

  const includeThoughts = input?.includeThoughts !== false && input?.hideThinking !== true

  if (explicitDisabled) {
    const thinkingConfig =
      th.mode === 'level'
        ? { thinkingLevel: 'low', includeThoughts: false }
        : th.supports_budget
          ? { thinkingBudget: 0 }
          : null
    return {
      supported: true,
      mode: th.mode,
      disabled: true,
      effectiveEffort: 'none',
      thinkingConfig,
      anthropicThinking: th.supports_enabled || th.supports_adaptive ? { type: 'disabled' } : null,
      outputEffort: null,
      reasoningEffort: null,
      strippedUnsupportedAdaptive: false,
      strippedUnsupportedThinking: false,
      profile,
    }
  }

  const resolvedDefaultRaw = defaultEffort !== undefined ? defaultEffort : th.default_effort
  const normDefault =
    resolvedDefaultRaw === 'off' || resolvedDefaultRaw === null || resolvedDefaultRaw === ''
      ? ''
      : resolvedDefaultRaw === 'auto'
        ? DEFAULT_GEMINI_EFFORT
        : normalizeInboundEffortSignal(resolvedDefaultRaw) || DEFAULT_GEMINI_EFFORT

  const desiredEffortRaw =
    (rawEffortSignal && rawEffortSignal !== 'auto' ? rawEffortSignal : '') ||
    (rawBudget !== null && rawBudget > 0 ? effortFromThinkingBudget(rawBudget) : '') ||
    (rawImpliedSignal && rawImpliedSignal !== 'none' && rawImpliedSignal !== 'auto' ? rawImpliedSignal : '') ||
    (hasExplicitInput ? normDefault || DEFAULT_GEMINI_EFFORT : normDefault)

  if (!hasExplicitInput && (!desiredEffortRaw || desiredEffortRaw === 'none')) {
    return {
      supported: true,
      mode: th.mode,
      disabled: false,
      effectiveEffort: '',
      thinkingConfig: null,
      anthropicThinking: null,
      outputEffort: null,
      reasoningEffort: null,
      strippedUnsupportedAdaptive: false,
      strippedUnsupportedThinking: false,
      profile,
    }
  }

  const clampedEffort = th.supported_efforts.length
    ? clampEffortToSupported(desiredEffortRaw || DEFAULT_GEMINI_EFFORT, th.supported_efforts)
    : normalizeGeminiEffortToken(desiredEffortRaw) || DEFAULT_GEMINI_EFFORT

  let thinkingConfig = null
  if (th.mode === 'level') {
    const level = th.allowed_levels.length
      ? clampEffortToSupported(desiredEffortRaw || clampedEffort, th.allowed_levels)
      : clampedEffort
    thinkingConfig = { includeThoughts, thinkingLevel: level || 'low' }
  } else if (th.supports_budget) {
    const minB = th.budget_range?.min ?? 0
    const maxB = th.budget_range?.max ?? 24576
    const budget =
      rawBudget !== null && rawBudget > 0
        ? Math.max(minB > 0 ? minB : 1, Math.min(maxB, Math.round(rawBudget)))
        : thinkingBudgetFromEffort(desiredEffortRaw || clampedEffort, { minBudget: minB, maxBudget: maxB })
    thinkingConfig = { includeThoughts, thinkingBudget: budget }
  }

  const requestedAdaptive = rawType === 'adaptive' || rawEffortSignal === 'auto'
  const strippedUnsupportedAdaptive = requestedAdaptive && !th.supports_adaptive
  let anthropicThinking = null
  if (th.supports_adaptive && (requestedAdaptive || (!rawType && rawBudget === null))) {
    anthropicThinking = { type: 'adaptive' }
  } else if (th.supports_enabled) {
    const minB = Math.max(1024, th.budget_range?.min ?? 1024)
    const maxB = th.budget_range?.max ?? 64000
    const budget =
      rawBudget !== null && rawBudget > 0
        ? Math.max(minB, Math.min(maxB, Math.round(rawBudget)))
        : thinkingBudgetFromEffort(desiredEffortRaw || clampedEffort, { minBudget: minB, maxBudget: maxB })
    anthropicThinking = { type: 'enabled', budget_tokens: budget }
  }

  const outputEffort = th.supports_effort ? clampedEffort : null
  const reasoningEffort =
    clampEffortToSupported(desiredEffortRaw || clampedEffort, ['minimal', 'low', 'medium', 'high', 'xhigh']) || 'low'

  return {
    supported: true,
    mode: th.mode,
    disabled: false,
    effectiveEffort: clampedEffort,
    thinkingConfig,
    anthropicThinking,
    outputEffort,
    reasoningEffort,
    strippedUnsupportedAdaptive,
    strippedUnsupportedThinking: false,
    profile,
  }
}
