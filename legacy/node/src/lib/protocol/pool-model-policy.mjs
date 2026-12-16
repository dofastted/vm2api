export const POOL_MODEL_TOKEN_ANTHROPIC_NEW = '@anthropic:new'
export const POOL_MODEL_TOKEN_ANTHROPIC_LEGACY = '@anthropic:legacy'
export const POOL_MODEL_PRESET_TOKENS = Object.freeze([
  POOL_MODEL_TOKEN_ANTHROPIC_NEW,
  POOL_MODEL_TOKEN_ANTHROPIC_LEGACY,
])

const BARE_CLAUDE_ALIASES = Object.freeze({
  sonnet: 'claude-sonnet-5-5',
  opus: 'claude-opus-5',
  haiku: 'claude-haiku-4-5-20251001',
  fable: 'claude-fable-5',
})

function stripBracketSuffix(id) {
  return id.replace(/\[[^\]]*\]$/, '').trim()
}

export function canonicalizePoolModelId(raw) {
  const trimmed = String(raw || '').trim()
  if (!trimmed) return ''
  const bare = trimmed.split('/').filter(Boolean).pop() || trimmed
  const lower = stripBracketSuffix(bare).toLowerCase()
  if (!lower) return ''
  if (Object.hasOwn(BARE_CLAUDE_ALIASES, lower)) {
    return BARE_CLAUDE_ALIASES[lower]
  }
  if (lower.startsWith('claude-')) {
    return lower.replace(/(\d+)\.(\d+)/g, '$1-$2')
  }
  return lower
}

function isShortVersionDigits(token) {
  return /^\d{1,2}$/.test(token)
}

function isAlphaFamily(token) {
  return /^[a-z]+$/.test(token)
}

/**
 * Parse a Claude model identifier into `{ family, major, minor, canonical }`.
 * Minor version only accepts 1-2 digits so 8-digit release dates are never treated as minor numbers.
 */
export function parseClaudeModelIdentity(raw) {
  const canonical = canonicalizePoolModelId(raw)
  if (!canonical.startsWith('claude-')) return null
  const tokens = canonical.slice('claude-'.length).split('-').filter(Boolean)
  if (tokens.length < 2) return null

  if (isAlphaFamily(tokens[0]) && isShortVersionDigits(tokens[1])) {
    const family = tokens[0]
    const major = Number(tokens[1])
    const minor = tokens[2] && isShortVersionDigits(tokens[2]) ? Number(tokens[2]) : 0
    return { family, major, minor, canonical }
  }

  if (isShortVersionDigits(tokens[0])) {
    const major = Number(tokens[0])
    if (isShortVersionDigits(tokens[1]) && tokens[2] && isAlphaFamily(tokens[2])) {
      return { family: tokens[2], major, minor: Number(tokens[1]), canonical }
    }
    if (isAlphaFamily(tokens[1])) {
      return { family: tokens[1], major, minor: 0, canonical }
    }
  }

  return null
}

/**
 * Classify Anthropic models into `'new'` (>= 5-5) or `'legacy'` (< 5-5).
 * Returns `null` for non-Anthropic or unparseable model identifiers.
 */
export function classifyAnthropicModelTier(raw) {
  const parsed = parseClaudeModelIdentity(raw)
  if (!parsed) return null
  if (parsed.major > 5 || (parsed.major === 5 && parsed.minor >= 5)) {
    return 'new'
  }
  return 'legacy'
}

/**
 * Compare `(family, major, minor)` when both strings parse as Claude models.
 * Returns `null` when either input is not a recognized Claude model id.
 */
export function sameClaudeFamilyVersion(left, right) {
  const a = parseClaudeModelIdentity(left)
  const b = parseClaudeModelIdentity(right)
  if (!a || !b) return null
  return a.family === b.family && a.major === b.major && a.minor === b.minor
}

export function explicitPoolModelMatches(entry, model) {
  const e = canonicalizePoolModelId(entry)
  const m = canonicalizePoolModelId(model)
  if (!e || !m) return false
  if (e === '*' || e === m) return true
  if (sameClaudeFamilyVersion(e, m) === false) return false
  return m.startsWith(`${e}-`) || e.startsWith(`${m}-`)
}

export function normalizePoolAllowedModels(raw) {
  if (!Array.isArray(raw)) return []
  const seen = new Set()
  const out = []
  for (const item of raw) {
    const trimmed = String(item ?? '').trim()
    if (!trimmed) continue
    const lower = trimmed.toLowerCase()
    const normalized =
      lower === POOL_MODEL_TOKEN_ANTHROPIC_NEW || lower === POOL_MODEL_TOKEN_ANTHROPIC_LEGACY ? lower : trimmed
    const dedupeKey = normalized.toLowerCase()
    if (seen.has(dedupeKey)) continue
    seen.add(dedupeKey)
    out.push(normalized)
  }
  return out
}

export function poolAllowsModel(allowedModels, model) {
  const list = normalizePoolAllowedModels(allowedModels)
  if (list.length === 0) return true
  const target = String(model ?? '').trim()
  if (!target) return false
  for (const entry of list) {
    const lower = entry.toLowerCase()
    if (lower === '*') return true
    if (lower === POOL_MODEL_TOKEN_ANTHROPIC_NEW) {
      if (classifyAnthropicModelTier(target) === 'new') return true
      continue
    }
    if (lower === POOL_MODEL_TOKEN_ANTHROPIC_LEGACY) {
      if (classifyAnthropicModelTier(target) === 'legacy') return true
      continue
    }
    if (explicitPoolModelMatches(entry, target)) return true
  }
  return false
}
