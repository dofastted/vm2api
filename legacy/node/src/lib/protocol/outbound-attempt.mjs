/**
 * Single outbound assembly used by /v1 applyAttempt and probe-class helpers.
 * Tests compare envelopes from this module so admin paths cannot drift.
 */
import { officialMessagesBody } from './anthropic-messages.mjs'
import {
  prepareAnthropicRequest,
  rewriteToolNames,
  scrubUpstreamClientBody,
  sanitizeAnthropicBodyForBetaTokens,
  ensureFastModeBeta,
  stripInvalidThinkingBlocks,
  alignSamplingWithThinking,
  modelSupportsMidConversationSystem,
} from './anthropic-policy.mjs'
import { liftMidConversationSystemMessages, mergeConsecutiveAnthropicMessages } from './sanitize.mjs'
import { extractThirdPartySystemMessages, placeSystemTextInHistory } from './third-party-system.mjs'
import { applyThinkingDisplay, thinkingDisplayMode } from './thinking.mjs'
import { ensureOutputConfigSchema } from './request-rectifier.mjs'
import {
  applyCrsIdentityReplace,
  extractCallerSession,
  resolveOutboundSessionId,
  sessionIdFromOutboundBody,
} from '../identity/identity-rewrite.mjs'
import { resolveCrsHeaders } from '../identity/crs-headers.mjs'
import { officialClaudeCliUa } from '../identity/vm-identity.mjs'
import { hasClaudeCode1mSuffix } from './context-1m.mjs'
import { withRequestProtocolBetas } from './claude-code-betas.mjs'
import {
  refreshOfficialSystemEnvironment,
  hasEnvironmentSection,
  stampBillingPromptId,
  stripSubagentBilling,
  collapseSystemBudgetReminders,
  CRS_OFFICIAL_SYSTEM,
  CRS_OFFICIAL_CLI_SYSTEM,
  CRS_COMPACT_IDENTITY,
  ccEntrypointFromRouting,
} from '../identity/crs-persona.mjs'
import { sealClaudeCodeCch } from '../identity/cch.mjs'
import { resolveZeroBillingConfig } from '../identity/persona-template.mjs'
import {
  CRS_OFFICIAL_AGENT_PROMPT,
  CRS_AGENT_EXPANSION,
  CRS_OFFICIAL_AGENT_IDENTITY,
} from '../identity/official-cc-system-2.1.241.mjs'
import {
  applyMessageBreakpoints,
  DEFAULT_CACHE_TTL,
  ensureRollingMessageTailBreakpoint,
  fillMissingCacheTtl,
  hasTailMessageBreakpoint,
  normalizeCacheTtl,
  listCacheMarkers,
  materializeAutomaticCache,
  repairCacheBreakpoints,
} from './cache-ttl.mjs'
import { apiKeyBetaHeader, setupTokenBetaHeader } from './claude-code-betas.mjs'

import { isApiKeyMode, isAnySetupTokenMode } from '../oauth/credential-mode.mjs'
import { prepareClassifierBody } from './request-purpose.mjs'
import { validateBetweenToolsThinking } from './model-policy.mjs'
import { applyEagerToolStreaming } from './eager-tool-streaming.mjs'

export const INFERENCE_UA = 'kin-inference/1.0'

const AGENT_SDK_IDENTITY = "You are a Claude agent, built on Anthropic's Claude Agent SDK."
const ZERO_BILLING_PROMPT_RE = /\b(?:prompt|prompt_version)=</i

function hasZeroBillingPrompt(text, routing = null) {
  const s = String(text || '')
  if (!/^x-anthropic-billing-header/i.test(s.trim())) return false
  if (ZERO_BILLING_PROMPT_RE.test(s)) return true
  const customKey = routing ? resolveZeroBillingConfig(routing?.compatibility).key : null
  if (!customKey || customKey === 'prompt' || customKey === 'prompt_version') return false
  const escaped = customKey.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
  return new RegExp(`\\b${escaped}=`, 'i').test(s)
}

function systemBlockText(block) {
  if (typeof block === 'string') return block
  return String(block?.text || '')
}

export function isCliOwnedSystemText(text, routing = null) {
  const t = String(text || '').trim()
  if (!t) return true
  if (/^x-anthropic-billing-header/i.test(t)) return !hasZeroBillingPrompt(t, routing)
  if (t.startsWith('# Environment')) return true
  if (t === AGENT_SDK_IDENTITY || t === CRS_OFFICIAL_SYSTEM || t === CRS_OFFICIAL_AGENT_IDENTITY) return true
  if (t === CRS_COMPACT_IDENTITY || t === CRS_OFFICIAL_CLI_SYSTEM) return true
  if (t.startsWith('You are Claude Code')) return true
  // Agent / expansion stay as leftover so wrap CLI identity/zero can still carry 官方完整提示词.
  return false
}

export function stripCliOwnedSystem(system, { preserveCallerEnvironment = false } = {}) {
  if (system == null) return undefined
  const keep = (text) => (preserveCallerEnvironment && hasEnvironmentSection(text)) || !isCliOwnedSystemText(text)
  if (typeof system === 'string') return keep(system) ? system : undefined
  if (!Array.isArray(system)) return system
  const kept = system.filter((block) => keep(systemBlockText(block)))
  return kept.length ? kept : undefined
}

/** Official Claude Code 2.1.278 context block. A live counter here changes the cached prefix. */
const OFFICIAL_CONTEXT_BUDGET = '<total_tokens>15000000 tokens left</total_tokens>'
const VOLATILE_CONTEXT_BUDGET = /<total_tokens>\d+ tokens left<\/total_tokens>/g

export function stabilizeOfficialContextBudget(text) {
  const raw = String(text ?? '')
  if (!raw.includes('<total_tokens>')) return raw
  return raw.replace(VOLATILE_CONTEXT_BUDGET, OFFICIAL_CONTEXT_BUDGET)
}

/** system[] is before every message breakpoint. A per-turn token counter there
 * makes the next turn rewrite the whole prefix instead of reading it. */
function stabilizeSystemBudget(body) {
  if (!body || body.system == null) return body
  if (typeof body.system === 'string') {
    const text = stabilizeOfficialContextBudget(body.system)
    return text === body.system ? body : { ...body, system: text }
  }
  if (!Array.isArray(body.system)) return body
  let changed = false
  const system = body.system.map((block) => {
    if (typeof block === 'string') {
      const text = stabilizeOfficialContextBudget(block)
      if (text === block) return block
      changed = true
      return text
    }
    if (!block || typeof block !== 'object' || typeof block.text !== 'string') return block
    const text = stabilizeOfficialContextBudget(block.text)
    if (text === block.text) return block
    changed = true
    return { ...block, text }
  })
  return changed ? { ...body, system } : body
}

function stabilizeBlockBudget(block) {
  if (typeof block === 'string') return stabilizeOfficialContextBudget(block)
  if (!block || typeof block !== 'object') return block
  let next = block
  if (typeof block.text === 'string') {
    const text = stabilizeOfficialContextBudget(block.text)
    if (text !== block.text) next = { ...next, text }
  }
  if (typeof block.content === 'string') {
    const content = stabilizeOfficialContextBudget(block.content)
    if (content !== block.content) next = { ...next, content }
  }
  return next
}

/** Historical role=system reminders sit inside the next lookup prefix. */
function stabilizeMessageBudgets(body) {
  if (!Array.isArray(body?.messages)) return body
  let changed = false
  const messages = body.messages.map((message) => {
    const content = message?.content
    if (typeof content === 'string') {
      const text = stabilizeOfficialContextBudget(content)
      if (text === content) return message
      changed = true
      return { ...message, content: text }
    }
    if (!Array.isArray(content)) return message
    let touched = false
    const next = content.map((block) => {
      const stabilized = stabilizeBlockBudget(block)
      if (stabilized !== block) touched = true
      return stabilized
    })
    if (!touched) return message
    changed = true
    return { ...message, content: next }
  })
  return changed ? { ...body, messages } : body
}
const OFFICIAL_CACHE = Object.freeze({ type: 'ephemeral' })

function textOf(block) {
  if (typeof block === 'string') return block
  return typeof block?.text === 'string' ? block.text : ''
}

/**
 * Every cli-hop request leaves as the captured Claude Code shape: the identity
 * sentence, then the caller's own prompt. Both markers omit ttl. A request that
 * already has that identity keeps its second block; anything else is joined
 * behind a fresh identity.
 */
export function officialSystemTemplate(system, ttl = DEFAULT_CACHE_TTL) {
  const blocks = Array.isArray(system) ? system : system == null || system === '' ? [] : [system]
  const texts = blocks.map(textOf).filter((text) => text.trim())
  const identityAt = texts.findIndex((text) => text.trim() === CRS_OFFICIAL_CLI_SYSTEM)
  const body = identityAt >= 0 ? texts.slice(identityAt + 1).join('\n\n') : texts.join('\n\n')
  const marker = { type: 'ephemeral', ttl: normalizeCacheTtl(ttl) }
  const out = [{ type: 'text', text: CRS_OFFICIAL_CLI_SYSTEM, cache_control: { ...marker } }]
  if (body.trim()) out.push({ type: 'text', text: body, cache_control: { ...marker } })
  return out
}

/**
 * Up to two markers, within the supplied budget and TTL: the last text of the current tail
 * and of the user turn before it (4+ messages). The second one sits on the
 * previous request's write, so a turn that grows past the 20-block lookback
 * still reads it instead of falling back to the system prefix.
 */
function officialMessageMarker(messages, ttl = DEFAULT_CACHE_TTL, limit = 2) {
  if (!Array.isArray(messages) || messages.length === 0 || limit <= 0) return messages
  const next = messages.map((message) => {
    if (!message || typeof message !== 'object') return message
    if (typeof message.content === 'string') {
      if (!message.cache_control) return message
      const copy = { ...message }
      delete copy.cache_control
      return copy
    }
    if (!Array.isArray(message.content)) return message
    let changed = false
    const content = message.content.map((block) => {
      if (!block?.cache_control) return block
      changed = true
      const copy = { ...block }
      delete copy.cache_control
      return copy
    })
    return changed ? { ...message, content } : message
  })
  const users = []
  for (let i = next.length - 1; i >= 0 && users.length < 2; i--) {
    if (next[i]?.role !== 'user') continue
    const content = next[i].content
    if (typeof content === 'string' ? content : Array.isArray(content) && content.length) users.push(i)
  }
  if (users.length === 0) return next
  stampMessageTail(next, users[0], ttl)
  if (limit > 1 && users.length > 1 && next.length >= 4) stampMessageTail(next, users[1], ttl)
  return next
}

function stampMessageTail(messages, index, ttl) {
  const message = messages[index]
  if (typeof message.content === 'string') {
    messages[index] = {
      ...message,
      content: [
        { type: 'text', text: message.content, cache_control: { type: 'ephemeral', ttl: normalizeCacheTtl(ttl) } },
      ],
    }
    return
  }
  const content = message.content.slice()
  for (let i = content.length - 1; i >= 0; i--) {
    if (content[i]?.type === 'thinking' || content[i]?.type === 'redacted_thinking') continue
    content[i] = { ...content[i], cache_control: { type: 'ephemeral', ttl: normalizeCacheTtl(ttl) } }
    messages[index] = { ...message, content }
    return
  }
}
/** Tool-cache cleanup must not remove caller or panel-controlled eager streaming. */
function stripToolCacheControl(tools, { preserveCacheControl = false } = {}) {
  if (!Array.isArray(tools)) return tools
  let changed = false
  const next = tools.map((tool) => {
    if (!tool || typeof tool !== 'object') return tool
    const hasCache = !preserveCacheControl && Object.prototype.hasOwnProperty.call(tool, 'cache_control')
    if (!hasCache) return tool
    changed = true
    const copy = { ...tool }
    delete copy.cache_control
    return copy
  })
  return changed ? next : tools
}

/** Clean official CLI-owned controls before rendering and budgeting template markers. */
export function prepareCliPersonaInput(body, preset) {
  if (preset === 'zero') return body
  const { cache_control: _automatic, ...out } = body
  if (Array.isArray(out.tools)) out.tools = stripToolCacheControl(out.tools)
  return out
}

/**
 * Relocate third-party `messages[].role === 'system'` (or `developer`) text turns into
 * the first user turn so CRAG V4 never forwards raw third-party system prose and
 * cli-hop never lifts them back into top-level `system[]`.
 *
 * Non-text protocol blocks (`tool_addition`, `tool_removal`, `tool_reference`, etc.) and
 * turn controls (`output_config`, `clear_at`, `cache_control`) MUST stay in place on their
 * `role: "system"` message — Anthropic 400s if `tool_addition`/`tool_removal` land in `user`.
 */
export function foldThirdPartyRoleSystemMessages(body) {
  if (!body || typeof body !== 'object' || !Array.isArray(body.messages) || !body.messages.length) return body
  const { moved, movedAt, droppedBreakpoints, messages: kept, changed } = extractThirdPartySystemMessages(body.messages)
  if (!changed) return body
  // Each text block rejoins the user turn before its system turn (see placeSystemTextInHistory),
  // so a reminder added later never rewrites messages[0] and the cached prefix only grows.
  const placed = placeSystemTextInHistory(kept, moved, movedAt, droppedBreakpoints)
  const merged = mergeConsecutiveAnthropicMessages(placed.messages, { preserveConsecutiveSystem: true })
  if (placed.lead.length) {
    const firstUser = merged.findIndex((m) => m?.role === 'user')
    if (firstUser >= 0) {
      const target = merged[firstUser]
      const content =
        typeof target.content === 'string'
          ? [...placed.lead, { type: 'text', text: target.content }]
          : Array.isArray(target.content)
            ? [...placed.lead, ...target.content]
            : placed.lead
      merged[firstUser] = { ...target, content }
    } else {
      merged.unshift({ role: 'user', content: placed.lead })
    }
  }
  return { ...body, messages: merged }
}

/**
 * Caller fields plus Node-owned message breakpoints.
 * CLI owns persona layout and system/tools markers; kernel only forwards.
 *
 * role=system turns stay where the caller put them, including a trailing one:
 * Claude Code ends most turns with a reminder (SessionStart context, then
 * `<total_tokens>`). Moving it into system[] puts a different text in the
 * cached system block whenever the reminder changes, so the whole prefix
 * misses. In place, it is history on the next turn and the prefix only grows.
 * This must not depend on client classification: relays strip the billing
 * block and rewrite the UA, so relayed Claude Code looks third-party.
 */
export function prepareCliHopBody(
  canonicalBody,
  {
    stream = true,
    repaired = false,
    cacheTtl = DEFAULT_CACHE_TTL,
    requestContext = null,
    preserveSystem = false,
    preserveCacheTtl = false,
    preserveThinkingBlocks = false,
    preserveCallerEnvironment = false,
    autoCompactWindow = null,
    routing = null,
    personaPreset = null,
    officialTraffic = null,
    fixedOfficial = false,
  } = {},
) {
  if (requestContext?.purpose === 'auto_mode_classifier') return prepareClassifierBody(canonicalBody, { stream })
  validateBetweenToolsThinking(canonicalBody)
  // Third-party caller role=system turns (leading or mid-conversation) must fold into
  // messages[0] BEFORE officialMessagesBody or liftMidConversationSystemMessages can lift
  // them into system[] (V9). Skip when already gateway-shaped by applyCrsUnofficialPersona
  // (handler already folded caller role=system beforehand; remaining role=system turns are
  // gateway-rendered Environment/reminder blocks).
  const prePreparedZero =
    personaPreset === 'zero' ||
    (personaPreset == null &&
      Array.isArray(canonicalBody.system) &&
      canonicalBody.system.some((block) => hasZeroBillingPrompt(textOf(block), routing)))
  const preShaped =
    !prePreparedZero &&
    (personaPreset != null ||
      (Array.isArray(canonicalBody.system) &&
        canonicalBody.system.some((block) => textOf(block).trim() === '__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__')))
  if (officialTraffic === false && !preserveSystem && !preShaped && !prePreparedZero) {
    canonicalBody = foldThirdPartyRoleSystemMessages(canonicalBody)
  }
  if (preserveSystem) {
    canonicalBody = repairCacheBreakpoints(canonicalBody, {
      limit: 4,
      fallbackTtl: cacheTtl,
      fillMissing: false,
    })
  }
  let body = officialMessagesBody(canonicalBody, { stream, preserveContentShape: true })
  const windowTokens = Number(autoCompactWindow)
  if (Number.isInteger(windowTokens) && windowTokens >= 100_000 && windowTokens <= 1_000_000) {
    body.auto_compact_window = windowTokens
  }
  delete body.metadata
  // Rendered presets may disable or edit billing and the dynamic boundary.
  // The handler passes its resolved preset only after rendering; text detection
  // is a compatibility fallback for callers without that assembly state.
  const preparedZero =
    personaPreset === 'zero' ||
    (personaPreset == null &&
      Array.isArray(body.system) &&
      body.system.some((block) => hasZeroBillingPrompt(textOf(block), routing)))
  // Zero may forward a caller's boundary literal; it must keep zero's fallback
  // policy rather than trigger the official template/tool-marker policy.
  // Mode 1 (`official`, default) omits dynamic_boundary when harness/guidance are off,
  // so recognize its gateway-rendered [billing, CLI_IDENTITY] prefix too.
  const shaped =
    !preparedZero &&
    (personaPreset != null ||
      (Array.isArray(body.system) &&
        (body.system.some((block) => textOf(block).trim() === '__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__') ||
          (body.system.length === 2 &&
            /^x-anthropic-billing-header:/i.test(textOf(body.system[0])) &&
            textOf(body.system[1]).trim() === CRS_OFFICIAL_CLI_SYSTEM))))
  const fixedDirectSpec = fixedOfficial === true && !requestContext && !preserveSystem && !preparedZero
  if (!preserveSystem) {
    if (fixedDirectSpec) {
      delete body.system
    } else if (!shaped && !preparedZero) {
      const leftover = stripCliOwnedSystem(body.system, { preserveCallerEnvironment })
      if (leftover == null) delete body.system
      else body.system = leftover
      body = stabilizeSystemBudget(body)
    }
    body = stabilizeMessageBudgets(body)
  }
  // cli-node sends mid-conversation-system. Only models that reject the role need folding/lifting.
  // In fixed official mode (`official` / `official_full`), fold role=system text into user turns
  // wrapped in `<system-reminder>` instead of lifting caller text into top-level `system[]`.
  if (!modelSupportsMidConversationSystem(body.model)) {
    body = fixedOfficial ? foldThirdPartyRoleSystemMessages(body) : liftMidConversationSystemMessages(body)
  }
  if (!preserveSystem) body = collapseSystemBudgetReminders(body)

  // Native cli-node applies model policy and the medium effort default.
  // Explicit sampling fields stay omitted or present exactly as the caller sent them.
  body = applyThinkingDisplay(body, thinkingDisplayMode(routing))
  body = stripSubagentBilling(body)
  body = stripInvalidThinkingBlocks(body, { preserveThinkingBlocks })
  body = ensureOutputConfigSchema(body)

  if (preparedZero && !preserveSystem && !requestContext && body.cache_control != null) {
    // Auto-repair non-conforming caller markers before materializing automatic cache.
    body = repairCacheBreakpoints(body, { limit: 4, fallbackTtl: cacheTtl, fillMissing: false })
    body = materializeAutomaticCache(body)
  } else if (Object.prototype.hasOwnProperty.call(body, 'cache_control')) {
    delete body.cache_control
  }
  const fixedReservedSystem = fixedDirectSpec ? (personaPreset === 'official_full' ? 2 : 0) : 0
  const fixedBudgetLimit = fixedDirectSpec ? Math.max(0, 4 - fixedReservedSystem) : 4
  if (!requestContext) {
    if (!shaped && !preparedZero && !fixedDirectSpec) {
      body = { ...body, system: officialSystemTemplate(body.system, cacheTtl) }
      body.messages = officialMessageMarker(body.messages, cacheTtl)
    }
    // Zero owns its system layout, but does not assemble message breakpoints.
    // Only supply a fallback when the caller has no explicit cache policy:
    // preserving existing markers also preserves their budget and TTL order.
    const zeroFallback = preparedZero && !shaped && !preserveSystem
    if (zeroFallback) {
      const hasMarker = (node) => node?.cache_control != null
      const hasCallerMarkers =
        (Array.isArray(body.system) && body.system.some(hasMarker)) ||
        (Array.isArray(body.tools) && body.tools.some(hasMarker)) ||
        (Array.isArray(body.messages) &&
          body.messages.some((message) => Array.isArray(message?.content) && message.content.some(hasMarker)))
      if (!hasCallerMarkers) body.messages = officialMessageMarker(body.messages, cacheTtl)
    }
    // Keep official tool-marker cleanup before counting available slots. A
    // caller's 5m tool marker must not precede a template-owned 1h system marker.
    if (Array.isArray(body.tools)) {
      body = { ...body, tools: stripToolCacheControl(body.tools, { preserveCacheControl: zeroFallback }) }
    }
    // Rewritten hops fill omitted TTLs from the configured default so an
    // unmarked ttl does not fall back to implicit 5m and shorten later anchors.
    if (!preserveSystem && !preserveCacheTtl) body = fillMissingCacheTtl(body, cacheTtl)
    if (fixedDirectSpec) {
      // cli-node renders the fixed 2.1.321 official system blocks from prompt_spec:
      // `official_full` injects 2 cached system blocks, `official` injects 0.
      // Never inject officialSystemTemplate here; preserve message/relocated markers
      // within the remaining budget and supply a fallback message anchor only if none exists.
      const markers = listCacheMarkers(body)
      if (!markers.some((marker) => marker.section === 'messages') && fixedBudgetLimit > 0) {
        const ttl = markers.some((marker) => marker.ttl !== '1h') ? '5m' : cacheTtl
        body.messages = officialMessageMarker(body.messages, ttl, Math.min(2, fixedBudgetLimit))
      } else if (!hasTailMessageBreakpoint(body) && fixedBudgetLimit > 0) {
        body = ensureRollingMessageTailBreakpoint(body, {
          ttl: cacheTtl,
          limit: 4,
          reservedSystemBreakpoints: fixedReservedSystem,
          requireMultiTurn: true,
        })
      }
      const afterMarkers = listCacheMarkers(body)
      const prefixCount = afterMarkers.filter((marker) => marker.section !== 'messages').length
      const msgMarkers = afterMarkers.filter((marker) => marker.section === 'messages')
      const allowedMessages = Math.max(0, 4 - Math.max(fixedReservedSystem, prefixCount))
      const excess = msgMarkers.length - allowedMessages
      if (excess > 0) {
        const drop = new Set(msgMarkers.slice(0, excess).map((marker) => `${marker.index}:${marker.blockIndex}`))
        body.messages = body.messages.map((message, index) => {
          if (!Array.isArray(message?.content)) return message
          const content = message.content.map((block, blockIndex) => {
            if (!drop.has(`${index}:${blockIndex}`)) return block
            const { cache_control, ...rest } = block
            return rest
          })
          return { ...message, content }
        })
      }
    } else {
      // Assembled official templates own their system markers, not the growing
      // conversation. Fill missing message anchors without moving caller markers.
      const shapedFallback = shaped && !preserveSystem
      if (shapedFallback) {
        const markers = listCacheMarkers(body)
        if (!markers.some((marker) => marker.section === 'messages')) {
          const available = Math.max(0, 4 - markers.length)
          // A missing TTL means 5m. A later 1h marker would be rejected; keep
          // existing prefix TTLs intact and only shorten our new message markers.
          const ttl = markers.some((marker) => marker.ttl !== '1h') ? '5m' : cacheTtl
          body.messages = officialMessageMarker(body.messages, ttl, Math.min(2, available))
        } else if (!hasTailMessageBreakpoint(body)) {
          const reserved = personaPreset === 'official' || personaPreset === 'official_full' ? 2 : 0
          body = ensureRollingMessageTailBreakpoint(body, {
            ttl: cacheTtl,
            limit: 4,
            reservedSystemBreakpoints: reserved,
            requireMultiTurn: true,
          })
        }
        // These CLI presets always stamp both system boundaries, including one
        // Node may have unmarked while preserving interpolated caller anchors.
        // Budget the final wire shape, retaining the newest message anchors.
        if (personaPreset === 'official' || personaPreset === 'official_full') {
          const markers = listCacheMarkers(body)
          const prefixCount = markers.filter((marker) => marker.section !== 'messages').length
          const messages = markers.filter((marker) => marker.section === 'messages')
          const excess = messages.length - Math.max(0, 4 - Math.max(2, prefixCount))
          if (excess > 0) {
            const drop = new Set(messages.slice(0, excess).map((marker) => `${marker.index}:${marker.blockIndex}`))
            body.messages = body.messages.map((message, index) => {
              if (!Array.isArray(message?.content)) return message
              const content = message.content.map((block, blockIndex) => {
                if (!drop.has(`${index}:${blockIndex}`)) return block
                const { cache_control, ...rest } = block
                return rest
              })
              return { ...message, content }
            })
          }
        }
      }
    }
  }
  const prepared = applyEagerToolStreaming(body, routing)
  return preserveSystem
    ? prepared
    : repairCacheBreakpoints(prepared, { limit: fixedBudgetLimit, fallbackTtl: cacheTtl, fillMissing: false })
}

export function prepareOutboundAttempt({
  requestContext = null,
  canonicalBody,
  inbound = {},
  identity,
  unofficial,
  stream = true,
  cacheControlLimit = 4,
  toolNameRewrite = true,
  cacheTtl = null,
  cacheBreakpoints = null,
  preserveThinkingBlocks = false,
  preserveCallerEnvironment = false,
  reqHeaders = {},
  officialClient,
  sessionId: sessionIdOverride,
  accountId = '',
  boundSessionId = '',
  boundAccountId = '',
  boundVmId = '',
  vmId = '',
  epoch,
  mode,
  routing,
  clientDiscriminator = undefined,
  clientIp = '',
  userAgent = '',
  apiKeyId = '',
  firstUserText = '',
  firstUserIdentity = '',
  authScheme,
  credentialMode,
  dropSampling = false,
} = {}) {
  const inferenceOnly = isAnySetupTokenMode(credentialMode) || isApiKeyMode(credentialMode)
  const keepCallerSession = officialClient === true || (officialClient == null && !unofficial)
  const sessionContext = {
    officialClient: keepCallerSession,
    accountId,
    boundSessionId,
    boundAccountId,
    boundVmId,
    vmId,
    epoch,
    mode,
    routing,
    clientDiscriminator,
    clientIp,
    userAgent: userAgent || reqHeaders?.['user-agent'] || '',
    apiKeyId,
    firstUserIdentity,
  }
  const sessionId =
    String(sessionIdOverride || '').trim() ||
    resolveOutboundSessionId(
      extractCallerSession({ inbound, body: canonicalBody, headers: reqHeaders }),
      sessionContext,
    )
  const isClassifier = requestContext?.purpose === 'auto_mode_classifier'
  let identified = applyCrsIdentityReplace(
    officialMessagesBody(canonicalBody, { stream, preserveConsecutiveUser: isClassifier }),
    identity,
    inbound,
    reqHeaders,
    { officialClient: keepCallerSession, sessionId, ...sessionContext },
  )
  const callerSessionId = sessionIdFromOutboundBody(identified)
  if (identity && callerSessionId) identity.callerSessionId = callerSessionId
  if (identity && !requestContext && !preserveCallerEnvironment) {
    identified = refreshOfficialSystemEnvironment(identified, identity, identified.model)
  }
  const stampOwnedBilling = String(sessionIdOverride || '').trim() && (mode !== 'passthrough' || !keepCallerSession)
  if (stampOwnedBilling) {
    identified = stampBillingPromptId(identified, sessionId, firstUserText)
  }
  if (isClassifier) return { body: prepareClassifierBody(identified, { stream }), toolNames: {} }
  // Official Claude Code places its own breakpoints; adding ours would shift the
  // prefix it already caches.
  let cleaned = prepareAnthropicRequest(identified, {
    cacheControlLimit,
    unofficial: !!unofficial && !inferenceOnly,
    cacheBreakpoints: keepCallerSession ? null : cacheBreakpoints,
    cacheTtl: cacheTtl || undefined,
    inbound,
    preserveThinkingBlocks,
    dropSampling,
  })
  cleaned = repairCacheBreakpoints(cleaned, {
    limit: cacheControlLimit,
    fallbackTtl: cacheTtl || DEFAULT_CACHE_TTL,
    fillMissing: !keepCallerSession,
    stripExtraFields: true,
  })
  const scrubbed = scrubUpstreamClientBody(cleaned, {
    official: !unofficial,
    rewriteTools: toolNameRewrite !== false,
  })
  const tools = rewriteToolNames(scrubbed.body, { enabled: toolNameRewrite !== false })
  const toolNames = {}
  for (const [wire, mid] of Object.entries(tools.reverse)) {
    const client = scrubbed.reverse[mid] || mid
    if (client !== wire) toolNames[wire] = client
  }
  return { body: tools.body, toolNames }
}

export function prepareOutboundHeaders(
  reqHeaders,
  homeDir,
  identity,
  model,
  { credentialMode, want1m, routing, officialTraffic = false } = {},
) {
  if (isAnySetupTokenMode(credentialMode) || isApiKeyMode(credentialMode)) {
    return {
      'user-agent': INFERENCE_UA,
      'anthropic-version': '2023-06-01',
      'anthropic-beta': isApiKeyMode(credentialMode) ? apiKeyBetaHeader('') : setupTokenBetaHeader(model),
    }
  }
  const headers = resolveCrsHeaders(reqHeaders, homeDir, identity, model, {
    want1m: want1m === true,
    officialTraffic: officialTraffic === true,
  })
  // Slot identity supplies the version; the saved protocol setting owns the entrypoint.
  headers['user-agent'] = officialClaudeCliUa(headers['user-agent'], ccEntrypointFromRouting(routing))
  return headers
}

/** Body + headers after the context_management ↔ context-management beta gate. */
export function prepareOutboundEnvelope({
  requestContext = null,
  canonicalBody,
  inbound = {},
  identity,
  unofficial,
  stream = true,
  cacheControlLimit = 4,
  toolNameRewrite = true,
  cacheTtl = null,
  cacheBreakpoints = null,
  preserveThinkingBlocks = false,
  preserveCallerEnvironment = false,
  reqHeaders = {},
  homeDir = '',
  officialClient,
  officialTraffic,
  sessionId,
  accountId = '',
  boundSessionId = '',
  boundAccountId = '',
  boundVmId = '',
  vmId = '',
  epoch,
  mode,
  routing,
  clientDiscriminator,
  clientIp = '',
  userAgent = '',
  apiKeyId = '',
  firstUserText = '',
  firstUserIdentity = '',
  authScheme,
  credentialMode,
  want1m,
  dropSampling = false,
} = {}) {
  const verifiedOfficial =
    typeof officialTraffic === 'boolean'
      ? officialTraffic
      : typeof officialClient === 'boolean'
        ? officialClient
        : unofficial === false
  const prepared = prepareOutboundAttempt({
    requestContext,
    canonicalBody,
    inbound,
    identity,
    unofficial,
    stream,
    cacheControlLimit,
    toolNameRewrite,
    cacheTtl,
    cacheBreakpoints,
    preserveThinkingBlocks,
    preserveCallerEnvironment,
    reqHeaders,
    officialClient,
    sessionId,
    accountId,
    boundSessionId,
    boundAccountId,
    boundVmId,
    vmId,
    epoch,
    mode,
    routing,
    clientDiscriminator,
    clientIp,
    userAgent,
    apiKeyId,
    firstUserText,
    firstUserIdentity,
    authScheme,
    credentialMode,
    dropSampling,
  })
  const headers = {
    ...prepareOutboundHeaders(
      reqHeaders,
      homeDir,
      identity,
      prepared.body?.model || inbound?.model || canonicalBody?.model,
      {
        credentialMode,
        routing,
        want1m: want1m === true || hasClaudeCode1mSuffix(inbound?.model) || hasClaudeCode1mSuffix(canonicalBody?.model),
        officialTraffic: verifiedOfficial,
      },
    ),
  }
  if (String(authScheme || '').toLowerCase() === 'apikey' || isApiKeyMode(credentialMode)) {
    headers['anthropic-beta'] = apiKeyBetaHeader(headers['anthropic-beta'] || '')
    delete headers.authorization
    delete headers.Authorization
  }
  if (stream) headers.accept = 'text/event-stream'
  if (!isAnySetupTokenMode(credentialMode)) {
    const beta = ensureFastModeBeta(headers['anthropic-beta'] || '', prepared.body)
    if (beta) headers['anthropic-beta'] = beta
  }
  const displayed =
    requestContext?.purpose === 'auto_mode_classifier'
      ? prepared.body
      : applyThinkingDisplay(prepared.body, thinkingDisplayMode(routing))
  headers['anthropic-beta'] = withRequestProtocolBetas(
    String(headers['anthropic-beta'] || '').split(','),
    displayed,
  ).join(',')
  const body = sealClaudeCodeCch(sanitizeAnthropicBodyForBetaTokens(displayed, headers?.['anthropic-beta'] || ''), {
    enabled: routing?.compatibility?.cch_enabled !== false,
  })
  return { body, headers, toolNames: prepared.toolNames }
}
