import { REASONING_EFFORTS, firstNonEmptyEffort, isEmptyEffortValue, reasoningEffortOf } from './log-fields.mjs'

import { BETA_THINKING_DISPLAY_UPDATES } from './claude-code-betas.mjs'

import {
  normalizeThinkingByPolicy,
  getCapabilities,
  getModelEntry,
  getModelParams,
  hasForcedToolChoice,
  requiredAdaptiveThinking,
  canRepairAdaptiveThinking,
  clampEnabledThinkingBudget,
  resolvePlatformThinkingBudget,
  MIN_THINKING_BUDGET,
} from './model-policy.mjs'
import {
  anthropicContentIsEmpty,
  mergeConsecutiveAnthropicMessages,
  messageHasTurnControls,
  stripEmptyEffort,
} from './sanitize.mjs'

export { canRepairAdaptiveThinking, clampEnabledThinkingBudget, resolvePlatformThinkingBudget, MIN_THINKING_BUDGET }

/** `routing.compatibility.thinking_display`：缺省 summarized，显式 passthrough 才保留调用方的值。 */
export const THINKING_DISPLAY_MODES = ['summarized', 'passthrough']

export function thinkingDisplayMode(routing) {
  const raw = String(routing?.compatibility?.thinking_display ?? '')
    .trim()
    .toLowerCase()
  return raw === 'passthrough' ? 'passthrough' : 'summarized'
}

/**
 * OpenAI reasoning <-> Claude thinking mapping + model-aware normalize.
 * Official (Aug 2026):
 *   Adaptive: Opus 4.6+, Sonnet 4.6+, Opus 4.7/4.8/5, Sonnet 5, Fable 5, Mythos
 *   Manual enabled+budget only: Haiku 4.5, Sonnet/Opus 4.5 and earlier
 *   OAuth: Claude 5 / Fable / Opus 4.7+ keep thinking.enabled as-is.
 * Client RikkaHub etc. send adaptive even on Haiku -> 400; convert only there.
 */

const EFFORT_TO_BUDGET = {
  minimal: 1024,
  low: 2048,
  medium: 8192,
  high: 16384,
  xhigh: 32768,
  max: 32768,
  ultra: 65536,
}

const DEFAULT_FALLBACK_BUDGET = 4096

export function openaiReasoningToClaudeThinking(body) {
  const effort = firstNonEmptyEffort(
    body?.reasoning_effort,
    body?.reasoning && typeof body.reasoning === 'object' ? body.reasoning.effort : undefined,
  )
  if (effort === undefined) return null

  let e = String(effort).trim().toLowerCase()
  // Claude's public effort scale ends at xhigh; accept OpenAI's ultra alias
  // and preserve its intent at the highest Claude-compatible tier.
  if (e === 'ultra') e = 'xhigh'
  if (e === 'none' || e === 'off') {
    return { type: 'disabled' }
  }

  const budget = EFFORT_TO_BUDGET[e]
  if (budget) {
    return { type: 'enabled', budget_tokens: budget }
  }
  return { type: 'enabled', budget_tokens: EFFORT_TO_BUDGET.medium }
}

export function claudeThinkingToOpenAIReasoning(claude) {
  const texts = []
  for (const b of claude.content || []) {
    if (b.type === 'thinking' && b.thinking) texts.push(b.thinking)
    if (b.type === 'redacted_thinking') texts.push('[redacted_thinking]')
  }
  if (!texts.length) return null
  return texts.join('\n')
}

/** Models that accept thinking.type = "adaptive" */
export function modelSupportsAdaptiveThinking(model = '') {
  const m = String(model || '')
    .toLowerCase()
    .split('[')[0]
  if (!m) return false
  if (/haiku-5/.test(m)) return true
  if (m.includes('haiku')) return false
  if (/claude-3[.-]/.test(m)) return false
  // 4.5 family
  if (/claude-(sonnet|opus)-4-5/.test(m)) return false
  if (/claude-(sonnet|opus)-4-202/.test(m)) return false
  // bare claude-sonnet-4 / claude-opus-4 (pre-4.6)
  if (/claude-(sonnet|opus)-4$/.test(m)) return false
  // 4.6+
  if (/claude-(sonnet|opus)-4-[6-9]/.test(m)) return true
  if (/claude-(sonnet|opus)-4\.[6-9]/.test(m)) return true
  // 4.7 / 4.8 opus
  if (/claude-opus-4-[7-9]/.test(m)) return true
  // 5-series + fable/mythos
  if (/claude-(opus|sonnet|fable|mythos)-5/.test(m)) return true
  if (m.includes('fable') || m.includes('mythos')) return true
  return false
}

/**
 * Normalize body.thinking for the target model (mutates body).
 * - adaptive on unsupported (Haiku / 4.5) -> enabled + budget (keep thinking intent)
 * - enabled is kept on Claude 5 / Fable / Opus 4.7+ (OAuth passthrough)
 */
export function normalizeThinkingForModel(body = {}) {
  // Prefer model-policy matrix; fall back to hardcoded heuristics if policy unavailable
  try {
    return normalizeThinkingByPolicy(body)
  } catch (error) {
    if (error?.code === 'thinking_incompatible') throw error
    /* fall through */
  }
  if (!body || typeof body !== 'object') return body
  const thinking = body.thinking
  if (!thinking || typeof thinking !== 'object') return body
  const model = body.model || ''
  const type = String(thinking.type || '').toLowerCase()

  if (type === 'adaptive' && !modelSupportsAdaptiveThinking(model)) {
    const explicitBudget = Number(thinking.budget_tokens)
    const budget =
      Number.isFinite(explicitBudget) && explicitBudget > 0
        ? explicitBudget
        : resolvePlatformThinkingBudget(body, DEFAULT_FALLBACK_BUDGET)
    body.thinking = { type: 'enabled', budget_tokens: budget }
    return clampEnabledThinkingBudget(body)
  }

  return clampEnabledThinkingBudget(body)
}

const OFFICIAL_THINKING_DISPLAY = 'omitted'

/** TUI sends `updates` and its beta. `--print` / sdk-cli omits the display token's pair and sends `omitted`. */
export function officialThinkingDisplay(entrypoint = 'sdk-cli') {
  return entrypoint === 'cli' ? 'updates' : OFFICIAL_THINKING_DISPLAY
}

function betaHeaderHas(header, token) {
  if (!header || !token) return false
  return String(header)
    .split(',')
    .map((part) => part.trim())
    .includes(token)
}

/**
 * `updates` requires thinking-display-updates-2026-08-18.
 * Rebuilt setup-token and mimicry headers omit that token, and upstream then
 * 400s unless display is summarized or omitted. Keep `updates` only when the
 * outbound header still declares the beta.
 */
export function downgradeUngatedThinkingDisplay(body = {}, anthropicBetaHeader = '') {
  if (!body || typeof body !== 'object') return body
  const thinking = body.thinking
  if (!thinking || typeof thinking !== 'object') return body
  if (
    String(thinking.display ?? '')
      .trim()
      .toLowerCase() !== 'updates'
  )
    return body
  if (betaHeaderHas(anthropicBetaHeader, BETA_THINKING_DISPLAY_UPDATES)) return body
  return { ...body, thinking: { ...thinking, display: OFFICIAL_THINKING_DISPLAY } }
}

const HIDDEN_THINKING_DISPLAYS = new Set(['omitted', 'updates'])

/**
 * `summarized` (the default) asks for a readable summary whenever the caller
 * turned thinking on but hid it: explicit `omitted` or `updates`, no display
 * at all, or no display on a model whose default is `omitted`. Other values
 * and `disabled` stay untouched. `passthrough` sends the caller's choice.
 * Never mutates the input.
 */
export function applyThinkingDisplay(body, mode) {
  if (mode !== 'summarized' || !body || typeof body !== 'object') return body
  const thinking = body.thinking
  if (!thinking || typeof thinking !== 'object') return body
  const type = String(thinking.type || '')
    .trim()
    .toLowerCase()
  if (type !== 'adaptive' && type !== 'enabled') return body
  const display = String(thinking.display ?? '')
    .trim()
    .toLowerCase()
  if (display === 'summarized') return body
  const hidden = HIDDEN_THINKING_DISPLAYS.has(display)
  const unset = !display
  if (!hidden && !unset) return body
  return { ...body, thinking: { ...thinking, display: 'summarized' } }
}

function thinkingNeedsOfficialDisplay(thinking) {
  if (!thinking || typeof thinking !== 'object') return false
  const type = String(thinking.type || '').toLowerCase()
  if (type !== 'adaptive' && type !== 'enabled') return false
  const display = thinking.display
  return display == null || String(display).trim() === ''
}

function supportsAdaptiveDefault(model) {
  const entry = getModelEntry(model)
  return entry._heuristic ? modelSupportsAdaptiveThinking(model) : entry.capabilities.supports_adaptive === true
}

/** Official 2.1.241 unofficial fill: missing thinking → adaptive+omitted; missing display only → omitted. Never overwrite caller display. Forced tool_choice cannot carry adaptive thinking, so a third-party omit stays omitted. */
export function ensureUnofficialAdaptiveThinking(body = {}) {
  if (!body || typeof body !== 'object') return body
  if (body.thinking == null) {
    if (hasForcedToolChoice(body) || !supportsAdaptiveDefault(body.model)) return body
    return { ...body, thinking: { type: 'adaptive', display: OFFICIAL_THINKING_DISPLAY } }
  }
  if (!thinkingNeedsOfficialDisplay(body.thinking)) return body
  return { ...body, thinking: { ...body.thinking, display: OFFICIAL_THINKING_DISPLAY } }
}
/** Native fill must be explicit because the CLI supplies its own default for omitted thinking. */
export function ensureOfficialPrintThinking(body = {}, entrypoint = 'sdk-cli') {
  if (!body || typeof body !== 'object') return body
  const required = requiredAdaptiveThinking(body)
  if (required) return { ...body, thinking: { display: officialThinkingDisplay(entrypoint), ...required } }
  if (body.thinking != null) return body
  if (hasForcedToolChoice(body)) {
    return getCapabilities(body.model).requires_adaptive === true ? body : { ...body, thinking: { type: 'disabled' } }
  }
  if (!supportsAdaptiveDefault(body.model)) return body
  return { ...body, thinking: { type: 'adaptive', display: officialThinkingDisplay(entrypoint) } }
}

export function modelSupportsEffort(model = '') {
  try {
    return getCapabilities(model)?.supports_effort === true
  } catch {
    const m = String(model || '').toLowerCase()
    if (!m) return false
    if (m.includes('haiku')) return false
    if (/claude-(sonnet|opus)-4-5/.test(m)) return false
    return true
  }
}

/** Haiku / 4.5 reject output_config.effort even with the effort beta. */
export function stripUnsupportedEffort(body = {}) {
  if (!body || typeof body !== 'object') return body
  if (modelSupportsEffort(body.model)) return body
  let out = body
  if (
    body.output_config &&
    typeof body.output_config === 'object' &&
    Object.prototype.hasOwnProperty.call(body.output_config, 'effort')
  ) {
    const next = { ...body.output_config }
    delete next.effort
    if (Object.keys(next).length === 0) {
      out = { ...body }
      delete out.output_config
    } else {
      out = { ...body, output_config: next }
    }
  }
  if (!Array.isArray(out.messages)) return out
  let messagesChanged = false
  const messages = []
  for (const message of out.messages) {
    if (
      !message?.output_config ||
      typeof message.output_config !== 'object' ||
      !Object.prototype.hasOwnProperty.call(message.output_config, 'effort')
    ) {
      messages.push(message)
      continue
    }
    messagesChanged = true
    const nextConfig = { ...message.output_config }
    delete nextConfig.effort
    const nextMessage = { ...message }
    if (Object.keys(nextConfig).length === 0) delete nextMessage.output_config
    else nextMessage.output_config = nextConfig
    if (anthropicContentIsEmpty(nextMessage.content) && !messageHasTurnControls(nextMessage)) continue
    messages.push(nextMessage)
  }
  if (!messagesChanged) return out
  return { ...out, messages: mergeConsecutiveAnthropicMessages(messages) }
}

/** Resolve model default effort: panel default_effort, else catalog default, else high. */
export function resolveModelDefaultEffort(model) {
  let configured
  try {
    configured = getModelParams(model)?.default_effort
  } catch {
    configured = undefined
  }
  if (configured === 'off') return 'off'
  const normalized = typeof configured === 'string' ? configured.trim().toLowerCase() : ''
  if (normalized) return normalized
  return catalogEffort(model) || 'high'
}

/** Official fill: missing or empty output_config.effort. `default_effort: off` adds nothing. */
export function ensureUnofficialEffortHigh(body = {}) {
  if (!body || typeof body !== 'object') return body
  if (!modelSupportsEffort(body.model)) return stripUnsupportedEffort(body)
  const cleaned = stripEmptyEffort(body)
  const effort = resolveModelDefaultEffort(cleaned.model)
  if (effort === 'off') return cleaned
  if (cleaned.output_config && typeof cleaned.output_config === 'object') {
    if (!isEmptyEffortValue(cleaned.output_config.effort)) return cleaned
    return { ...cleaned, output_config: { ...cleaned.output_config, effort } }
  }
  return { ...cleaned, output_config: { effort } }
}

// Same order as cli-node getDefaultEffortForModel: longer ids first.
const CATALOG_EFFORT = [
  ['haiku-5', 'medium'],
  ['sonnet-5-5', 'medium'],
  ['sonnet-5', 'high'],
  ['sonnet-4-6', 'high'],
  ['opus-5-5', 'medium'],
  ['opus-5', 'high'],
  ['opus-4-8', 'high'],
  ['opus-4-7', 'xhigh'],
  ['opus-4-6', 'xhigh'],
  ['fable-5-2', 'medium'],
  ['fable-5-1', 'high'],
  ['fable-5', 'high'],
  ['mythos-5-2', 'medium'],
  ['mythos-5-1', 'high'],
]

function catalogEffort(model) {
  const id = String(model || '').toLowerCase()
  const hit = CATALOG_EFFORT.find(([needle]) => id.includes(needle))
  return hit ? hit[1] : null
}

/**
 * Effort column. Caller or outbound field wins. Otherwise the level cli-node
 * attaches: panel default_effort, else the catalog default. `off` stays null.
 * Models that reject effort stay null.
 */
export function loggedReasoningEffort(body) {
  const explicit = reasoningEffortOf(body)
  if (explicit) return explicit
  if (!body || typeof body !== 'object' || !modelSupportsEffort(body.model)) return null
  const effort = resolveModelDefaultEffort(body.model)
  if (effort === 'off') return null
  return REASONING_EFFORTS.has(effort) ? effort : null
}
