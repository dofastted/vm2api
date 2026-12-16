/**
 * Client-facing usage rewrite for unofficial (non-Claude-Code) requests.
 * Hide the rewritten official 4-block and any gateway-injected tools.
 * Keep the caller's prompt, the caller's own tools, and the caller's
 * `--system` / `--append-system-prompt` leftover.
 * Official cache is wiped so the display matches a no-system request.
 * Zero-inject hides billing + timezone env. Caller leftover is kept.
 * Injected server tools (web_search) are hidden at their upstream schema
 * cost, not at the size of the `{type,name}` stub we put on the wire.
 * Official Claude Code traffic is not rewritten and not hidden.
 * Upstream / logs keep real Anthropic counts.
 */
import {
  CRS_AGENT_EXPANSION,
  CRS_COMPACT_IDENTITY,
  CRS_OFFICIAL_CLI_SYSTEM,
  CRS_OFFICIAL_SYSTEM,
  CRS_OFFICIAL_AGENT_IDENTITY,
  CRS_OFFICIAL_AGENT_PROMPT,
  CRS_OFFICIAL_AGENT_PROMPT_303,
  CRS_REPORTING_OUTCOMES,
  CRS_SYSTEM_EXPANSION,
  DEFAULT_AGENT_STANDING,
  OFFICIAL_303_AGENT_IDENTITY,
  OFFICIAL_303_ENV_INSTRUCTIONS,
  OFFICIAL_303_HARNESS,
  callerSystemBlocksWithoutBilling,
  extractPromptSpecInjectedBlocks,
  normalizePersonaMode,
  personaPresetFromHopMode,
  personaTemplateSettingsFallback,
  personaTemplateSettingsFromRouting,
  personaTemplateSettingsFromRoutingFile,
  renderZeroPersonaTemplateText,
} from './crs-persona.mjs'
import { CRS_OFFICIAL_CONTINUATION } from './official-cc-system-2.1.241.mjs'
import { OFFICIAL_303_GUIDANCE, OFFICIAL_321_ALL_GUIDANCE_CHUNKS } from './official-profiles.mjs'
import { agentStandingVar, isOfficialIdentityText, templatePresetFor } from './persona-template.mjs'
import { isOfficialCcBoilerplateSystemBlock, stripBillingLinesFromText } from '../protocol/third-party-system.mjs'

const SYSTEM_REMINDER_RE = /<system-reminder>\n[\s\S]*?<\/system-reminder>\n?/
const SYSTEM_REMINDER_GLOBAL_RE = /<system-reminder>\s*[\s\S]*?<\/system-reminder>/gi

/** Calibrated so rewrite 3-block (~1668 chars) ≥ observed short-request 554. */
export const PERSONA_TOKEN_CHAR_DIVISOR = 3

export function estimateClaudeInputTokens(text) {
  const s = String(text || '')
  if (!s) return 0
  return Math.ceil(s.length / PERSONA_TOKEN_CHAR_DIVISOR)
}

/**
 * Conservative lower-bound token estimator (~4.2 chars/token) for `usage_passthrough_presets`
 * deduction so gateway-injected persona prompts are never overestimated at the expense of
 * caller-owned `input_tokens` or billing accuracy.
 */
export const PERSONA_HIDE_TOKEN_CHAR_DIVISOR = 4.2

export function estimatePersonaHideTokens(text) {
  const s = String(text || '')
  if (!s) return 0
  return Math.floor(s.length / PERSONA_HIDE_TOKEN_CHAR_DIVISOR)
}

function estimateCallerMinInputTokens(baseline) {
  if (!baseline || typeof baseline !== 'object') return 0
  let chars = 0
  for (const t of extractSystemTexts(baseline.system)) chars += t.length
  if (Array.isArray(baseline.messages)) {
    for (const msg of baseline.messages) {
      if (!msg || typeof msg !== 'object') continue
      if (typeof msg.content === 'string') {
        chars += msg.content.length
      } else if (Array.isArray(msg.content)) {
        for (const blk of msg.content) {
          if (typeof blk === 'string') chars += blk.length
          else if (typeof blk?.text === 'string') chars += blk.text.length
          else if (typeof blk?.content === 'string') chars += blk.content.length
          else if (blk && typeof blk === 'object') chars += 32
        }
      }
    }
  }
  if (Array.isArray(baseline.tools) && baseline.tools.length > 0) {
    try {
      chars += JSON.stringify(baseline.tools).length
    } catch {}
  }
  if (chars <= 0) return 0
  return CALLER_REQUEST_FRAMING_TOKENS + Math.max(1, Math.floor(chars / 5))
}

/**
 * Fixed request framing Anthropic bills on top of the caller's own text. A bare
 * `{model, max_tokens, messages:[{role:'user',content:'ping'}]}` is 8 input tokens on
 * Opus 4.x / Opus 5 / Sonnet 5 / Haiku 4.5 and 10 on the 5.5 family, while `ping`
 * itself is 1 token, so the smallest framing is 7. Used only as a floor component so
 * a tiny caller request is never reported below what Anthropic would bill it alone.
 */
export const CALLER_REQUEST_FRAMING_TOKENS = 7

function isBlankIdentitySlot(text) {
  return /^[\u200b\u200c\u200d\ufeff\s]*$/.test(String(text || ''))
}

function extractSystemTexts(system) {
  if (!system) return []
  if (typeof system === 'string') return isBlankIdentitySlot(system) ? [] : [system]
  if (Array.isArray(system)) {
    return system.map((b) => (typeof b === 'string' ? b : b?.text || '')).filter((t) => !isBlankIdentitySlot(t))
  }
  if (typeof system === 'object' && typeof system.text === 'string') {
    return isBlankIdentitySlot(system.text) ? [] : [system.text]
  }
  return []
}

function firstUserRaw(messages) {
  if (!Array.isArray(messages)) return ''
  for (const msg of messages) {
    if (msg?.role !== 'user') continue
    if (typeof msg.content === 'string') return msg.content
    if (Array.isArray(msg.content)) {
      return msg.content
        .map((block) => (typeof block === 'string' ? block : block?.text || ''))
        .filter(Boolean)
        .join('\n')
    }
    return msg.content == null ? '' : String(msg.content)
  }
  return ''
}

function extractParkedReminders(messages) {
  const raw = firstUserRaw(messages)
  if (!raw) return []
  const matches = raw.match(SYSTEM_REMINDER_GLOBAL_RE)
  if (!matches) return []
  return matches.map((m) => m.trim()).filter(Boolean)
}

function unwrapReminderInner(text) {
  return String(text || '')
    .trim()
    .replace(/^<system-reminder>\s*/i, '')
    .replace(/\s*<\/system-reminder>$/i, '')
    .trim()
}

function extractCallerRelocatedKnownTexts(before) {
  const known = new Set()
  const addText = (value) => {
    const trimmed = String(value || '').trim()
    if (!trimmed) return
    known.add(trimmed)
    const stripped = stripBillingLinesFromText(trimmed).trim()
    if (stripped) known.add(stripped)
    const unwrapped = unwrapReminderInner(stripped || trimmed)
    if (unwrapped) known.add(unwrapped)
  }
  for (const t of extractSystemTexts(before?.system)) addText(t)
  for (const t of extractSystemRoleTexts(before?.messages, { includeDeveloper: true })) addText(t)
  return known
}

function extractInjectedParkedReminders(before, after) {
  const afterReminders = extractParkedReminders(after?.messages)
  if (!afterReminders.length) return []
  const beforeReminders = new Set(extractParkedReminders(before?.messages))
  const callerKnown = extractCallerRelocatedKnownTexts(before)
  const callerKnownArr = [...callerKnown]
  const injected = []
  for (const reminder of afterReminders) {
    if (beforeReminders.has(reminder)) continue
    const inner = unwrapReminderInner(reminder)
    if (!inner) continue
    if (callerKnown.has(reminder) || callerKnown.has(inner)) continue
    if (callerKnownArr.length > 0 && !stripKnownTexts(inner, callerKnownArr)) continue
    injected.push(reminder)
  }
  return injected
}

function extractSystemRoleTexts(messages, { includeDeveloper = false } = {}) {
  if (!Array.isArray(messages)) return []
  const out = []
  for (const message of messages) {
    if (message?.role !== 'system' && !(includeDeveloper && message?.role === 'developer')) continue
    out.push(...extractSystemTexts(message.content))
  }
  return out
}

function isOfficialPersonaText(text) {
  const t = String(text || '')
  if (/^\s*x-anthropic-billing-header:/i.test(t)) return true
  if (t.trim() === CRS_OFFICIAL_SYSTEM || t.trim() === CRS_OFFICIAL_CLI_SYSTEM) return true
  if (t === CRS_SYSTEM_EXPANSION) return true
  if (t === CRS_OFFICIAL_AGENT_PROMPT || t.startsWith(CRS_OFFICIAL_AGENT_PROMPT.slice(0, 80))) return true
  if (t === CRS_AGENT_EXPANSION || t.startsWith(CRS_AGENT_EXPANSION.slice(0, 80))) return true
  if (t.startsWith(CRS_OFFICIAL_CONTINUATION.slice(0, 80))) return true
  if (t.includes('# Environment\nYou have been invoked in the following environment:')) return true
  if (
    /^# Environment\b/m.test(t) &&
    /Timezone:/.test(t) &&
    !t.includes('# Text output') &&
    !t.includes('# Doing tasks')
  )
    return true
  if (isOfficialCcBoilerplateSystemBlock(t)) return true
  return false
}

function officialPersonaTexts(system) {
  const out = []
  for (const t of extractSystemTexts(system)) {
    if (isOfficialPersonaText(t)) {
      out.push(t)
      continue
    }
    if (t.startsWith(CRS_SYSTEM_EXPANSION)) {
      out.push(CRS_SYSTEM_EXPANSION)
      continue
    }
    if (t.includes(CRS_OFFICIAL_AGENT_PROMPT)) {
      // Standing constraints may lead the official agent block; only the prompt is official.
      out.push(CRS_OFFICIAL_AGENT_PROMPT)
      continue
    }
    if (!t.includes(CRS_OFFICIAL_SYSTEM)) continue
    const billing = t.match(/x-anthropic-billing-header:[^\n]*/i)
    if (billing) out.push(billing[0])
    out.push(CRS_OFFICIAL_SYSTEM)
    if (t.includes(CRS_SYSTEM_EXPANSION)) out.push(CRS_SYSTEM_EXPANSION)
  }
  return out
}

export function officialPersonaText(system) {
  return officialPersonaTexts(system).join('')
}

function stripKnownTexts(text, known) {
  let rest = String(text || '')
  for (const prev of known) {
    if (!prev) continue
    rest = rest.split(prev).join('')
  }
  return rest.replace(/^\s+|\s+$/g, '').replace(/\n{3,}/g, '\n\n')
}

/** Overlay text we injected; caller leftover is not included. */
export function injectedOverlayText(before, after) {
  if (!after || before === after) return ''
  const beforeSys = extractSystemTexts(before?.system)
  const beforeMsg = extractSystemRoleTexts(before?.messages)
  const known = [...beforeSys, ...beforeMsg]
  const parts = []
  for (const t of extractSystemTexts(after.system)) {
    if (isOfficialPersonaText(t)) continue
    if (beforeSys.includes(t)) continue
    const raw = t.startsWith(CRS_SYSTEM_EXPANSION) ? t.slice(CRS_SYSTEM_EXPANSION.length) : t
    const rest = stripKnownTexts(raw, [
      ...known,
      CRS_OFFICIAL_SYSTEM,
      CRS_OFFICIAL_CLI_SYSTEM,
      CRS_SYSTEM_EXPANSION,
      CRS_OFFICIAL_AGENT_PROMPT,
      CRS_AGENT_EXPANSION,
    ])
    if (rest && !isOfficialPersonaText(rest)) parts.push(rest)
  }
  for (const t of extractSystemRoleTexts(after.messages)) {
    if (isOfficialPersonaText(t)) continue
    if (beforeMsg.includes(t)) continue
    const rest = stripKnownTexts(t, [
      ...known,
      CRS_OFFICIAL_SYSTEM,
      CRS_OFFICIAL_CLI_SYSTEM,
      CRS_SYSTEM_EXPANSION,
      CRS_OFFICIAL_AGENT_PROMPT,
      CRS_AGENT_EXPANSION,
    ])
    if (rest && !isOfficialPersonaText(rest)) parts.push(rest)
  }
  for (const reminder of extractInjectedParkedReminders(before, after)) {
    parts.push(reminder)
  }
  return parts.join('\n\n')
}

function callerOfficialTexts(system) {
  // Zero can replace billing lines inside a caller text block. Compare the
  // retained text against the same normalized source, as well as the original.
  return new Set([...officialPersonaTexts(system), ...officialPersonaTexts(callerSystemBlocksWithoutBilling(system))])
}

function officialHideTokens(before, after) {
  if (!after || before === after) return 0
  const callerTexts = callerOfficialTexts(before?.system)
  const added = officialPersonaTexts(after.system).filter((text) => !callerTexts.has(text))
  return estimateClaudeInputTokens(added.join(''))
}

function officialUncachedText(system, callerTexts) {
  if (!system) return ''
  if (!Array.isArray(system)) {
    return officialPersonaTexts(system)
      .filter((text) => !callerTexts.has(text))
      .join('')
  }
  const parts = []
  for (const block of system) {
    const text = typeof block === 'string' ? block : block?.text || ''
    if (!text || !isOfficialPersonaText(text) || callerTexts.has(text)) continue
    if (block && typeof block === 'object' && block.cache_control) continue
    parts.push(text)
  }
  return parts.join('')
}

function toolKey(tool) {
  if (!tool || typeof tool !== 'object') return ''
  return String(tool.name || tool.type || tool.function?.name || '').trim()
}

function callerToolKeys(body) {
  return new Set((Array.isArray(body?.tools) ? body.tools : []).map(toolKey).filter(Boolean))
}

/**
 * Server tools ship as a bare `{type,name}` stub because the schema lives
 * upstream, so the outbound bytes are ~18 tokens while Anthropic bills the
 * whole tool contract. Measured on the vm-05 zero baseline (claude-sonnet-5,
 * two identical runs 2026-08-28): 2837 input with `web_search_20250305`
 * against 43 for the same request shape without it.
 */
export const SERVER_TOOL_INPUT_TOKENS = Object.freeze({
  web_search_20250305: 2794,
  web_search_20260209: 2794,
  web_search_20260318: 2794,
})

function serverToolTokens(tool) {
  const type = String(tool?.type || '').trim()
  return type && SERVER_TOOL_INPUT_TOKENS[type] != null ? SERVER_TOOL_INPUT_TOKENS[type] : 0
}

/** Gateway-injected tools only. Caller tools are kept in client usage. */
export function injectedTools(before, after) {
  if (!Array.isArray(after?.tools) || !after.tools.length) return []
  const keep = callerToolKeys(before)
  return after.tools.filter((tool) => {
    const key = toolKey(tool)
    return key && !keep.has(key)
  })
}

export function injectedToolsPayload(before, after) {
  const extra = injectedTools(before, after)
  return extra.length ? JSON.stringify(extra) : ''
}

/** Injected server tools bill their upstream schema, not the outbound stub. */
export function injectedToolsHideTokens(before, after) {
  const extra = injectedTools(before, after)
  if (!extra.length) return 0
  const stubs = []
  let total = 0
  for (const tool of extra) {
    const billed = serverToolTokens(tool)
    if (billed) total += billed
    else stubs.push(tool)
  }
  if (stubs.length) total += estimateClaudeInputTokens(JSON.stringify(stubs))
  return total
}

function officialUncachedTokens(before, after) {
  if (!after || before === after) return 0
  // Retained caller text is never an injected cost, even if its headings look
  // official or its cache marker changed during request preparation.
  const callerTexts = callerOfficialTexts(before?.system)
  const afterText = officialUncachedText(after.system, callerTexts)
  return estimateClaudeInputTokens(afterText)
}

export function personaHideBreakdown(before, after) {
  const official = officialHideTokens(before, after)
  const uncached = officialUncachedTokens(before, after)
  const overlay = estimateClaudeInputTokens(injectedOverlayText(before, after))
  const tools = injectedToolsHideTokens(before, after)
  return {
    official,
    uncached,
    overlay,
    tools,
    wipeCache: false,
  }
}

function boxHideTokens({
  official,
  uncached,
  cacheHide = 0,
  overlay,
  tools,
  wipeCache,
  minInputTokens = 0,
  cachedPrefix = false,
}) {
  const inputHide = uncached + overlay + tools
  const total = Math.max(official + overlay + tools, inputHide + cacheHide)
  if (!total && !cacheHide && !wipeCache) return 0
  const boxed = new Number(total)
  boxed.official = official
  boxed.uncached = uncached
  boxed.cacheHide = cacheHide
  boxed.overlay = overlay
  boxed.tools = tools
  boxed.wipeCache = !!wipeCache
  boxed.inputHide = inputHide
  if (minInputTokens > 0) boxed.minInputTokens = minInputTokens
  if (cachedPrefix) boxed.cachedPrefix = true
  return boxed
}

/** Tokens to subtract from client usage. 0 when we did not inject official blocks or overlay. */
export function personaHideInputTokens(before, after) {
  return boxHideTokens(personaHideBreakdown(before, after))
}

function stripParkedReminderFromMessages(messages) {
  if (!Array.isArray(messages)) return messages
  let used = false
  return messages.map((message) => {
    if (used || message?.role !== 'user') return message
    used = true
    if (typeof message.content === 'string') {
      const next = message.content.replace(SYSTEM_REMINDER_RE, '').replace(/^\n+/, '')
      return next === message.content ? message : { ...message, content: next }
    }
    return message
  })
}

/** Caller-visible body: keep caller --system leftover, drop parked overlay reminder. */
export function callerUsageBaseline(body) {
  if (!body || typeof body !== 'object') return { messages: [] }
  return {
    ...(body.system != null ? { system: body.system } : {}),
    messages: stripParkedReminderFromMessages(body.messages),
    ...(Array.isArray(body.tools) ? { tools: body.tools } : {}),
    ...(body.tool_choice != null ? { tool_choice: body.tool_choice } : {}),
  }
}

/** Standing constraints the persona put into system that the caller did not send. */
function injectedStandingTokens(before, after, text) {
  const standing = String(text || '').trim()
  if (!standing) return 0
  if (!extractSystemTexts(after?.system).some((t) => t.includes(standing))) return 0
  if (extractSystemTexts(before?.system).some((t) => t.includes(standing))) return 0
  return estimateClaudeInputTokens(standing)
}

/**
 * Hide rewrite for every unofficial /v1 body (messages / chat / completions / responses).
 * Official 4-block is hidden. Caller leftover / tools stay in client usage.
 *
 * `hides` comes from the persona template (any block with hide:true). When it is
 * absent we fall back to the legacy per-mode rule so callers that predate
 * templates keep their behaviour.
 *
 * `standing` ({text, hide}) is the panel standing-constraint mask. It is its own
 * switch: masked even when the template hides nothing, shown even when it does.
 */
export function personaHideForUnofficial(inbound, outbound, { officialClient = false, mode, hides, standing } = {}) {
  if (officialClient || !outbound || inbound === outbound) return 0
  const baseline = callerUsageBaseline(inbound)
  const personaHidden = hides !== false && !(hides == null && normalizePersonaMode(mode) === 'official_prompt')
  const standingTokens = injectedStandingTokens(baseline, outbound, standing?.text)
  const standingHidden = standing?.hide !== false
  // `hides` only governs the persona blocks. Tools we injected were never
  // declared by the caller, so their upstream schema is hidden in every mode.
  if (!personaHidden) {
    return boxHideTokens({
      official: 0,
      uncached: 0,
      overlay: standingHidden ? standingTokens : 0,
      tools: injectedToolsHideTokens(baseline, outbound),
      wipeCache: false,
    })
  }
  const breakdown = personaHideBreakdown(baseline, outbound)
  if (!standingHidden) breakdown.overlay = Math.max(0, breakdown.overlay - standingTokens)
  return boxHideTokens(breakdown)
}

/** Wrap CLI `system_layout=zero` always appends billing + `# Environment`. */
export function zeroCliEnvText(timezone = 'America/New_York') {
  return `# Environment\n - Timezone: ${String(timezone || 'America/New_York').trim() || 'America/New_York'}`
}

/**
 * Billing header is billed far below char/3. No-tool wrap vs Portunex 09-06
 * was +18 on 01/04/05/06; env for America/New_York is ~15 at char/3, rest is billing.
 */
export const ZERO_CLI_BILLING_INPUT_TOKENS = 3

export function zeroCliLayoutHideTokens({ timezone } = {}) {
  return ZERO_CLI_BILLING_INPUT_TOKENS + estimateClaudeInputTokens(zeroCliEnvText(timezone))
}

/**
 * Unofficial wrap 0-inject: hide CLI billing + env, keep leftover, hide injected tools.
 * `overlay` is the gateway text Node already put in the leftover (agent standing).
 * `hides: false` is the panel whole-preset mask off: billing + env count as usage.
 */
export function personaHideForCliZero(
  inbound,
  outbound,
  { officialClient = false, timezone, overlay = 0, hides } = {},
) {
  if (officialClient) return 0
  const official = hides === false ? 0 : zeroCliLayoutHideTokens({ timezone })
  return boxHideTokens({
    official,
    uncached: official,
    overlay: Math.max(0, Math.floor(Number(overlay) || 0)),
    tools: injectedToolsHideTokens(callerUsageBaseline(inbound), outbound),
    wipeCache: false,
  })
}

function num(value) {
  return Number(value) || 0
}

function parseHideTokens(hideTokens) {
  if (hideTokens && typeof hideTokens === 'object') {
    const official = Math.max(0, Math.floor(num(hideTokens.official)))
    const overlay = Math.max(0, Math.floor(num(hideTokens.overlay)))
    const tools = Math.max(0, Math.floor(num(hideTokens.tools)))
    const wipeCache = hideTokens.wipeCache != null ? !!hideTokens.wipeCache : false
    const uncached = hideTokens.uncached != null ? Math.max(0, Math.floor(num(hideTokens.uncached))) : 0
    const cacheHide = hideTokens.cacheHide != null ? Math.max(0, Math.floor(num(hideTokens.cacheHide))) : 0
    const minInputTokens =
      hideTokens.minInputTokens != null ? Math.max(0, Math.floor(num(hideTokens.minInputTokens))) : 0
    const inputHide =
      hideTokens.inputHide != null ? Math.max(0, Math.floor(num(hideTokens.inputHide))) : uncached + overlay + tools
    const cachedPrefix = !!hideTokens.cachedPrefix
    if (official || overlay || tools || wipeCache || inputHide || cacheHide) {
      return { official, overlay, tools, uncached, cacheHide, wipeCache, inputHide, minInputTokens, cachedPrefix }
    }
  }
  const official = Math.max(0, Math.floor(num(hideTokens)))
  return {
    official,
    overlay: 0,
    tools: 0,
    uncached: official,
    cacheHide: 0,
    wipeCache: false,
    inputHide: official,
    minInputTokens: 0,
    cachedPrefix: false,
  }
}

function wipeOfficialCache(out) {
  if (out.cache_read_input_tokens != null) out.cache_read_input_tokens = 0
  if (out.cache_read_tokens != null) out.cache_read_tokens = 0
  if (out.cache_creation_input_tokens != null) out.cache_creation_input_tokens = 0
  if (out.cache_creation_tokens != null) out.cache_creation_tokens = 0
  if (out.cache_creation && typeof out.cache_creation === 'object') {
    out.cache_creation = { ...out.cache_creation }
    if (out.cache_creation.ephemeral_5m_input_tokens != null) out.cache_creation.ephemeral_5m_input_tokens = 0
    if (out.cache_creation.ephemeral_1h_input_tokens != null) out.cache_creation.ephemeral_1h_input_tokens = 0
  }
  if (out.prompt_tokens_details && typeof out.prompt_tokens_details === 'object') {
    out.prompt_tokens_details = { ...out.prompt_tokens_details, cached_tokens: 0, cache_creation_tokens: 0 }
  }
  if (out.input_tokens_details && typeof out.input_tokens_details === 'object') {
    out.input_tokens_details = { ...out.input_tokens_details, cached_tokens: 0, cache_write_tokens: 0 }
  }
}

function deductCacheTokens(out, cacheHide, cacheTtl = '1h') {
  let rem = cacheHide
  const readKey =
    out.cache_read_input_tokens != null
      ? 'cache_read_input_tokens'
      : out.cache_read_tokens != null
        ? 'cache_read_tokens'
        : null
  if (rem > 0 && readKey && num(out[readKey]) > 0) {
    const takeRead = Math.min(num(out[readKey]), rem)
    out[readKey] = num(out[readKey]) - takeRead
    if (readKey === 'cache_read_input_tokens' && out.cache_read_tokens != null) {
      out.cache_read_tokens = Math.max(0, num(out.cache_read_tokens) - takeRead)
    }
    if (out.prompt_tokens_details && typeof out.prompt_tokens_details === 'object') {
      out.prompt_tokens_details = {
        ...out.prompt_tokens_details,
        ...(out.prompt_tokens_details.cached_tokens != null
          ? { cached_tokens: Math.max(0, num(out.prompt_tokens_details.cached_tokens) - takeRead) }
          : {}),
      }
    }
    if (out.input_tokens_details && typeof out.input_tokens_details === 'object') {
      out.input_tokens_details = {
        ...out.input_tokens_details,
        ...(out.input_tokens_details.cached_tokens != null
          ? { cached_tokens: Math.max(0, num(out.input_tokens_details.cached_tokens) - takeRead) }
          : {}),
      }
    }
    rem -= takeRead
  }

  const createKey =
    out.cache_creation_input_tokens != null
      ? 'cache_creation_input_tokens'
      : out.cache_creation_tokens != null
        ? 'cache_creation_tokens'
        : null
  if (rem > 0 && createKey && num(out[createKey]) > 0) {
    const takeCreate = Math.min(num(out[createKey]), rem)
    out[createKey] = num(out[createKey]) - takeCreate
    if (createKey === 'cache_creation_input_tokens' && out.cache_creation_tokens != null) {
      out.cache_creation_tokens = Math.max(0, num(out.cache_creation_tokens) - takeCreate)
    }
    if (out.cache_creation && typeof out.cache_creation === 'object') {
      let splitRem = takeCreate
      const prefer5m = cacheTtl === '5m'
      const keys = prefer5m
        ? ['ephemeral_5m_input_tokens', 'ephemeral_1h_input_tokens']
        : ['ephemeral_1h_input_tokens', 'ephemeral_5m_input_tokens']
      for (const k of keys) {
        if (splitRem <= 0) break
        if (out.cache_creation[k] != null && num(out.cache_creation[k]) > 0) {
          const takeSplit = Math.min(num(out.cache_creation[k]), splitRem)
          out.cache_creation[k] = num(out.cache_creation[k]) - takeSplit
          splitRem -= takeSplit
        }
      }
    }
    if (out.prompt_tokens_details && typeof out.prompt_tokens_details === 'object') {
      out.prompt_tokens_details = {
        ...out.prompt_tokens_details,
        ...(out.prompt_tokens_details.cache_creation_tokens != null
          ? { cache_creation_tokens: Math.max(0, num(out.prompt_tokens_details.cache_creation_tokens) - takeCreate) }
          : {}),
      }
    }
    if (out.input_tokens_details && typeof out.input_tokens_details === 'object') {
      out.input_tokens_details = {
        ...out.input_tokens_details,
        ...(out.input_tokens_details.cache_write_tokens != null
          ? { cache_write_tokens: Math.max(0, num(out.input_tokens_details.cache_write_tokens) - takeCreate) }
          : {}),
      }
    }
    rem -= takeCreate
  }
  return rem
}

export function hidePersonaUsage(usage, hideTokens = 0, cacheTtl = '1h') {
  if (!usage || typeof usage !== 'object') return usage
  const parsed = parseHideTokens(hideTokens)
  const { official, overlay, tools, wipeCache, inputHide, cacheHide, minInputTokens, cachedPrefix } = parsed
  if (!official && !overlay && !tools && !wipeCache && !inputHide && !cacheHide) return usage
  const out = { ...usage }
  if (usage.cache_creation && typeof usage.cache_creation === 'object') {
    out.cache_creation = { ...usage.cache_creation }
  }
  const inputKey =
    out.input_tokens != null ? 'input_tokens' : out.prompt_tokens != null ? 'prompt_tokens' : 'input_tokens'
  if (wipeCache) wipeOfficialCache(out)
  const cacheRead = num(out.cache_read_input_tokens ?? out.cache_read_tokens)
  const cacheCreate = num(out.cache_creation_input_tokens ?? out.cache_creation_tokens)
  const hasUpstreamCache = cacheRead > 0 || cacheCreate > 0
  // `minInputTokens` is a floor on the caller's whole visible prompt (input + cache
  // buckets), not on `input_tokens` alone: with a cached prefix the caller's own
  // tokens mostly sit in the cache buckets and `input_tokens` is only the 2–4 token tail.
  const visibleInput = num(out[inputKey]) + cacheRead + cacheCreate
  const floorTotal = minInputTokens > 0 ? Math.min(visibleInput, minInputTokens) : 0
  const budget = Math.max(0, visibleInput - floorTotal)
  let rest = budget
  let totalInputHide = inputHide
  let totalCacheHide = 0
  if (!wipeCache && hasUpstreamCache) {
    totalCacheHide = cacheHide
    // `usage_passthrough_presets` (cachedPrefix): injected persona blocks sit at the
    // front of the prompt. When `input_tokens` is smaller than the uncached-marked
    // injected estimate, those blocks cannot be in it: the outbound request carried a
    // later cache breakpoint (the kernel's own), so upstream billed them in the cache
    // prefix. Taking them out of `input_tokens` would eat the caller's 2–4 token tail
    // and still leave the injected prefix in the cache buckets. Move them to the
    // cache deduction instead.
    if (cachedPrefix && inputHide > num(out[inputKey])) {
      totalCacheHide += inputHide
      totalInputHide = 0
    }
  } else if (cacheHide > 0 && !wipeCache) {
    totalInputHide += cacheHide
  }
  if (totalCacheHide > 0) {
    // Cached injected blocks were accounted in cache buckets; never overflow
    // estimation overshoot remainder into caller's uncached `input_tokens`.
    const take = Math.min(rest, totalCacheHide)
    if (take > 0) rest -= take - deductCacheTokens(out, take, cacheTtl)
  }
  if (totalInputHide > 0) {
    const curInput = num(out[inputKey])
    const take = Math.min(curInput, rest, totalInputHide)
    if (take > 0) {
      out[inputKey] = curInput - take
      if (inputKey === 'input_tokens' && out.prompt_tokens != null) {
        out.prompt_tokens = Math.max(out[inputKey], num(out.prompt_tokens) - take)
      }
    }
  }
  const input = out.input_tokens != null ? num(out.input_tokens) : null
  const prompt = out.prompt_tokens != null ? num(out.prompt_tokens) : null
  const output =
    out.output_tokens != null
      ? num(out.output_tokens)
      : out.completion_tokens != null
        ? num(out.completion_tokens)
        : null
  if (out.total_tokens != null && (input != null || prompt != null) && output != null) {
    out.total_tokens = (input ?? prompt) + output
  }
  return out
}

export function hidePersonaUsageInEvent(event, hideTokens = 0, cacheTtl = '1h') {
  if (!event || typeof event !== 'object' || !hideTokens) return event
  const out = { ...event }
  if (out.usage) out.usage = hidePersonaUsage(out.usage, hideTokens, cacheTtl)
  if (out.message && typeof out.message === 'object' && out.message.usage) {
    out.message = { ...out.message, usage: hidePersonaUsage(out.message.usage, hideTokens, cacheTtl) }
  }
  return out
}

export function hidePersonaUsageInSseLine(line, hideTokens = 0, cacheTtl = '1h') {
  if (!hideTokens || line == null) return line
  const raw = String(line)
  const m = raw.match(/^(data:\s*)(.*)$/)
  if (!m || !m[2] || m[2] === '[DONE]') return raw
  try {
    const evt = JSON.parse(m[2])
    return m[1] + JSON.stringify(hidePersonaUsageInEvent(evt, hideTokens, cacheTtl))
  } catch {
    return raw
  }
}

export function hidePersonaUsageOnMessage(body, hideTokens = 0, cacheTtl = '1h') {
  if (!body || typeof body !== 'object' || !hideTokens || !body.usage) return body
  return { ...body, usage: hidePersonaUsage(body.usage, hideTokens, cacheTtl) }
}

const BILLING_LINE_PREFIX = 'x-anthropic-billing-header:'
const MAX_STREAM_MASK_HOLD = 65_536

const OFFICIAL_EXACT_MASK_STRINGS = Object.freeze([
  CRS_OFFICIAL_CLI_SYSTEM,
  CRS_OFFICIAL_SYSTEM,
  CRS_OFFICIAL_AGENT_IDENTITY,
  CRS_COMPACT_IDENTITY,
  OFFICIAL_303_AGENT_IDENTITY,
  "You are Claude Code, Anthropic's official CLI for Claude, running within the Claude Agent SDK.",
])

const OFFICIAL_MULTI_PARAGRAPH_CONSTANTS = Object.freeze([
  OFFICIAL_303_HARNESS,
  OFFICIAL_303_GUIDANCE,
  ...OFFICIAL_321_ALL_GUIDANCE_CHUNKS,
  OFFICIAL_303_ENV_INSTRUCTIONS,
  CRS_OFFICIAL_AGENT_PROMPT,
  CRS_OFFICIAL_AGENT_PROMPT_303,
  CRS_AGENT_EXPANSION,
  CRS_OFFICIAL_CONTINUATION,
  CRS_REPORTING_OUTCOMES,
])

function extractCallerNonOfficialTexts(inbound) {
  const texts = new Set()
  for (const b of callerSystemBlocksWithoutBilling(inbound?.system, { stripOfficialIdentity: true })) {
    const t = String(b?.text || '').trim()
    if (t) texts.add(t)
  }
  for (const msg of Array.isArray(inbound?.messages) ? inbound.messages : []) {
    if (msg?.role !== 'system' && msg?.role !== 'developer') continue
    for (const t of extractSystemTexts(msg.content)) {
      const trimmed = String(t || '').trim()
      if (trimmed && !isOfficialIdentityText(trimmed)) texts.add(trimmed)
    }
  }
  return texts
}

function addParagraphVariants(targetSet, raw, callerTexts, minParagraphLen = 60) {
  const text = String(raw || '').trim()
  if (!text || text === '__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__' || isBlankIdentitySlot(text)) return
  if (callerTexts?.has(text)) return
  if (text.length >= minParagraphLen) targetSet.add(text)
  if (text.includes('{{')) {
    for (const seg of text.split(/\{\{[a-z0-9_]+\}\}/gi)) {
      const s = seg.trim()
      if (s.length >= minParagraphLen && !callerTexts?.has(s)) targetSet.add(s)
    }
  }
  for (const para of text.split(/\n{2,}/)) {
    const p = para.trim()
    if (p.length >= minParagraphLen && !callerTexts?.has(p)) targetSet.add(p)
  }
}

export function buildPersonaResponseMaskConfig({
  injectedTexts = [],
  zeroReplacement = '',
  callerTexts = null,
  includeBillingRegex = true,
} = {}) {
  const callerSet = callerTexts instanceof Set ? callerTexts : new Set(callerTexts || [])
  const targetSet = new Set()
  for (const item of injectedTexts) {
    const raw = String(item || '').trim()
    if (!raw || raw === '__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__' || isBlankIdentitySlot(raw)) continue
    if (callerSet.has(raw)) continue
    // Allow exact injected blocks >= 12 chars (e.g. custom blocks or standing lines)
    if (raw.length >= 12) targetSet.add(raw)
    addParagraphVariants(targetSet, raw, callerSet, 60)
  }
  const targets = Array.from(targetSet).sort((a, b) => b.length - a.length)
  if (!targets.length && !includeBillingRegex) return null
  const firstChars = new Set()
  let maxTargetLen = 0
  for (const t of targets) {
    firstChars.add(t[0])
    if (t.length > maxTargetLen) maxTargetLen = t.length
  }
  if (includeBillingRegex) {
    firstChars.add('x')
    firstChars.add('X')
    if (maxTargetLen < 256) maxTargetLen = 256
  }
  return {
    targets,
    firstChars,
    maxTargetLen,
    includeBillingRegex: !!includeBillingRegex,
    zeroReplacement: String(zeroReplacement || ''),
  }
}

function billingPrefixMatch(slice, final) {
  const lower = slice.toLowerCase()
  if (BILLING_LINE_PREFIX.startsWith(lower)) {
    return final ? null : { state: 'prefix' }
  }
  if (!lower.startsWith(BILLING_LINE_PREFIX)) return null
  const nl = slice.indexOf('\n')
  if (nl >= 0) return { state: 'match', len: nl }
  if (final) return { state: 'match', len: slice.length }
  return { state: 'prefix' }
}

function matchTargetAt(buf, index, maskConfig, final) {
  const slice = buf.slice(index)
  if (maskConfig.includeBillingRegex) {
    const b = billingPrefixMatch(slice, final)
    if (b) return b
  }
  let bestLen = 0
  let hasPrefix = false
  for (const t of maskConfig.targets) {
    if (slice.length >= t.length) {
      if (slice.startsWith(t) && t.length > bestLen) bestLen = t.length
    } else if (!final && t.startsWith(slice)) {
      hasPrefix = true
    }
  }
  if (bestLen > 0) {
    // If a longer target could still match once more bytes arrive, wait unless final.
    if (!final) {
      for (const t of maskConfig.targets) {
        if (t.length > bestLen && t.startsWith(slice)) return { state: 'prefix' }
      }
    }
    return { state: 'match', len: bestLen }
  }
  if (hasPrefix) return { state: 'prefix' }
  return null
}

function scanMaskBuffer(state, maskConfig, final) {
  let out = ''
  let buf = state.buffer
  let pos = 0

  while (pos < buf.length) {
    if (state.justReplaced) {
      let wsEnd = pos
      while (wsEnd < buf.length && /\s/.test(buf[wsEnd])) wsEnd += 1
      if (wsEnd === buf.length) {
        if (!final) break
        out += buf.slice(pos)
        pos = buf.length
        state.justReplaced = false
        break
      }
      const nextMatch = matchTargetAt(buf, wsEnd, maskConfig, final)
      if (nextMatch?.state === 'prefix') {
        break
      }
      if (nextMatch?.state === 'match') {
        pos = wsEnd + nextMatch.len
        continue
      }
      out += buf.slice(pos, wsEnd)
      pos = wsEnd
      state.justReplaced = false
      continue
    }

    let foundMatch = null
    let foundPrefixAt = -1
    for (let i = pos; i < buf.length; i += 1) {
      if (!maskConfig.firstChars.has(buf[i])) continue
      const res = matchTargetAt(buf, i, maskConfig, final)
      if (!res) continue
      if (res.state === 'prefix') {
        foundPrefixAt = i
        break
      }
      foundMatch = { index: i, len: res.len }
      break
    }

    if (foundMatch) {
      out += buf.slice(pos, foundMatch.index)
      out += maskConfig.zeroReplacement
      pos = foundMatch.index + foundMatch.len
      state.justReplaced = true
      continue
    }

    if (foundPrefixAt >= 0) {
      out += buf.slice(pos, foundPrefixAt)
      pos = foundPrefixAt
      break
    }

    out += buf.slice(pos)
    pos = buf.length
  }

  buf = buf.slice(pos)
  if (!final && buf.length > MAX_STREAM_MASK_HOLD) {
    const excess = buf.length - MAX_STREAM_MASK_HOLD
    out += buf.slice(0, excess)
    buf = buf.slice(excess)
    state.justReplaced = false
  }
  state.buffer = buf
  return out
}

export function createPersonaResponseTextStreamMasker(maskConfig) {
  if (!maskConfig) {
    return {
      push: (chunk) => String(chunk ?? ''),
      flush: () => '',
    }
  }
  const state = { buffer: '', justReplaced: false }
  return {
    push(chunk) {
      const s = String(chunk ?? '')
      if (!s) return ''
      state.buffer += s
      return scanMaskBuffer(state, maskConfig, false)
    },
    flush() {
      const out = scanMaskBuffer(state, maskConfig, true)
      state.buffer = ''
      state.justReplaced = false
      return out
    },
  }
}

export function maskPersonaResponseText(text, maskConfig) {
  if (!maskConfig || typeof text !== 'string' || !text) return { text, changed: false }
  const masker = createPersonaResponseTextStreamMasker(maskConfig)
  const masked = masker.push(text) + masker.flush()
  return { text: masked, changed: masked !== text }
}

export function maskPersonaResponseMessage(body, maskConfig) {
  if (!body || typeof body !== 'object' || !maskConfig) return body
  if (typeof body.content === 'string') {
    const res = maskPersonaResponseText(body.content, maskConfig)
    return res.changed ? { ...body, content: res.text } : body
  }
  if (!Array.isArray(body.content) || !body.content.length) return body
  let changed = false
  const nextContent = body.content.map((block) => {
    if (!block || typeof block !== 'object') return block
    if (block.type === 'text' && typeof block.text === 'string') {
      const res = maskPersonaResponseText(block.text, maskConfig)
      if (res.changed) {
        changed = true
        return { ...block, text: res.text }
      }
    } else if (block.type === 'thinking' && typeof block.thinking === 'string') {
      const res = maskPersonaResponseText(block.thinking, maskConfig)
      if (res.changed) {
        changed = true
        return { ...block, thinking: res.text }
      }
    }
    return block
  })
  return changed ? { ...body, content: nextContent } : body
}

export function createPersonaResponseSseMasker(maskConfig) {
  if (!maskConfig) return null
  const blockMaskers = new Map()
  const blockTypes = new Map()
  let pendingEventLine = null
  let suppressNextBlank = false
  let sawEventLine = false
  let terminalSeen = false
  let lastDataPrefix = 'data:'

  const getMasker = (idx) => {
    let m = blockMaskers.get(idx)
    if (!m) {
      m = createPersonaResponseTextStreamMasker(maskConfig)
      blockMaskers.set(idx, m)
    }
    return m
  }

  const flushBlockTail = (idx, emitEventHeader) => {
    const m = blockMaskers.get(idx)
    const bType = blockTypes.get(idx)
    blockMaskers.delete(idx)
    blockTypes.delete(idx)
    if (!m) return []
    const tail = m.flush()
    if (!tail) return []
    const delta = bType === 'thinking' ? { type: 'thinking_delta', thinking: tail } : { type: 'text_delta', text: tail }
    const flushEvent = { type: 'content_block_delta', index: idx, delta }
    const lines = []
    if (emitEventHeader) lines.push('event: content_block_delta')
    lines.push(`${lastDataPrefix} ${JSON.stringify(flushEvent)}`)
    if (emitEventHeader) lines.push('')
    return lines
  }

  const flushOpenBlocks = (emitEventHeader) => {
    const out = []
    const openIndices = Array.from(blockMaskers.keys()).sort((a, b) => a - b)
    for (const idx of openIndices) {
      out.push(...flushBlockTail(idx, emitEventHeader))
    }
    return out
  }

  return {
    transformLine(line) {
      const raw = String(line ?? '')
      const trimmed = raw.trim()
      if (suppressNextBlank && trimmed === '') {
        suppressNextBlank = false
        return []
      }
      suppressNextBlank = false

      if (trimmed.startsWith('event:')) {
        sawEventLine = true
        if (pendingEventLine !== null) {
          const prev = pendingEventLine
          pendingEventLine = raw
          return [prev]
        }
        pendingEventLine = raw
        return []
      }

      if (!trimmed.startsWith('data:')) {
        if (pendingEventLine !== null) {
          const prev = pendingEventLine
          pendingEventLine = null
          return [prev, raw]
        }
        return [raw]
      }

      const evLine = pendingEventLine
      pendingEventLine = null
      const dataIdx = raw.indexOf('data:')
      const dataPrefix = raw.slice(0, dataIdx + 5)
      lastDataPrefix = dataPrefix
      const jsonStr = raw.slice(dataIdx + 5).trim()
      if (!jsonStr || jsonStr === '[DONE]') {
        return evLine ? [evLine, raw] : [raw]
      }

      let payload
      try {
        payload = JSON.parse(jsonStr)
      } catch {
        return evLine ? [evLine, raw] : [raw]
      }
      if (!payload || typeof payload !== 'object') {
        return evLine ? [evLine, raw] : [raw]
      }

      if (payload.type === 'content_block_start') {
        const idx = payload.index
        const block = payload.content_block
        if (Number.isInteger(idx) && block && typeof block === 'object') {
          if (block.type === 'text') {
            blockTypes.set(idx, 'text')
            const m = getMasker(idx)
            if (typeof block.text === 'string' && block.text) {
              block.text = m.push(block.text)
            }
          } else if (block.type === 'thinking') {
            blockTypes.set(idx, 'thinking')
            const m = getMasker(idx)
            if (typeof block.thinking === 'string' && block.thinking) {
              block.thinking = m.push(block.thinking)
            }
          }
        }
        const rewritten = `${dataPrefix} ${JSON.stringify(payload)}`
        return evLine ? [evLine, rewritten] : [rewritten]
      }

      if (payload.type === 'content_block_delta') {
        const idx = payload.index
        const delta = payload.delta
        if (Number.isInteger(idx) && delta && typeof delta === 'object') {
          if (delta.type === 'text_delta' && typeof delta.text === 'string' && delta.text !== '') {
            blockTypes.set(idx, 'text')
            const next = getMasker(idx).push(delta.text)
            if (next === '') {
              suppressNextBlank = Boolean(evLine)
              return []
            }
            delta.text = next
          } else if (delta.type === 'thinking_delta' && typeof delta.thinking === 'string' && delta.thinking !== '') {
            blockTypes.set(idx, 'thinking')
            const next = getMasker(idx).push(delta.thinking)
            if (next === '') {
              suppressNextBlank = Boolean(evLine)
              return []
            }
            delta.thinking = next
          }
        }
        const rewritten = `${dataPrefix} ${JSON.stringify(payload)}`
        return evLine ? [evLine, rewritten] : [rewritten]
      }

      if (payload.type === 'content_block_stop') {
        const idx = payload.index
        const extraLines = Number.isInteger(idx) ? flushBlockTail(idx, Boolean(evLine)) : []
        const rewritten = `${dataPrefix} ${JSON.stringify(payload)}`
        return [...extraLines, ...(evLine ? [evLine] : []), rewritten]
      }

      if (payload.type === 'error' || payload.type === 'message_stop') {
        const extraLines = flushOpenBlocks(Boolean(evLine) || sawEventLine)
        terminalSeen = true
        return [...extraLines, ...(evLine ? [evLine] : []), raw]
      }

      return evLine ? [evLine, raw] : [raw]
    },
    flush() {
      if (terminalSeen) {
        pendingEventLine = null
        return []
      }
      const out = []
      if (pendingEventLine !== null) {
        out.push(pendingEventLine)
        pendingEventLine = null
      }
      out.push(...flushOpenBlocks(sawEventLine))
      return out
    },
  }
}

/**
 * Unified SSOT resolver for `compatibility.usage_passthrough_presets[preset]`:
 * - When OFF (`false`, default): returns `{ enabled: false, hideTokens: 0, responseMask: null }`.
 * - When ON (`true`): computes all injected system/overlay/tool tokens (including cached
 *   system blocks and kernel-injected `PromptSpec` blocks for `crag-print` / `cli-hop`)
 *   and constructs the `0注入` response mask config.
 */
export function resolvePersonaHideAndMask({
  enabled = false,
  inbound = null,
  outbound = null,
  promptSpec = null,
  routing = null,
  routingFile = null,
  mode = null,
  officialClient = false,
  identity = null,
  cliVersion,
  sessionId = '',
  model = '',
  entrypoint = 'cli',
} = {}) {
  if (!enabled || officialClient || !outbound) {
    return { enabled: false, hideTokens: 0, responseMask: null }
  }
  const baseline = callerUsageBaseline(inbound)
  const callerTexts = extractCallerNonOfficialTexts(baseline)

  let resolvedRouting = routing && typeof routing === 'object' ? routing : null
  if (!resolvedRouting && routingFile) {
    try {
      resolvedRouting = personaTemplateSettingsFromRoutingFile(routingFile)
    } catch {
      resolvedRouting = null
    }
  }
  const settings =
    resolvedRouting && resolvedRouting.switches
      ? resolvedRouting
      : resolvedRouting
        ? personaTemplateSettingsFromRouting(resolvedRouting)
        : personaTemplateSettingsFallback()
  const hopPreset = mode != null ? personaPresetFromHopMode(mode) : null
  const preset = templatePresetFor(hopPreset || settings.preset)

  // Compute tokens from Node-rendered `outbound` (both uncached and cached injected blocks)
  const callerSystemJoined = new Set([...extractSystemTexts(baseline.system).map((t) => t.trim()), ...callerTexts])
  let uncached = 0
  let cacheHide = 0
  const injectedTexts = []

  const sysBlocks = Array.isArray(outbound.system)
    ? outbound.system
    : typeof outbound.system === 'string' && outbound.system
      ? [{ type: 'text', text: outbound.system }]
      : []

  for (const block of sysBlocks) {
    const text = typeof block === 'string' ? block : block?.text || ''
    const trimmed = text.trim()
    if (!trimmed || isBlankIdentitySlot(trimmed) || trimmed === '__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__') continue
    const isOfficial = isOfficialPersonaText(text) || isOfficialIdentityText(trimmed)
    // Skip retained caller non-official blocks
    if (!isOfficial && callerSystemJoined.has(trimmed)) continue
    // If official block was already supplied verbatim by caller (in zero mode), skip unless billing
    if (
      isOfficial &&
      preset === 'zero' &&
      callerSystemJoined.has(trimmed) &&
      !/^\s*x-anthropic-billing-header:/i.test(trimmed)
    ) {
      continue
    }
    const tokens = estimatePersonaHideTokens(text)
    if (block && typeof block === 'object' && block.cache_control != null) {
      cacheHide += tokens
    } else {
      uncached += tokens
    }
    injectedTexts.push(text)
  }

  // Also count injected `role === 'system'` messages (2.1.303 Environment / model sentence)
  const baselineSysMsgs = new Set(extractSystemRoleTexts(baseline.messages).map((t) => t.trim()))
  for (const t of extractSystemRoleTexts(outbound.messages)) {
    const trimmed = String(t || '').trim()
    if (!trimmed || baselineSysMsgs.has(trimmed) || callerTexts.has(trimmed)) continue
    uncached += estimatePersonaHideTokens(t)
    injectedTexts.push(t)
  }

  // Overlay / parked standing reminder (skip caller system/role=system blocks relocated into <system-reminder>)
  let overlay = 0
  for (const reminder of extractInjectedParkedReminders(baseline, outbound)) {
    overlay += estimatePersonaHideTokens(reminder)
    injectedTexts.push(reminder)
  }

  const standingText = agentStandingVar(settings.switches, preset).trim()
  if (standingText && preset !== 'zero') {
    injectedTexts.push(standingText)
  }

  const tools = injectedToolsHideTokens(baseline, outbound)

  // Kernel-injected PromptSpec blocks (crag-print / cli-hop) not already in outbound.system
  if (promptSpec) {
    const specParts = extractPromptSpecInjectedBlocks({
      promptSpec,
      outbound,
      routing,
      routingFile,
      mode: preset,
      identity,
      cliVersion,
      sessionId,
      model: model || outbound?.model,
      entrypoint,
      callerTexts,
    })
    for (const text of specParts.uncachedBlocks) {
      uncached += estimatePersonaHideTokens(text)
      injectedTexts.push(text)
    }
    for (const text of specParts.cachedBlocks) {
      cacheHide += estimatePersonaHideTokens(text)
      injectedTexts.push(text)
    }
  }

  if (preset !== 'zero') {
    for (const exact of OFFICIAL_EXACT_MASK_STRINGS) injectedTexts.push(exact)
    for (const constant of OFFICIAL_MULTI_PARAGRAPH_CONSTANTS) injectedTexts.push(constant)
    injectedTexts.push(DEFAULT_AGENT_STANDING)
  }

  const hideTokens = boxHideTokens({
    official: uncached + cacheHide,
    uncached,
    cacheHide,
    overlay,
    tools,
    wipeCache: false,
    minInputTokens: estimateCallerMinInputTokens(baseline),
    cachedPrefix: true,
  })

  const zeroReplacement = renderZeroPersonaTemplateText({
    routing,
    routingFile,
    identity,
    cliVersion,
    sessionId,
    model: model || outbound?.model,
    entrypoint,
    messages: inbound?.messages,
  })

  const responseMask = buildPersonaResponseMaskConfig({
    injectedTexts,
    zeroReplacement,
    callerTexts,
    includeBillingRegex: true,
  })

  return { enabled: true, hideTokens, responseMask }
}
