import crypto from 'node:crypto'
import {
  anthropicContentIsEmpty,
  dropEmptySystemControlTurns,
  isSmallTextTurn,
  liftMidConversationSystemMessages,
  mergeConsecutiveAnthropicMessages,
  messageHasTurnControls,
  reanchorStrandedSystemTurns,
  stripEmptyEffort,
  stripIllegalContentFields,
  sanitizeAnthropicBody,
} from './sanitize.mjs'
import { isAnthropicServerTool } from './web-search.mjs'
import {
  normalizeThinkingForModel,
  ensureUnofficialAdaptiveThinking,
  ensureUnofficialEffortHigh,
  downgradeUngatedThinkingDisplay,
} from './thinking.mjs'
import {
  applyMaxTokensCap,
  applyModelRequestRules,
  getCapabilities,
  isHaiku55Model,
  isOpus55Model,
  validateBetweenToolsThinking,
} from './model-policy.mjs'
import { ensureOutputConfigSchema, rectifyUnofficialRequest } from './request-rectifier.mjs'
import {
  DEFAULT_CACHE_TTL,
  applyCacheBreakpoints,
  repairCacheBreakpointsInPlace,
  stripCacheScopeFields,
} from './cache-ttl.mjs'
import { normalizeImageContentBlocks } from './images.mjs'
import { normalizeToolInputSchemas } from './tool-input-schema.mjs'
import { isOfficialClaudeToolName } from '../identity/official-cc-verifier.mjs'

const TOOL_NAME = /^[A-Za-z0-9_-]{1,64}$/

function clone(value) {
  return structuredClone(value)
}

function emptyText(block) {
  return block?.type === 'text' && String(block.text || '').length === 0
}

function isZeroInjectEmptyIdentity(system, index, block) {
  if (index !== 1 || !emptyText(block)) return false
  const first = system?.[0]
  const text = typeof first === 'string' ? first : String(first?.text || '')
  return /^\s*x-anthropic-billing-header:/i.test(text)
}

function cleanContent(content, { keepEmptyIdentity = false } = {}) {
  if (!Array.isArray(content)) return content
  return stripIllegalContentFields(content)
    .map((block) => {
      if (!block || typeof block !== 'object') return block
      if (block.type === 'tool_result' && Array.isArray(block.content)) {
        return { ...block, content: cleanContent(block.content) }
      }
      return block
    })
    .filter(
      (block, index) => !emptyText(block) || (keepEmptyIdentity && isZeroInjectEmptyIdentity(content, index, block)),
    )
}

function normalizeCacheTTL(_body) {
  // Official 2.1.241 uses ephemeral 1h. Do not coerce 1h back to 5m.
}

export function enforceCacheLimit(body, maximum = 4) {
  repairCacheBreakpointsInPlace(body, { limit: maximum })
}

const CLEAR_THINKING_EDIT = Object.freeze({
  type: 'clear_thinking_20251015',
  keep: 'all',
})

const DUMMY_THINKING_SIGNATURES = new Set(['', 'skip_thought_signature_validator'])

export function hasUsableThinkingSignature(signature) {
  const value = String(signature || '').trim()
  // Truncated SSE signatures look present but fail the Anthropic checksum.
  if (!value || value.length < 24) return false
  return !DUMMY_THINKING_SIGNATURES.has(value)
}
function signedThinkingModel(model = '') {
  if (isOpus55Model(model) || isHaiku55Model(model)) return true
  const bare = String(model || '')
    .split('[')[0]
    .split('/')
    .filter(Boolean)
    .pop()
  return /^claude-(?:sonnet-5[-.][56]|opus-5[-.]6)(?=-|$)/i.test(bare || '')
}

/** 5.5 accepts any non-dummy signature. Length is not a checksum. */
function hasNonDummyThinkingSignature(signature) {
  const value = String(signature || '').trim()
  return value.length > 0 && !DUMMY_THINKING_SIGNATURES.has(value)
}

function dropSignedThinkingChain(messages) {
  return messages.map((message) => {
    if (!Array.isArray(message?.content)) return message
    let dropped = false
    const content = []
    for (const block of message.content) {
      const type = block?.type
      if (
        type === 'thinking' ||
        type === 'redacted_thinking' ||
        (type == null && block && Object.hasOwn(block, 'thinking'))
      ) {
        dropped = true
        continue
      }
      content.push(block)
    }
    if (!dropped) return message
    return { ...message, content }
  })
}

function thinkingModeEnabled(body) {
  const type = String(body?.thinking?.type || '').toLowerCase()
  return type === 'enabled' || type === 'adaptive'
}

/** Anthropic accepts temperature / top_p in [0,1]; top_k is a positive integer. */
const SAMPLING_RANGES = { temperature: [0, 1], top_p: [0, 1] }

/**
 * Clean the caller's sampling values before any thinking rule looks at them:
 * out-of-range numbers are clamped into the legal interval, numeric strings
 * become numbers, and anything that is not a finite number is dropped so the
 * OAuth defaults can refill it. Upstream 400s on each of those shapes.
 */
function normalizeSamplingRanges(body) {
  for (const [key, [low, high]] of Object.entries(SAMPLING_RANGES)) {
    if (!Object.prototype.hasOwnProperty.call(body, key)) continue
    const raw = body[key]
    if (raw === null || raw === undefined || raw === '' || typeof raw === 'boolean') {
      delete body[key]
      continue
    }
    const value = Number(raw)
    if (!Number.isFinite(value)) {
      delete body[key]
      continue
    }
    body[key] = Math.min(high, Math.max(low, value))
  }
  if (Object.prototype.hasOwnProperty.call(body, 'top_k')) {
    const value = Number(body.top_k)
    if (!Number.isFinite(value) || value < 1) delete body.top_k
    else body.top_k = Math.floor(value)
  }
  return body
}

/** Thinking types upstream reads as "reasoning is on", so sampling is locked. */
const SAMPLING_LOCKED_THINKING = new Set(['enabled', 'adaptive', 'between_tools'])

/**
 * `between_tools` is a thinking mode too: `responsesToClaude` injects it when a
 * caller asks for effort `off`, and upstream then rejects the caller's own
 * temperature. A `requires_adaptive` model reasons even when the body carries
 * no thinking at all, so its sampling is locked on shape alone. `effort` alone
 * does not: on adaptive models an omitted `thinking` means no thinking, and the
 * caller's own temperature / top_p / top_k stay valid.
 */
function thinkingLocksSampling(body) {
  const type = String(body?.thinking?.type || '').toLowerCase()
  if (SAMPLING_LOCKED_THINKING.has(type)) return true
  try {
    return getCapabilities(body?.model).requires_adaptive === true
  } catch {
    return false
  }
}

/** Remove every sampling field; `drop` retries send none of them at all. */
function stripSampling(body) {
  for (const key of ['temperature', 'top_p', 'top_k']) {
    if (Object.prototype.hasOwnProperty.call(body, key)) delete body[key]
  }
  return body
}

/**
 * Anthropic: a thinking request only accepts temperature=1 and rejects
 * top_p / top_k. Real Claude Code sends temperature: 1, so the value is
 * pinned rather than omitted. Illegal values are corrected, never forwarded.
 *
 * `drop` is the retry after an upstream refused the sampling fields themselves
 * rather than their values: pinning temperature=1 would be refused again, so
 * the mimicry value gives way and the request carries no sampling at all.
 */
export function alignSamplingWithThinking(body = {}, { drop = false } = {}) {
  if (!body || typeof body !== 'object') return body
  if (drop) return stripSampling(body)
  const out = normalizeSamplingRanges(body)
  if (!thinkingLocksSampling(out)) return out
  if (out.temperature !== 1) out.temperature = 1
  if (Object.prototype.hasOwnProperty.call(out, 'top_p')) delete out.top_p
  if (Object.prototype.hasOwnProperty.call(out, 'top_k')) delete out.top_k
  return out
}

/**
 * Drop history thinking blocks Anthropic would reject.
 * For Opus / Sonnet / Haiku 5.5, one invalid block drops the whole
 * signed chain, including later valid thinking and redacted_thinking. Turns
 * left with no content are dropped. redacted_thinking stays when it carries
 * data on 5.5, otherwise when its signature is usable. The preserve path
 * (cli-hop first hop, default HTTP hop) skips the chain rule and keeps a
 * signed block as-is, empty text and redacted_thinking included. A thinking
 * block without a usable signature (missing, empty, shorter than 24, dummy)
 * is dropped instead of forwarded with an empty signature.
 */
function thinkingBlockDedupeKey(block) {
  if (block?.type === 'thinking') {
    const signature = typeof block.signature === 'string' ? block.signature.trim() : ''
    if (!signature) return null
    return `t\0${signature}\0${typeof block.thinking === 'string' ? block.thinking : ''}`
  }
  if (block?.type === 'redacted_thinking') {
    const data = typeof block.data === 'string' ? block.data.trim() : ''
    return data ? `r\0${data}` : null
  }
  return null
}

export function stripInvalidThinkingBlocks(body = {}, { preserveThinkingBlocks = false } = {}) {
  if (!Array.isArray(body.messages)) return body
  const betweenTools = body.thinking?.type === 'between_tools'
  const keepSigned = thinkingModeEnabled(body) || betweenTools
  const chainModel = !preserveThinkingBlocks && (betweenTools || signedThinkingModel(body.model))
  let changed = false
  let chainBroken = false
  const messages = body.messages.map((message) => {
    if (!Array.isArray(message?.content)) return message
    const content = []
    const seenThinking = new Set()
    let filteredThis = false
    const pushUniqueThinking = (block) => {
      const key = thinkingBlockDedupeKey(block)
      if (key && seenThinking.has(key)) {
        changed = true
        filteredThis = true
        return
      }
      if (key) seenThinking.add(key)
      content.push(block)
    }
    for (const block of message.content) {
      const type = block?.type
      if (type === 'thinking' || type === 'redacted_thinking') {
        if ((keepSigned || preserveThinkingBlocks) && message.role === 'assistant') {
          // Omitted thinking keeps empty text; redacted thinking keeps encrypted data.
          if (preserveThinkingBlocks) {
            if (type === 'redacted_thinking' || hasUsableThinkingSignature(block.signature)) {
              pushUniqueThinking(block)
            } else {
              changed = true
              filteredThis = true
            }
            continue
          }
          if (chainModel && chainBroken) {
            changed = true
            filteredThis = true
            continue
          }
          if (type === 'redacted_thinking' && chainModel && String(block.data || '').trim()) {
            pushUniqueThinking(block)
            continue
          }
          const signed = chainModel
            ? hasNonDummyThinkingSignature(block.signature)
            : hasUsableThinkingSignature(block.signature)
          if (signed) {
            pushUniqueThinking(block)
            continue
          }
          if (chainModel) chainBroken = true
        }
        changed = true
        filteredThis = true
        continue
      }
      if (type == null && block && Object.hasOwn(block, 'thinking')) {
        changed = true
        filteredThis = true
        if (chainModel) chainBroken = true
        continue
      }
      content.push(block)
    }
    return filteredThis ? { ...message, content } : message
  })
  const stripped = chainBroken ? dropSignedThinkingChain(messages) : messages
  if (!changed && !chainBroken) return dropEmptySystemControlTurns(body)
  const withoutEmpty = stripped.filter(
    (message) => !anthropicContentIsEmpty(message?.content) || messageHasTurnControls(message),
  )
  return dropEmptySystemControlTurns({ ...body, messages: reanchorStrandedSystemTurns(withoutEmpty) })
}

/**
 * Rewrite history thinking / redacted_thinking blocks: `map(block, message)`
 * returns the block to keep it, a replacement block, or null to drop it;
 * every other block of the turn stays. A turn left empty goes and its
 * neighbours merge. Returns the body unchanged when nothing changed.
 * @returns {{ body: object, changed: number }}
 */
export function mapThinkingBlocks(body = {}, map = () => null) {
  if (!Array.isArray(body?.messages)) return { body, changed: 0 }
  let changed = 0
  const messages = body.messages.map((message) => {
    if (!Array.isArray(message?.content)) return message
    let touched = false
    const content = []
    for (const block of message.content) {
      const type = block?.type
      const next = type === 'thinking' || type === 'redacted_thinking' ? map(block, message) : block
      if (next === block) {
        content.push(block)
        continue
      }
      touched = true
      changed += 1
      if (next) content.push(next)
    }
    return touched ? { ...message, content } : message
  })
  if (!changed) return { body, changed }
  const withoutEmpty = messages.filter(
    (message) => !anthropicContentIsEmpty(message?.content) || messageHasTurnControls(message),
  )
  return { body: { ...body, messages: reanchorStrandedSystemTurns(withoutEmpty) }, changed }
}
export const CONTEXT_MANAGEMENT_BETA = 'context-management-2025-06-27'
export const PROMPT_CACHING_SCOPE_BETA = 'prompt-caching-scope-2026-01-05'
export const MID_CONVERSATION_SYSTEM_BETA = 'mid-conversation-system-2026-04-07'

export function modelSupportsContextManagement(modelId = '') {
  const caps = getCapabilities(modelId)
  if (caps?.supports_context_management === false) return false
  const id = String(modelId || '')
  if (/haiku/i.test(id) && !/haiku-5/i.test(id)) return false
  return true
}

/**
 * Docs list: Fable 5 / 5.1 / 5.2, Mythos 5 / 5.1 / 5.2, Opus 5.5 / 5 / 4.8, Sonnet 5.5, Haiku 5.5.
 * Sonnet 5, Haiku 4.5 and other Claude 4.x reject mid-conversation `role=system` (400).
 */
export function modelSupportsMidConversationSystem(modelId = '') {
  const id = String(modelId || '')
    .trim()
    .toLowerCase()
    .replace(/\[1m\]$/i, '')
  return /^claude-(?:(?:fable|mythos)-5(?:[-.](?:1|2))?|opus-(?:5(?:[-.]5)?|4[-.]8)|(?:sonnet|haiku)-5[-.]5)(?:-|$)/.test(
    id,
  )
}

/**
 * Official Claude Code request default (not the response `{ applied_edits: [] }`).
 * Third-party / unofficial: fill only when missing AND thinking is enabled/adaptive.
 * Never overwrite a caller-supplied context_management. No thinking → skip
 * (clear_thinking_20251015 400s if thinking is off). Haiku / unsupported
 * models drop the field; final beta sanitize may still strip it later.
 */
export function ensureClearThinkingContextManagement(body = {}) {
  // 不支持的模型（Haiku）即使没开 thinking 也要删掉调用方带的 context_management：
  // cli-hop 会先把 Haiku 的 thinking 固定为 disabled，且跳过后面的 beta 清洗，
  // 这里若提前返回，clear_thinking 就会漏到上游，导致槽内 CLI 被杀。
  if (!modelSupportsContextManagement(body.model)) {
    if (body.context_management == null) return body
    const out = { ...body }
    delete out.context_management
    return out
  }
  if (!thinkingModeEnabled(body)) return body
  if (body.context_management != null) return body
  return {
    ...body,
    context_management: { edits: [{ ...CLEAR_THINKING_EDIT }] },
  }
}

export const FAST_MODE_BETA = 'fast-mode-2026-02-01'

/** Opus 5.5 / Opus 5 / Opus 4.8 accept `speed: "fast"`; 4.7 errors, 4.6 silently runs standard. */
export function modelSupportsFastMode(model = '') {
  const m = String(model || '').toLowerCase()
  if (!m.includes('opus')) return false
  if (/opus-5[-.]6(?![0-9])/.test(m)) return false
  return /opus-5(?![0-9])/.test(m) || /opus-4[-.]8(?![0-9])/.test(m)
}

export function wantsFastMode(body = {}) {
  return (
    String(body?.speed ?? '')
      .trim()
      .toLowerCase() === 'fast' && modelSupportsFastMode(body?.model)
  )
}

/** Add the fast-mode beta when the body asks for fast on a supported model (mimicry drops client betas). */
export function ensureFastModeBeta(header = '', body = {}) {
  if (!wantsFastMode(body) || anthropicBetaTokensContains(header, FAST_MODE_BETA)) return header
  return header ? `${header},${FAST_MODE_BETA}` : FAST_MODE_BETA
}

export function anthropicBetaTokensContains(header, token) {
  if (!header || !token) return false
  return String(header)
    .split(',')
    .map((part) => part.trim())
    .includes(token)
}

/**
 * Keep context_management only when the beta is present.
 * Haiku (and any hop without prompt-caching-scope) must drop cache_control.scope
 * or Anthropic 400s Extra inputs.
 * Haiku / hops without mid-conversation-system must lift messages[].role=system
 * or Anthropic 400s `role 'system' is not supported on this model`.
 */
export function sanitizeAnthropicBodyForBetaTokens(body = {}, anthropicBetaHeader = '') {
  if (!body || typeof body !== 'object') return body
  let out = body
  if (
    Object.prototype.hasOwnProperty.call(out, 'context_management') &&
    !anthropicBetaTokensContains(anthropicBetaHeader, CONTEXT_MANAGEMENT_BETA)
  ) {
    out = { ...out }
    delete out.context_management
  }
  if (!anthropicBetaTokensContains(anthropicBetaHeader, PROMPT_CACHING_SCOPE_BETA)) {
    out = stripCacheScopeFields(out)
  }
  // `speed` needs the fast-mode beta; without it the request 400s instead of running standard.
  if (
    Object.prototype.hasOwnProperty.call(out, 'speed') &&
    (!anthropicBetaTokensContains(anthropicBetaHeader, FAST_MODE_BETA) || !modelSupportsFastMode(out.model))
  ) {
    out = { ...out }
    delete out.speed
  }
  const allowMidSystem =
    modelSupportsMidConversationSystem(out.model) &&
    anthropicBetaTokensContains(anthropicBetaHeader, MID_CONVERSATION_SYSTEM_BETA)
  if (
    !allowMidSystem &&
    Array.isArray(out.messages) &&
    out.messages.some((message) => {
      const role = String(message?.role || '')
        .trim()
        .toLowerCase()
      return role === 'system' || role === 'developer'
    })
  ) {
    out = liftMidConversationSystemMessages(out)
  }
  out = dropEmptySystemControlTurns(out)
  return downgradeUngatedThinkingDisplay(out, anthropicBetaHeader)
}

/** Fill missing Claude OAuth body defaults for temperature and tools. */
export function ensureClaudeOAuthBodyDefaults(body = {}, { dropSampling = false } = {}) {
  const out = body && typeof body === 'object' ? body : {}
  // A drop retry must not refill what the upstream just refused.
  if (!dropSampling && out.temperature == null) out.temperature = 1
  if (!Array.isArray(out.tools)) out.tools = []
  if (out.tools.length === 0 && out.tool_choice) delete out.tool_choice
  return out
}

/**
 * `cacheBreakpoints` is opt-in: only the outbound assembly passes it, so probe
 * and count-token helpers keep their existing byte shape. Injection must run
 * before enforceCacheLimit or a body could ship more than four markers.
 */
export function prepareAnthropicRequest(
  body = {},
  {
    cacheControlLimit = 4,
    unofficial = false,
    cacheBreakpoints = null,
    cacheTtl = DEFAULT_CACHE_TTL,
    inbound = null,
    preserveThinkingBlocks = false,
    dropSampling = false,
  } = {},
) {
  let out = clone(body)
  // Model-aware thinking normalize (adaptive ↔ enabled) before other policy
  normalizeThinkingForModel(out)
  out = applyModelRequestRules(out)
  applyMaxTokensCap(out)
  if (unofficial) {
    out = ensureUnofficialAdaptiveThinking(out)
    out = ensureUnofficialEffortHigh(out)
    validateBetweenToolsThinking(out)
    out = rectifyUnofficialRequest(out)
  } else {
    out = stripEmptyEffort(out)
    out = ensureOutputConfigSchema(out)
  }
  if (Array.isArray(out.system)) {
    out.system = cleanContent(out.system, { keepEmptyIdentity: true })
  }
  if (Array.isArray(out.messages)) {
    out.messages = out.messages.map((message) => ({
      ...message,
      content: cleanContent(normalizeImageContentBlocks(message?.content)),
    }))
  }
  const stripped = stripInvalidThinkingBlocks(out, { preserveThinkingBlocks })
  if (stripped.messages) out.messages = stripped.messages
  out = ensureClearThinkingContextManagement(out)
  out = alignSamplingWithThinking(out, { drop: dropSampling })
  out = ensureClaudeOAuthBodyDefaults(out, { dropSampling })
  if (cacheBreakpoints) {
    out = applyCacheBreakpoints(out, { ttl: cacheTtl, config: cacheBreakpoints, inbound })
  }
  normalizeCacheTTL(out)
  enforceCacheLimit(out, cacheControlLimit)
  return out
}

function allocateToolName(name, used, { rewrite = true } = {}) {
  const original = String(name || '')
  const legal = TOOL_NAME.test(original)
  if ((!rewrite || legal) && legal && !used.has(original)) {
    used.add(original)
    return original
  }
  const digest = crypto.createHash('sha256').update(original).digest('hex').slice(0, 16)
  let candidate = `kin_tool_${digest}`
  let suffix = 1
  while (used.has(candidate) || !TOOL_NAME.test(candidate)) {
    candidate = `kin_tool_${digest}_${suffix++}`
  }
  used.add(candidate)
  return candidate
}
function rejectToolNames(message) {
  const error = new Error(message)
  error.status = 400
  error.body = { type: 'error', error: { type: 'invalid_request_error', code: 'invalid_tool_name', message } }
  throw error
}

function canonicalServerTools(tools) {
  const seen = new Map()
  const kept = []
  for (const tool of tools) {
    if (!isAnthropicServerTool(tool)) {
      kept.push(tool)
      continue
    }
    const name = String(tool?.name || '')
    if (!TOOL_NAME.test(name)) rejectToolNames(`Server tool name '${name}' is not valid.`)
    const previous = seen.get(name)
    if (!previous) {
      seen.set(name, tool)
      kept.push(tool)
      continue
    }
    if (JSON.stringify(previous) !== JSON.stringify(tool)) {
      rejectToolNames(`Server tool '${name}' is declared more than once with different options.`)
    }
  }
  return kept
}

export function rewriteToolNames(body = {}, { enabled = true } = {}) {
  if (!Array.isArray(body.tools) || body.tools.length === 0) {
    return { body, reverse: {} }
  }
  const out = clone(body)
  const used = new Set()
  out.tools = canonicalServerTools(out.tools)
  for (const tool of out.tools) {
    if (isAnthropicServerTool(tool)) used.add(String(tool.name))
  }
  const reverse = {}
  const declarations = new Map()
  out.tools = out.tools.map((tool) => {
    if (isAnthropicServerTool(tool)) return tool
    const original = String(tool?.name || '')
    const rewritten = allocateToolName(original, used, { rewrite: enabled })
    const queue = declarations.get(original) || []
    queue.push(rewritten)
    declarations.set(original, queue)
    reverse[rewritten] = original
    return { ...tool, name: rewritten }
  })
  const canonical = new Map([...declarations].map(([original, names]) => [original, names[0]]))
  if (out.tool_choice?.name && canonical.has(out.tool_choice.name)) {
    out.tool_choice = { ...out.tool_choice, name: canonical.get(out.tool_choice.name) }
  }
  if (Array.isArray(out.messages)) {
    out.messages = out.messages.map((message) => {
      if (!Array.isArray(message?.content)) return message
      return {
        ...message,
        content: message.content.map((block) => {
          if (block?.type === 'tool_use' && canonical.has(block.name)) {
            return { ...block, name: canonical.get(block.name) }
          }
          return block
        }),
      }
    })
  }
  return { body: out, reverse }
}

function mapToolReferenceList(refs, mapName) {
  let changed = false
  const next = refs.map((ref) => {
    if (!ref || typeof ref !== 'object' || typeof ref.tool_name !== 'string') return ref
    const tool_name = mapName(ref.tool_name)
    if (tool_name === ref.tool_name) return ref
    changed = true
    return { ...ref, tool_name }
  })
  return { list: changed ? next : refs, changed }
}

function restoreToolReferenceName(toolName, reverse) {
  return typeof toolName === 'string' && reverse[toolName] ? reverse[toolName] : toolName
}

function restoreToolNameBlock(block, reverse) {
  if (!block || typeof block !== 'object') return block
  if (block.type === 'tool_use' && reverse[block.name]) {
    return { ...block, name: reverse[block.name] }
  }
  if (block.type === 'tool_search_tool_result') {
    let next = block
    let changed = false
    if (Array.isArray(block.tool_references)) {
      const mapped = mapToolReferenceList(block.tool_references, (name) => restoreToolReferenceName(name, reverse))
      if (mapped.changed) {
        next = { ...next, tool_references: mapped.list }
        changed = true
      }
    }
    if (block.content && typeof block.content === 'object' && Array.isArray(block.content.tool_references)) {
      const mapped = mapToolReferenceList(block.content.tool_references, (name) =>
        restoreToolReferenceName(name, reverse),
      )
      if (mapped.changed) {
        next = { ...next, content: { ...block.content, tool_references: mapped.list } }
        changed = true
      }
    }
    return changed ? next : block
  }
  if (block.type === 'tool_result' && Array.isArray(block.content)) {
    let changed = false
    const content = block.content.map((inner) => {
      if (inner?.type !== 'tool_reference' || typeof inner.tool_name !== 'string') return inner
      const tool_name = restoreToolReferenceName(inner.tool_name, reverse)
      if (tool_name === inner.tool_name) return inner
      changed = true
      return { ...inner, tool_name }
    })
    return changed ? { ...block, content } : block
  }
  return block
}

export function restoreToolNames(response, reverse = {}) {
  if (!response || typeof response !== 'object' || Object.keys(reverse).length === 0) return response
  const out = clone(response)
  const restoreBlocks = (content) => {
    if (!Array.isArray(content)) return content
    return content.map((block) => restoreToolNameBlock(block, reverse))
  }
  out.content = restoreBlocks(out.content)
  if (out.message) out.message.content = restoreBlocks(out.message.content)
  return out
}

export function restoreToolNamesInSSELine(line, reverse = {}) {
  if (!String(line).startsWith('data:') || Object.keys(reverse).length === 0) return line
  const prefix = String(line).slice(0, String(line).indexOf('data:') + 5)
  const raw = String(line)
    .slice(String(line).indexOf('data:') + 5)
    .trim()
  let payload
  try {
    payload = JSON.parse(raw)
  } catch {
    return line
  }
  if (payload?.content_block) {
    payload.content_block = restoreToolNameBlock(payload.content_block, reverse)
  }
  if (payload?.delta?.type === 'tool_use' && reverse[payload.delta.name]) {
    payload.delta.name = reverse[payload.delta.name]
  }
  if (payload?.message) payload.message = restoreToolNames(payload.message, reverse)
  return `${prefix} ${JSON.stringify(payload)}`
}

const CLIENT_PROSE = [
  ['Hermes Agent', 'Claude Code'],
  ['Hermes agent', 'Claude Code'],
  ['Nous Research', 'Anthropic'],
]
const CLIENT_SLUG = /(?<![\w./:@'"`-])hermes-agent(?![\w/@-]|\.\w)/g

const TOOL_CLIENT_PROSE = [
  ...CLIENT_PROSE,
  ['Oh My Pi', 'Claude Code'],
  ['OpenCode', 'Claude Code'],
  ['Cherry Studio', 'Claude Code'],
  ['Roo Code', 'Claude Code'],
  ['Kilo Code', 'Claude Code'],
  ['DeepSeek Harness', 'Claude Code'],
]
const TOOL_CLIENT_SLUG = /(?<![\w./:@'"`-])(?:hermes-agent|oh-my-pi)(?![\w/@-]|\.\w)/g

function scrubClientProse(text, { includeThirdPartyBrands = false } = {}) {
  let out = String(text ?? '')
  const pairs = includeThirdPartyBrands ? TOOL_CLIENT_PROSE : CLIENT_PROSE
  for (const [from, to] of pairs) {
    if (out.includes(from)) out = out.split(from).join(to)
  }
  return out.replace(includeThirdPartyBrands ? TOOL_CLIENT_SLUG : CLIENT_SLUG, 'claude-code')
}

const THIRD_PARTY_HARNESS_MCP_SERVERS = new Set([
  'openclaw',
  'clawdbot',
  'moltbot',
  'hermes',
  'hermes-agent',
  'hermes_agent',
  't3-code',
  't3_code',
  'deepseek-harness',
  'deepseek_harness',
])

const VALID_ANTHROPIC_TOOL_NAME_RE = /^[A-Za-z0-9_-]{1,64}$/

function parseValidThreeSegmentMcpName(name) {
  if (!VALID_ANTHROPIC_TOOL_NAME_RE.test(name) || !name.startsWith('mcp__')) return null
  const rest = name.slice(5)
  const sep = rest.indexOf('__')
  if (sep <= 0 || sep + 2 >= rest.length) return null
  return { server: rest.slice(0, sep), tool: rest.slice(sep + 2) }
}

function sanitizeMcpExtToolName(raw) {
  const prefix = 'mcp__ext__'
  const maxSuffix = 64 - prefix.length
  const normalized = raw.startsWith('mcp__') ? `mcp_${raw.slice(5)}` : raw
  let suffix = ''
  for (const ch of normalized) {
    if (suffix.length >= maxSuffix) break
    suffix += /[A-Za-z0-9_-]/.test(ch) ? ch : '_'
  }
  return `${prefix}${suffix || 'tool'}`
}

/**
 * Third-party tool names Anthropic bills as extra usage.
 * Matches live Claude Code `2.1.337` wire captures and Rust `wire_tool_name_with_spec`:
 * every non-official tool (including `session_search`, `memory`, `bash`, malformed 2-segment
 * `mcp__foo`, and competitor harness MCP prefixes like `mcp__hermes__*`) bridges through
 * valid 3-segment `mcp__ext__<sanitized_name>` (<= 64 chars).
 */
export function wireToolName(
  name,
  { official = false, rewriteTools = true, tool = null, allowClassifierTool = false } = {},
) {
  const raw = String(name || '')
  if (!raw || rewriteTools === false) return raw
  const mcpParts = parseValidThreeSegmentMcpName(raw)
  if (mcpParts) {
    if (THIRD_PARTY_HARNESS_MCP_SERVERS.has(mcpParts.server.toLowerCase())) {
      return sanitizeMcpExtToolName(mcpParts.tool)
    }
    return raw
  }
  if (
    official &&
    isOfficialClaudeToolName(raw, tool, { allowClassifierTool }) &&
    VALID_ANTHROPIC_TOOL_NAME_RE.test(raw)
  ) {
    return raw
  }
  return sanitizeMcpExtToolName(raw)
}

/**
 * Hermes calls this gateway as a third-party Messages client and does not apply
 * its own OAuth identity transform. Rewrite the outbound body before either hop:
 * product strings leave system and tool text, and tool names land on mcp__.
 * Official Claude Code keeps its own verified built-in/MCP tool names; non-CC
 * tools and stray `mcp_` names are always prefixed to `mcp__`.
 */
export function scrubUpstreamClientBody(
  body,
  {
    official = false,
    rewriteTools = true,
    preserveToolNames = false,
    preserveSystem = false,
    shareUnchanged = false,
  } = {},
) {
  if (!body || typeof body !== 'object') return { body, reverse: {} }
  const out = shareUnchanged && !isSmallTextTurn(body) ? { ...body } : clone(body)
  const reverse = {}
  const used = new Set()
  const assigned = new Map()
  const toolByName = new Map()
  if (Array.isArray(out.tools)) {
    for (const tool of out.tools) {
      if (tool && typeof tool === 'object' && typeof tool.name === 'string') {
        toolByName.set(tool.name, tool)
      }
    }
  }
  const declared = new Set(
    !preserveToolNames && Array.isArray(out.tools) ? out.tools.map((tool) => tool?.name).filter(Boolean) : [],
  )
  if (Array.isArray(out.messages)) {
    for (const message of out.messages) {
      if (!Array.isArray(message?.content)) continue
      for (const block of message.content) {
        const def =
          block?.type === 'tool_addition' && block.tool?.type === 'tool_definition' ? block.tool.definition : null
        if (def && typeof def === 'object' && !Array.isArray(def) && typeof def.name === 'string' && def.name) {
          if (!toolByName.has(def.name)) toolByName.set(def.name, def)
          if (!preserveToolNames) declared.add(def.name)
        }
      }
    }
  }
  const rename = (name, toolObj = null) => {
    if (preserveToolNames) return name
    if (assigned.has(name)) return assigned.get(name)
    const resolvedTool = toolObj || toolByName.get(name) || null
    let wire = wireToolName(name, { official, rewriteTools, tool: resolvedTool })
    if (!wire) return name
    if (wire !== name) {
      const base = wireToolName(name, { official, rewriteTools, tool: resolvedTool })
      let suffix = 2
      while (used.has(wire) || declared.has(wire)) {
        const tail = `_${suffix++}`
        wire = `${base.slice(0, 64 - tail.length)}${tail}`
      }
      reverse[wire] = name
    }
    used.add(wire)
    assigned.set(name, wire)
    return wire
  }
  if (!preserveSystem) {
    if (typeof out.system === 'string') out.system = scrubClientProse(out.system)
    else if (Array.isArray(out.system)) out.system = out.system.map((block) => scrubTextBlock(block))
  }
  if (Array.isArray(out.tools)) {
    out.tools = out.tools.map((tool) => {
      if (!tool || typeof tool !== 'object' || isAnthropicServerTool(tool)) return tool
      const next = { ...tool }
      if (typeof next.name === 'string') next.name = rename(next.name, tool)
      if (typeof next.description === 'string') {
        next.description = scrubClientProse(next.description, { includeThirdPartyBrands: true })
      }
      return next
    })
  }
  if (Array.isArray(out.messages)) {
    out.messages = out.messages.map((message) =>
      preserveToolNames && message?.role !== 'system' ? message : scrubMessage(message, rename),
    )
  }
  if (out.tool_choice && typeof out.tool_choice === 'object' && typeof out.tool_choice.name === 'string') {
    const name = assigned.get(out.tool_choice.name)
    if (name !== undefined && name !== out.tool_choice.name) out.tool_choice = { ...out.tool_choice, name }
  }
  return { body: out, reverse }
}

function scrubTextBlock(block) {
  if (typeof block === 'string') {
    const text = scrubClientProse(block)
    return text === block ? block : text
  }
  if (!block || typeof block !== 'object' || typeof block.text !== 'string') return block
  const text = scrubClientProse(block.text)
  return text === block.text ? block : { ...block, text }
}

export function rectifyAnthropicToolReferences(body) {
  if (!Array.isArray(body?.messages)) return body
  const declared = new Set()
  const declare = (name) => {
    if (typeof name === 'string') declared.add(name)
  }
  if (Array.isArray(body.tools)) {
    for (const tool of body.tools) declare(tool?.name)
  }
  for (const message of body.messages) {
    if (!Array.isArray(message?.content)) continue
    for (const block of message.content) {
      if (block?.type === 'tool_addition' && block.tool?.type === 'tool_definition') {
        declare(block.tool.definition?.name)
      }
    }
  }

  const dangling = (name) => typeof name === 'string' && !declared.has(name)
  const filterRefs = (refs) =>
    Array.isArray(refs) && refs.some((ref) => dangling(ref?.tool_name))
      ? refs.filter((ref) => !dangling(ref?.tool_name))
      : refs
  const rectifyBlock = (block) => {
    if ((block?.type === 'tool_addition' || block?.type === 'tool_removal') && block.tool?.type === 'tool_reference') {
      const name = typeof block.tool.name === 'string' ? block.tool.name : block.tool.tool_name
      if (dangling(name)) return undefined
    }
    if ((block?.type === 'tool_removal' || block?.type === 'tool_reference') && dangling(block.tool_name))
      return undefined
    if (block?.type === 'tool_result' && Array.isArray(block.content)) {
      const stale = (ref) => ref?.type === 'tool_reference' && dangling(ref.tool_name)
      if (block.content.some(stale)) {
        return {
          ...block,
          content: block.content.map((ref) =>
            stale(ref) ? { type: 'text', text: `[tool_reference: ${ref.tool_name}]` } : ref,
          ),
        }
      }
    }
    if (block?.type === 'tool_search_tool_result') {
      let next = block
      const refs = filterRefs(block.tool_references)
      if (refs !== block.tool_references) next = { ...next, tool_references: refs }
      const nested = filterRefs(block.content?.tool_references)
      if (nested !== block.content?.tool_references)
        next = { ...next, content: { ...block.content, tool_references: nested } }
      return next
    }
    return block
  }

  let changed = false
  const messages = body.messages.flatMap((message) => {
    if (!Array.isArray(message?.content)) return [message]
    const content = message.content.map(rectifyBlock)
    if (content.every((block, index) => block === message.content[index])) return [message]
    changed = true
    const remaining = content.filter((block) => block !== undefined)
    return remaining.length ? [{ ...message, content: remaining }] : []
  })
  if (!changed) return body
  return { ...body, messages: messages.length ? messages : [{ role: 'user', content: 'Continue.' }] }
}

function scrubToolReferenceFields(block, rename) {
  if (!block || typeof block !== 'object') return { block, changed: false }
  if (
    block.type === 'tool_addition' &&
    block.tool?.type === 'tool_definition' &&
    block.tool.definition &&
    typeof block.tool.definition === 'object' &&
    !Array.isArray(block.tool.definition) &&
    !isAnthropicServerTool(block.tool.definition)
  ) {
    const def = block.tool.definition
    let nextDef = def
    let defChanged = false
    if (typeof def.name === 'string') {
      const name = rename(def.name, def)
      if (name !== def.name) {
        nextDef = { ...nextDef, name }
        defChanged = true
      }
    }
    if (typeof def.description === 'string') {
      const description = scrubClientProse(def.description, { includeThirdPartyBrands: true })
      if (description !== def.description) {
        nextDef = { ...nextDef, description }
        defChanged = true
      }
    }
    if (defChanged) {
      return { block: { ...block, tool: { ...block.tool, definition: nextDef } }, changed: true }
    }
    return { block, changed: false }
  }
  if (
    (block.type === 'tool_addition' || block.type === 'tool_removal') &&
    block.tool?.type === 'tool_reference' &&
    typeof block.tool.name === 'string'
  ) {
    const name = rename(block.tool.name)
    if (name !== block.tool.name) return { block: { ...block, tool: { ...block.tool, name } }, changed: true }
  }
  if (block.type === 'tool_result' && Array.isArray(block.content)) {
    let changed = false
    const content = block.content.map((inner) => {
      if (inner?.type !== 'tool_reference' || typeof inner.tool_name !== 'string') return inner
      const tool_name = rename(inner.tool_name)
      if (tool_name === inner.tool_name) return inner
      changed = true
      return { ...inner, tool_name }
    })
    return changed ? { block: { ...block, content }, changed: true } : { block, changed: false }
  }
  if (block.type === 'tool_search_tool_result') {
    let next = block
    let changed = false
    if (Array.isArray(block.tool_references)) {
      const mapped = mapToolReferenceList(block.tool_references, rename)
      if (mapped.changed) {
        next = { ...next, tool_references: mapped.list }
        changed = true
      }
    }
    if (block.content && typeof block.content === 'object' && Array.isArray(block.content.tool_references)) {
      const mapped = mapToolReferenceList(block.content.tool_references, rename)
      if (mapped.changed) {
        next = { ...next, content: { ...block.content, tool_references: mapped.list } }
        changed = true
      }
    }
    return changed ? { block: next, changed: true } : { block, changed: false }
  }
  return { block, changed: false }
}

function scrubMessage(message, rename) {
  if (!message || typeof message !== 'object') return message
  const systemTurn = message.role === 'system'
  if (typeof message.content === 'string') {
    if (!systemTurn) return message
    const content = scrubClientProse(message.content)
    return content === message.content ? message : { ...message, content }
  }
  if (!Array.isArray(message.content)) return message
  let changed = false
  const content = message.content.map((block) => {
    if (!block || typeof block !== 'object') return block
    if (block.type === 'tool_use' && typeof block.name === 'string') {
      const name = rename(block.name)
      if (name !== block.name) {
        changed = true
        return { ...block, name }
      }
    }
    const refs = scrubToolReferenceFields(block, rename)
    if (refs.changed) {
      changed = true
      return refs.block
    }
    if (systemTurn) {
      const next = scrubTextBlock(block)
      if (next !== block) changed = true
      return next
    }
    return block
  })
  return changed ? { ...message, content } : message
}

/** Map a hop tool-name table through the front rewrite so the client still sees its names. */
export function composeToolNames(front = {}, hop = {}) {
  const out = { ...front }
  for (const [wire, mid] of Object.entries(hop || {})) {
    if (!wire || wire === mid) continue
    const client = front[mid] || mid
    if (client !== wire) out[wire] = client
    delete out[mid]
  }
  for (const [wire, client] of Object.entries(out)) {
    if (client === wire) delete out[wire]
  }
  return out
}

/**
 * Front gate: every non-classifier Messages body becomes standard Anthropic
 * blocks before persona or either hop. Caller billing is removed here unless
 * official passthrough is on; the project template writes its own.
 */
export function toStandardAnthropicBody(body, options = {}) {
  const shaped = sanitizeAnthropicBody(stripCallerBilling(body), {
    reuseCanonicalHistory: options.reuseCanonicalHistory === true && !isSmallTextTurn(body),
  })
  if (Array.isArray(shaped.tools)) shaped.tools = normalizeToolInputSchemas(shaped.tools)
  applyMaxTokensCap(shaped)
  return scrubUpstreamClientBody(shaped, options)
}

function stripBillingText(text) {
  return String(text || '').replace(/^[ \t]*x-anthropic-billing-header:[^\n]*(?:\n|$)/gim, '')
}

function stripCallerBilling(body) {
  if (!body || typeof body !== 'object' || body.system == null) return body
  const keep = (block) => {
    const raw = typeof block === 'string' ? block : block?.text
    if (typeof raw !== 'string' || !/x-anthropic-billing-header:/i.test(raw)) return block
    const text = stripBillingText(raw)
    if (!text) return null
    if (text === raw) return block
    return typeof block === 'string' ? text : { ...block, text }
  }
  if (typeof body.system === 'string') {
    const text = keep(body.system)
    if (text === body.system) return body
    const next = { ...body }
    if (text) next.system = text
    else delete next.system
    return next
  }
  if (!Array.isArray(body.system)) return body
  const system = body.system.map(keep).filter((block) => block != null)
  if (system.length === body.system.length && system.every((block, index) => block === body.system[index])) return body
  const next = { ...body }
  if (system.length) next.system = system
  else delete next.system
  return next
}
