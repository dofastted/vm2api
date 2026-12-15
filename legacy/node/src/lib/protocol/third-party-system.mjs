/**
 * Third-party & fixed-official CC system prompt deduplication and relocation.
 *
 * Anthropic rejects subscription OAuth traffic whose `system` field carries a
 * third-party agent prompt (OpenCode, Cline, ...) with a 400 "Third-party apps
 * now draw from your extra usage". Meanwhile, mixed low/high-version official
 * Claude Code traffic under `official` / `official_full` must have its inbound
 * billing header and official prompt boilerplate stripped completely so the
 * outbound `system[]` is strictly locked to the configured official version
 * (zero dual prompts), while appended user/MCP/auxiliary task blocks move
 * idempotently into `messages[firstUser]` wrapped in `<system-reminder>`.
 */
import { CLI_IDENTITY } from '../identity/persona-template.mjs'
import {
  CRS_AGENT_EXPANSION,
  CRS_OFFICIAL_AGENT_PROMPT,
  CRS_OFFICIAL_CONTINUATION,
} from '../identity/official-cc-system-2.1.241.mjs'
import { CRS_OFFICIAL_AGENT_PROMPT_303 } from '../identity/official-cc-system-2.1.303-full.mjs'
import {
  OFFICIAL_303_HARNESS,
  OFFICIAL_321_ALL_GUIDANCE_CHUNKS,
  OFFICIAL_321_FULL_AGENT_PROMPT,
  OFFICIAL_321_LEGACY_SYSTEM_TEXTS,
} from '../identity/official-profiles.mjs'
import { claudeCodeOnlyFromRouting } from '../identity/claude-code-only.mjs'
import {
  findSecurityMonitorSystemBlock,
  isForeignOfficialSystemBlock,
  textMatchesCloneSignature,
} from '../identity/official-cc-verifier.mjs'

const BILLING_LINE_GLOBAL_RE = /^[ \t]*x-anthropic-billing-header:[^\r\n]*(?:\r?\n|$)/gim
const BILLING_LINE_TEST_RE = /x-anthropic-billing-header:/i
const ENV_HEADING_RE = /^[ \t]*# Environment\b/m

const STANDALONE_OFFICIAL_IDENTITIES = new Set([
  "you are claude code, anthropic's official cli for claude",
  "you are claude code, anthropic's official cli for claude, running within the claude agent sdk",
  "you are a claude agent, built on anthropic's claude agent sdk",
  "you are claude code, built on anthropic's claude agent sdk",
  'you are anthropic claude agent sdk',
  'you are claude agent sdk',
  'you are claude agent sdk running inside claude-desktop',
])

const KNOWN_EXACT_OFFICIAL_SYSTEM_TEXTS = new Set(
  [
    CRS_OFFICIAL_AGENT_PROMPT,
    CRS_OFFICIAL_AGENT_PROMPT_303,
    OFFICIAL_321_FULL_AGENT_PROMPT,
    ...OFFICIAL_321_LEGACY_SYSTEM_TEXTS,
    ...OFFICIAL_321_ALL_GUIDANCE_CHUNKS,
    CRS_AGENT_EXPANSION,
    CRS_OFFICIAL_CONTINUATION,
    OFFICIAL_303_HARNESS,
  ]
    .filter((text) => typeof text === 'string' && text.trim())
    .map((text) => text.trim()),
)
const TOTAL_TOKENS_ONLY_RE = /^<total_tokens>\s*\d+\s+tokens\s+left\s*<\/total_tokens>$/i

const REMINDER_OPEN_TAG = '<system-reminder>'
const REMINDER_CLOSE_TAG = '</system-reminder>'

function isAsciiWhitespace(code) {
  return code === 0x20 || code === 0x09 || code === 0x0a || code === 0x0d
}

function asciiLower(text) {
  return text.replace(/[A-Z]/g, (ch) => String.fromCharCode(ch.charCodeAt(0) + 32))
}

function trimAscii(text) {
  let start = 0
  let end = text.length
  while (start < end && isAsciiWhitespace(text.charCodeAt(start))) start++
  while (end > start && isAsciiWhitespace(text.charCodeAt(end - 1))) end--
  return start === 0 && end === text.length ? text : text.slice(start, end)
}

/**
 * Remove any `x-anthropic-billing-header:` lines from text.
 */
export function stripBillingLinesFromText(text) {
  const raw = String(text ?? '')
  if (!BILLING_LINE_TEST_RE.test(raw)) return raw
  return raw.replace(BILLING_LINE_GLOBAL_RE, '')
}

/**
 * True iff trimmed text is completely covered by one or more consecutive closed
 * `<system-reminder>...</system-reminder>` blocks (tag name matched ASCII
 * case-insensitively) with only ASCII whitespace between them and no bare text.
 */
export function isWrappedSystemReminder(text) {
  const trimmed = trimAscii(String(text ?? ''))
  if (!trimmed) return false
  const lower = asciiLower(trimmed)
  let pos = 0
  let count = 0
  while (pos < lower.length) {
    while (pos < lower.length && isAsciiWhitespace(lower.charCodeAt(pos))) pos++
    if (pos >= lower.length) break
    if (!lower.startsWith(REMINDER_OPEN_TAG, pos)) return false
    const closeIdx = lower.indexOf(REMINDER_CLOSE_TAG, pos + REMINDER_OPEN_TAG.length)
    if (closeIdx < 0) return false
    pos = closeIdx + REMINDER_CLOSE_TAG.length
    count++
  }
  return count > 0
}

/**
 * Idempotently wrap text in `<system-reminder>\n...\n</system-reminder>`.
 * Returns `''` for blank text and returns already-wrapped text unchanged.
 */
export function wrapSystemReminderText(text) {
  const raw = String(text ?? '')
  if (!raw.trim()) return ''
  if (isWrappedSystemReminder(raw)) return raw
  return `${REMINDER_OPEN_TAG}\n${raw}\n${REMINDER_CLOSE_TAG}`
}

function isStandaloneOfficialIdentity(text) {
  const normalized = String(text ?? '')
    .trim()
    .replace(/\.+$/, '')
    .trim()
    .toLowerCase()
  return STANDALONE_OFFICIAL_IDENTITIES.has(normalized)
}

function matchesOfficialCcModelDeltaFingerprint(t) {
  return (
    (t.includes('Do build original games, games in a genre or with similar mechanics') &&
      t.includes("Don't build a recreation of a specific existing game")) ||
    (t.includes('The reasoning effort setting changes how much you think before you act.') &&
      t.includes('It does not change how much of the request you are expected to finish.')) ||
    (t.includes('# Delivering work') && t.includes('Do ordinary work as asked, acting on the actual request')) ||
    (t.includes('# Corrections') && t.includes('Avoid unnecessary or excessive self-correction.')) ||
    (t.includes('# Communicating with the user') && t.includes('Your text output is what the user reads')) ||
    (t.includes('You are operating autonomously.') &&
      t.includes('Before ending your turn, check your last paragraph.')) ||
    t.includes('This iteration of Claude is Claude Fable 5.2') ||
    (t.includes('The training of Fable 5.2 and Mythos 5.2 included measures') &&
      t.includes('accelerator kernel optimization')) ||
    (t.includes('# Finishing work') && t.includes('Ending your turn means your work stops there')) ||
    (t.includes('# Memory, notes and feedback') &&
      t.includes('This adds to the Memory section and takes precedence over it.'))
  )
}

function matchesOfficialCcBoilerplateFingerprint(t, { allowBroadOfficial = false } = {}) {
  // Never treat a block carrying a third-party clone/harness signature as official boilerplate.
  if (textMatchesCloneSignature(t)) return false

  // 1. Dynamic boundary marker & standalone ticking token counter
  if (t === '__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__') return true
  if (TOTAL_TOKENS_ONLY_RE.test(t)) return true

  // 2. Standalone official identity sentences (ignoring trailing `.` & whitespace)
  if (isStandaloneOfficialIdentity(t)) return true

  // 3. Exact known official system / harness / guidance / model-delta texts (2.1.241–2.1.337)
  if (KNOWN_EXACT_OFFICIAL_SYSTEM_TEXTS.has(t)) return true

  // 4. Core harness / full agent prompt structural fingerprints (2.1.x, 2.1.337, and future versions)
  if (
    (t.includes('# Harness') &&
      (t.includes('Tools run behind a user-selected permission mode') ||
        t.includes('Github-flavored markdown in a terminal') ||
        t.includes('Text inside <pasted_content> tags'))) ||
    (t.includes('# Doing tasks') &&
      (t.includes('# Tone and style') || t.includes('# System') || t.includes('# Executing actions with care'))) ||
    (t.includes('# System') &&
      (t.includes('# Doing tasks') ||
        t.includes('Tools are executed in a user-selected permission mode') ||
        t.includes('automatically compress prior messages in your conversation'))) ||
    (t.includes('IMPORTANT: Assist with authorized security testing, defensive security') &&
      (t.includes('# Harness') ||
        t.includes('# System') ||
        t.includes('working with the user toward their goals') ||
        t.includes('software engineering tasks'))) ||
    (t.startsWith('You are an agent working with the user toward their goals') &&
      (t.includes('using your own judgment along the way') ||
        t.includes('# Harness') ||
        t.includes('# System') ||
        t.includes('# Doing tasks') ||
        t.includes('authorized security testing'))) ||
    ((t.startsWith('You are an interactive CLI tool that helps users with software engineering tasks') ||
      t.startsWith('You are an interactive agent that helps users with software engineering tasks')) &&
      (t.includes('Use the instructions below') ||
        t.includes('# System') ||
        t.includes('# Doing tasks') ||
        t.includes('# Tone and style') ||
        t.includes('authorized security testing'))) ||
    (allowBroadOfficial &&
      (t.startsWith('You are an agent working with the user toward their goals') ||
        t.startsWith('You are an interactive agent that helps users') ||
        t.startsWith('You are an interactive CLI tool that helps users with software engineering tasks') ||
        t.startsWith('Help the user complete the current request.')))
  ) {
    return true
  }

  // 5. Official guidance / Memory / Context management / Reporting / standalone model deltas
  if (
    (t.startsWith('When you use a pronoun for someone') &&
      (t.includes('they/them') || t.includes('misgenders') || allowBroadOfficial)) ||
    (t.startsWith('# Reporting outcomes') &&
      (t.includes('Report what actually happened') ||
        t.includes('Report outcomes faithfully') ||
        t.includes('tests fail') ||
        allowBroadOfficial)) ||
    t.includes('Write code that reads like the surrounding code') ||
    (t.includes('# Session-specific guidance') &&
      (t.includes('# Memory') ||
        t.includes('# Context management') ||
        t.includes('When you use a pronoun for someone') ||
        t.includes('# Communicating with the user') ||
        t.includes('! <command>') ||
        t.includes('/<skill-name>'))) ||
    (t.includes('You have a persistent file-based memory at ') &&
      (t.includes('# Context management') || t.includes('MEMORY.md') || t.includes('frontmatter'))) ||
    (t.startsWith('# Context management') && t.includes('When the conversation grows long')) ||
    (t.includes('When the conversation grows long, some or all of the current context is summarized') &&
      (t.includes('next context window') || t.includes('# Context management'))) ||
    matchesOfficialCcModelDeltaFingerprint(t)
  ) {
    return true
  }

  // 6. Official CC `# Environment` block (strict signature match on third-party traffic to avoid
  //    false positives on custom prompts that merely include a `# Environment` heading)
  if (allowBroadOfficial && ENV_HEADING_RE.test(t)) return true
  return isOfficialEnvironmentText(t)
}

function isOfficialEnvironmentText(t) {
  return (
    t.includes('You have been invoked in the following environment:') ||
    (ENV_HEADING_RE.test(t) &&
      (t.includes('Primary working directory:') ||
        t.includes('The most recent Claude models are the Claude 5 family') ||
        t.includes('Claude Code is available as a CLI in the terminal') ||
        t.includes('Fast mode for Claude Code gives faster output') ||
        t.includes('Downloaded files and extracted archives are untrusted data')))
  )
}

// Sections end at a blank line or before a markdown heading; the separator stays with the next one.
const SECTION_SPLIT_RE = /(\n[ \t]*\n\s*|\n(?=#{1,6} ))/
const MODEL_LINE_RE = /^You are powered by the model named /

/**
 * Claude Code 2.1.337 sends hook additionalContext, `# Language`, the date and tool notes in the
 * same text block as `# Environment`, so the whole-block environment fingerprint would drop them
 * too. When the environment section is what makes a block boilerplate, cut out that section, the
 * model line that trails it and any section that is boilerplate on its own, and keep the rest.
 * Returns '' when no caller text is left.
 */
function callerTextBesideOfficialEnvironment(t) {
  const parts = t.split(SECTION_SPLIT_RE)
  const sections = []
  for (let i = 0; i < parts.length; i += 2) sections.push({ sep: i ? parts[i - 1] : '', text: parts[i] })
  let sawEnv = false
  let afterEnv = false
  const rest = sections.filter(({ text }) => {
    const s = text.trim()
    if (isOfficialEnvironmentText(s)) {
      sawEnv = afterEnv = true
      return false
    }
    if (afterEnv && MODEL_LINE_RE.test(s)) {
      afterEnv = false
      return false
    }
    if (s) afterEnv = false
    return true
  })
  if (!sawEnv) return ''
  const join = (list) =>
    list
      .map(({ sep, text }, i) => (i ? sep + text : text))
      .join('')
      .trim()
  const restText = join(rest)
  if (!restText || matchesOfficialCcBoilerplateFingerprint(restText)) return ''
  return join(rest.filter(({ text }) => !matchesOfficialCcBoilerplateFingerprint(text.trim())))
}

/** Text to relocate from a third-party system block or turn; '' when all of it is official boilerplate. */
function thirdPartyRelocatableText(rawText) {
  const stripped = stripBillingLinesFromText(rawText)
  const t = stripped.trim()
  if (!t) return ''
  if (!matchesOfficialCcBoilerplateFingerprint(t)) return stripped !== rawText ? t : rawText
  return callerTextBesideOfficialEnvironment(t)
}

/**
 * Classify whether a system block on official Claude Code traffic is official CC
 * prompt boilerplate (any low/high/future version) that must be dropped before
 * locked official prompt injection, vs. caller-appended/MCP/Cowork/auxiliary
 * task instructions that must be relocated into `<system-reminder>` on the first
 * user turn.
 */
export function isOfficialCcBoilerplateSystemBlock(rawText) {
  const cleaned = stripBillingLinesFromText(rawText)
  const t = cleaned.trim()
  if (!t) return true
  return matchesOfficialCcBoilerplateFingerprint(t, { allowBroadOfficial: true })
}

function isForeignSystemBlock(block, opts = {}) {
  return isForeignOfficialSystemBlock(block, opts)
}

export function hasForeignSystemBlock(system) {
  const isSecurityMonitor = findSecurityMonitorSystemBlock(system) !== null
  return systemBlocks(system).some((block) => isForeignSystemBlock(block, { isSecurityMonitor }))
}

/**
 * Third-party clients are admitted (and relocated) when claude_code_only is off.
 * V10: when `onlyForeign: true` (admitted official/hybrid client with a foreign
 * appended block), relocation MUST stay enabled even when claude_code_only is on.
 */
export function thirdPartyRelocateEnabled(routing = null, { onlyForeign = false } = {}) {
  if (onlyForeign === true) return true
  return !claudeCodeOnlyFromRouting(routing)
}

function systemBlocks(system) {
  if (typeof system === 'string') return [{ type: 'text', text: system }]
  if (Array.isArray(system)) return system.map((b) => (typeof b === 'string' ? { type: 'text', text: b } : b))
  if (system && typeof system === 'object') return [system]
  return []
}

function sanitizeMovedCacheControl(cacheControl) {
  if (!cacheControl || typeof cacheControl !== 'object') return null
  if (cacheControl.scope !== 'global') return cacheControl
  const { scope: _dropped, ...rest } = cacheControl
  return Object.keys(rest).length > 0 ? rest : null
}

function isThinkingBlock(block) {
  return block?.type === 'thinking' || block?.type === 'redacted_thinking'
}

/**
 * Carry a dropped block's `cache_control` backward onto the nearest preceding
 * cacheable (non-thinking) block in `messages[0..upToCount)`. Preserves any
 * existing breakpoint already sitting on that block without duplicating it.
 *
 * @param {object[]} messages mutable array of messages
 * @param {number} upToCount exclusive upper index bound
 * @param {object | null | undefined} cacheControl raw or sanitized cache_control
 * @returns {boolean} true when attached or already anchored on the predecessor
 */
export function attachCarriedCacheControl(messages, upToCount, cacheControl) {
  const cc = sanitizeMovedCacheControl(cacheControl)
  if (!cc || cc.type !== 'ephemeral' || !Array.isArray(messages)) return false
  const limit = Math.min(Math.max(0, Number(upToCount) || 0), messages.length)
  for (let i = limit - 1; i >= 0; i--) {
    const msg = messages[i]
    if (!msg || typeof msg !== 'object') continue
    if (typeof msg.content === 'string') {
      if (!msg.content.trim()) continue
      messages[i] = {
        ...msg,
        content: [{ type: 'text', text: msg.content, cache_control: { ...cc } }],
      }
      return true
    }
    if (!Array.isArray(msg.content) || msg.content.length === 0) continue
    for (let j = msg.content.length - 1; j >= 0; j--) {
      const block = msg.content[j]
      if (typeof block === 'string') {
        if (!block.trim()) continue
        const nextContent = msg.content.slice()
        nextContent[j] = { type: 'text', text: block, cache_control: { ...cc } }
        messages[i] = { ...msg, content: nextContent }
        return true
      }
      if (!block || typeof block !== 'object' || isThinkingBlock(block)) continue
      if (block.cache_control != null) return true
      const nextContent = msg.content.slice()
      nextContent[j] = { ...block, cache_control: { ...cc } }
      messages[i] = { ...msg, content: nextContent }
      return true
    }
  }
  return false
}

function makeMovedTextBlock(text, cacheControl) {
  const wrapped = wrapSystemReminderText(text)
  if (!wrapped) return null
  const cc = sanitizeMovedCacheControl(cacheControl)
  return cc == null ? { type: 'text', text: wrapped } : { type: 'text', text: wrapped, cache_control: cc }
}

/**
 * Partition `system` blocks into `{ move, keep }`.
 *
 * - `onlyForeign: false` (third-party greedy mode): drop only known-official
 *   boilerplate/billing; move everything else wrapped in `<system-reminder>`.
 * - `onlyForeign: true` (legacy non-fixed-official official traffic): move only
 *   positively foreign blocks wrapped in `<system-reminder>` and retain the
 *   remaining non-foreign blocks in `keep` (never clobbering them to a single
 *   CLI identity line).
 */
function partitionSystem(system, { onlyForeign = false } = {}) {
  const isSecurityMonitor = findSecurityMonitorSystemBlock(system) !== null
  const move = []
  const keep = []
  for (const block of systemBlocks(system)) {
    if (!block || block.type !== 'text' || typeof block.text !== 'string') {
      if (onlyForeign && block != null) keep.push(block)
      continue
    }
    let effectiveText
    if (onlyForeign) {
      if (!isForeignSystemBlock(block, { isSecurityMonitor })) {
        keep.push(block)
        continue
      }
      const stripped = stripBillingLinesFromText(block.text)
      effectiveText = stripped !== block.text ? stripped.trim() : block.text
    } else {
      effectiveText = thirdPartyRelocatableText(block.text)
      if (!effectiveText) continue
    }
    const movedBlock = makeMovedTextBlock(effectiveText, block.cache_control)
    if (movedBlock) move.push(movedBlock)
  }
  return { move, keep }
}

function isSystemMessageRole(role) {
  const r = String(role || '')
    .trim()
    .toLowerCase()
  return r === 'system' || r === 'developer'
}

/**
 * V9: Extract text blocks from third-party `messages[].role === 'system' | 'developer'`
 * turns so they relocate into user turns wrapped in `<system-reminder>` instead of
 * leaking on CRAG V4 or lifting back into top-level `system[]` on cli-hop/HTTP.
 * Directive-only / non-text turns (`tool_addition`, `tool_removal`, `output_config`,
 * `clear_at`, `cache_control`) stay in place on a `role: "system"` message.
 */
export function extractThirdPartySystemMessages(messages, { wrapReminder = true, dropBoilerplate = false } = {}) {
  const moved = []
  // movedAt[i] = how many kept messages precede the system turn that block moved[i] came from.
  const movedAt = []
  // Breakpoints dropped when a boilerplate/blank system block is stripped; carried backward
  // onto the nearest preceding cacheable block so rolling prefix caching never breaks (#4195).
  const droppedBreakpoints = []
  const kept = []
  let changed = false
  const recordDroppedBreakpoint = (cacheControl) => {
    const cc = sanitizeMovedCacheControl(cacheControl)
    if (cc && cc.type === 'ephemeral') {
      droppedBreakpoints.push({ at: kept.length, cacheControl: cc })
    }
  }
  const pushMovedText = (rawText, cacheControl = null) => {
    const stripped = stripBillingLinesFromText(rawText)
    const effective = dropBoilerplate
      ? thirdPartyRelocatableText(rawText)
      : stripped !== rawText
        ? stripped.trim()
        : rawText
    if (!effective.trim()) {
      recordDroppedBreakpoint(cacheControl)
      return false
    }
    const text = wrapReminder ? wrapSystemReminderText(effective) : effective
    if (!text) {
      recordDroppedBreakpoint(cacheControl)
      return false
    }
    const cc = sanitizeMovedCacheControl(cacheControl)
    moved.push(cc == null ? { type: 'text', text } : { type: 'text', text, cache_control: cc })
    movedAt.push(kept.length)
    return true
  }
  for (const msg of messages) {
    if (!msg || !isSystemMessageRole(msg.role)) {
      kept.push(msg)
      continue
    }
    const hasStructuralControl = msg.output_config != null || msg.clear_at != null
    const roleChanged = msg.role !== 'system'
    const stripEmptyTurnCacheControl = (source) => {
      if (source.cache_control == null) return source
      recordDroppedBreakpoint(source.cache_control)
      const { cache_control: _dropped, ...rest } = source
      return rest
    }
    if (typeof msg.content === 'string') {
      if (msg.content.trim()) {
        pushMovedText(msg.content)
        changed = true
        if (hasStructuralControl) {
          const base = stripEmptyTurnCacheControl(msg)
          kept.push({ ...base, role: 'system', content: [] })
        } else if (msg.cache_control != null) {
          recordDroppedBreakpoint(msg.cache_control)
        }
      } else if (hasStructuralControl) {
        const base = stripEmptyTurnCacheControl(msg)
        if (roleChanged || base !== msg) changed = true
        kept.push(roleChanged || base !== msg ? { ...base, role: 'system', content: [] } : msg)
      } else {
        if (msg.cache_control != null) recordDroppedBreakpoint(msg.cache_control)
        changed = true
      }
      continue
    }
    if (Array.isArray(msg.content)) {
      const remaining = []
      let extractedAny = false
      let droppedBlank = false
      for (const block of msg.content) {
        if (typeof block === 'string') {
          if (block.trim()) {
            pushMovedText(block)
            extractedAny = true
          } else {
            droppedBlank = true
          }
        } else if (block && block.type === 'text' && typeof block.text === 'string') {
          if (block.text.trim()) {
            pushMovedText(block.text, block.cache_control ?? null)
            extractedAny = true
          } else {
            recordDroppedBreakpoint(block.cache_control ?? null)
            droppedBlank = true
          }
        } else if (block != null) {
          remaining.push(block)
        }
      }
      if (extractedAny || droppedBlank || roleChanged) changed = true
      if (remaining.length > 0) {
        kept.push(extractedAny || droppedBlank || roleChanged ? { ...msg, role: 'system', content: remaining } : msg)
      } else if (hasStructuralControl) {
        const base = stripEmptyTurnCacheControl(msg)
        if (base !== msg) changed = true
        kept.push(
          extractedAny || droppedBlank || roleChanged || base !== msg ? { ...base, role: 'system', content: [] } : msg,
        )
      } else {
        if (msg.cache_control != null) recordDroppedBreakpoint(msg.cache_control)
        changed = true
      }
      continue
    }
    if (hasStructuralControl) {
      const base = stripEmptyTurnCacheControl(msg)
      if (roleChanged || base !== msg) changed = true
      kept.push(roleChanged || base !== msg ? { ...base, role: 'system' } : msg)
    } else {
      if (msg.cache_control != null) recordDroppedBreakpoint(msg.cache_control)
      changed = true
    }
  }
  return { moved, movedAt, droppedBreakpoints, messages: kept, changed }
}

/**
 * Put text lifted out of mid-conversation `role: "system"` turns back where it came from:
 * at the end of the user turn that precedes it. Folding every such turn into the first user
 * turn rewrote `messages[0]` whenever the client added another reminder, which invalidated the
 * whole cached conversation each time. Here a later reminder only touches a later turn, so the
 * prefix keeps growing. The placement is a pure function of the history, so it is identical on
 * every request that carries the same earlier turns (a trailing reminder stays put once it
 * becomes history). Text that has no user turn before it leads the first user turn instead.
 *
 * @param {object[]} messages kept messages (system text already extracted)
 * @param {object[]} blocks moved text blocks
 * @param {number[]} origins origins[i] = number of kept messages preceding blocks[i]'s system turn
 * @returns {{ messages: object[], lead: object[] }} `lead` goes in front of the first user turn
 */
export function placeSystemTextInHistory(messages, blocks, origins, droppedBreakpoints = []) {
  const out = messages.slice()
  const lead = []
  const tails = new Map()
  for (let i = 0; i < blocks.length; i++) {
    let at = -1
    for (let j = Math.min(origins[i], out.length) - 1; j >= 0; j--) {
      if (out[j]?.role === 'user') {
        at = j
        break
      }
    }
    if (at < 0) {
      lead.push(blocks[i])
      continue
    }
    if (!tails.has(at)) tails.set(at, [])
    tails.get(at).push(blocks[i])
  }
  for (const [at, extra] of tails) {
    const user = out[at]
    const content =
      typeof user.content === 'string'
        ? [{ type: 'text', text: user.content }, ...extra]
        : Array.isArray(user.content)
          ? [...user.content, ...extra]
          : extra
    out[at] = { ...user, content }
  }
  if (Array.isArray(droppedBreakpoints) && droppedBreakpoints.length > 0) {
    for (const entry of droppedBreakpoints) {
      if (!entry || entry.cacheControl == null) continue
      attachCarriedCacheControl(out, entry.at, entry.cacheControl)
    }
  }
  return { messages: out, lead }
}

function firstUserIndex(messages) {
  return messages.findIndex((m) => m?.role === 'user')
}

function prependLeadingBlocks(messages, leading) {
  if (!leading.length) return messages
  const next = messages.slice()
  const at = firstUserIndex(next)
  const first = at >= 0 ? next[at] : null
  if (first) {
    const content =
      typeof first.content === 'string'
        ? [...leading, { type: 'text', text: first.content }]
        : Array.isArray(first.content)
          ? [...leading, ...first.content]
          : leading
    next[at] = { ...first, content }
  } else {
    // No user turn to attach to; an alternation-safe one goes first.
    next.unshift({ role: 'user', content: leading })
  }
  return next
}

/**
 * Fixed-official (`official` / `official_full`) SSOT system deduplication & relocation:
 * - Always strips inbound `x-anthropic-billing-header:` lines.
 * - For `officialTraffic: true`: drops all official CC boilerplate blocks (any version),
 *   relocates remaining foreign/appended/MCP/Cowork/auxiliary task blocks into
 *   `messages[firstUser]` wrapped idempotently in `<system-reminder>` (preserving
 *   `cache_control`), and deletes `body.system`.
 * - For `officialTraffic: false`: drops only pure billing / standalone official identity /
 *   boundary / exact known-official blocks, relocates all other `system` blocks and
 *   `messages[].role='system'|'developer'` text into user turns wrapped idempotently in
 *   `<system-reminder>` (preserving `cache_control`), and deletes `body.system`.
 */
export function dedupAndRelocateSystemForFixedOfficial(body, { officialTraffic = false } = {}) {
  const none = { body, moved: false, changed: false, blocks: 0, chars: 0 }
  if (!body || typeof body !== 'object' || !Array.isArray(body.messages) || !body.messages.length) return none

  const movedFromSystem = []
  for (const block of systemBlocks(body.system)) {
    if (!block || block.type !== 'text' || typeof block.text !== 'string') continue
    const stripped = stripBillingLinesFromText(block.text)
    if (!stripped.trim()) continue
    let effectiveText = stripped !== block.text ? stripped.trim() : block.text
    if (officialTraffic) {
      if (isOfficialCcBoilerplateSystemBlock(stripped)) continue
    } else {
      effectiveText = thirdPartyRelocatableText(block.text)
      if (!effectiveText) continue
    }
    // Scheme A (#4195): in fixed-official mode, gateway/CRAG owns the `system[]`
    // cache prefix and `resolveCacheTtl` has already captured the caller's TTL
    // intent. Never migrate a `system[]` breakpoint into `messages[0]`, where it
    // becomes a static head marker that consumes message budget, can invert TTLs,
    // and blinds downstream rolling tail-breakpoint guards.
    const movedBlock = makeMovedTextBlock(effectiveText, null)
    if (movedBlock) movedFromSystem.push(movedBlock)
  }

  const fromMessages = officialTraffic
    ? { moved: [], movedAt: [], droppedBreakpoints: [], messages: body.messages.slice(), changed: false }
    : extractThirdPartySystemMessages(body.messages, { wrapReminder: true, dropBoilerplate: true })

  const hadSystem = Object.hasOwn(body, 'system') && body.system !== undefined
  const moved = [...movedFromSystem, ...fromMessages.moved]
  if (!moved.length && !hadSystem && !fromMessages.changed) return none

  const placed = officialTraffic
    ? { messages: fromMessages.messages, lead: [] }
    : placeSystemTextInHistory(
        fromMessages.messages,
        fromMessages.moved,
        fromMessages.movedAt,
        fromMessages.droppedBreakpoints,
      )
  const leading = [...movedFromSystem, ...placed.lead]
  const messages = prependLeadingBlocks(placed.messages, leading)

  const nextBody = {
    ...body,
    messages,
  }
  delete nextBody.system

  return {
    body: nextBody,
    moved: moved.length > 0,
    changed: true,
    blocks: moved.length,
    chars: moved.reduce((n, b) => n + b.text.length, 0),
  }
}

/**
 * @param {object} body caller body
 * @param {{ onlyForeign?: boolean, officialTraffic?: boolean, fixedOfficial?: boolean }} [opts]
 * @returns {{ body: object, moved: boolean, changed?: boolean, blocks: number, chars: number }}
 */
export function relocateThirdPartySystem(
  body,
  { onlyForeign = false, officialTraffic = false, fixedOfficial = false } = {},
) {
  if (fixedOfficial) {
    return dedupAndRelocateSystemForFixedOfficial(body, { officialTraffic })
  }
  const none = { body, moved: false, blocks: 0, chars: 0 }
  if (!body || typeof body !== 'object' || !Array.isArray(body.messages) || !body.messages.length) return none
  const { move: movedFromSystem, keep: keptSystem } = partitionSystem(body.system, { onlyForeign })
  const fromMessages = onlyForeign
    ? { moved: [], movedAt: [], droppedBreakpoints: [], messages: body.messages.slice(), changed: false }
    : extractThirdPartySystemMessages(body.messages, { wrapReminder: true })
  const moved = [...movedFromSystem, ...fromMessages.moved]
  if (!moved.length && !fromMessages.droppedBreakpoints.length) return none
  const placed = onlyForeign
    ? { messages: fromMessages.messages, lead: [] }
    : placeSystemTextInHistory(
        fromMessages.messages,
        fromMessages.moved,
        fromMessages.movedAt,
        fromMessages.droppedBreakpoints,
      )
  // Caller `system` text and system turns with no earlier user turn lead the first user turn.
  const leading = [...movedFromSystem, ...placed.lead]
  const messages = prependLeadingBlocks(placed.messages, leading)
  const nextBody = {
    ...body,
    messages,
  }
  if (movedFromSystem.length > 0) {
    if (onlyForeign) {
      if (keptSystem.length > 0) nextBody.system = keptSystem
      else nextBody.system = [{ type: 'text', text: CLI_IDENTITY }]
    } else {
      nextBody.system = [{ type: 'text', text: CLI_IDENTITY }]
    }
  }
  return {
    body: nextBody,
    moved: true,
    blocks: moved.length,
    chars: moved.reduce((n, b) => n + b.text.length, 0),
  }
}
