/**
 * Stateless session-switch payload purifier.
 *
 * Strips cross-slot stateful handles (`thread`, `diagnostics`, `tool_use.extension`,
 * `_kinAccountId`), scrubs leaked `# userEmail` reminders and internal worker paths,
 * and delegates bijective structural tool-ID permutation to `tool-id-mapping.mjs`.
 */
import { isToolUseBlock, mapToolUseIdForAccount, rewriteSafeguardToolIds } from './tool-id-mapping.mjs'

const INTERNAL_SHM_PATH_RE = /\/(?:[^\s"'`<>]+\/)?shm-(?:w|egress)-?\d+-[0-9a-f]{6,32}(?:\/[^\s"'`<>]*)?/g
const INTERNAL_CRAG_SESSION_PATH_RE = /\/[^\s"'`<>]*\.crag-sessions\/sessions\/[^\s"'`<>]+/g
const USER_EMAIL_SECTION_RE =
  /(?:^|\n)# userEmail\r?\n[^\r\n]*(?:\r?\n(?![ \t]*#\s|[ \t]*<\/system-reminder>)[^\r\n]*)*/g
const EMPTY_CONTEXT_REMINDER_RE =
  /^<system-reminder>\s*(?:As you answer the user's questions, you can use the following context:\s*)?<\/system-reminder>$/i

export function scrubInternalLeaks(text, { scrubUserEmail = false, scrubInternalPaths = false } = {}) {
  if (typeof text !== 'string' || !text) return text
  let next = text
  if (scrubUserEmail && next.includes('# userEmail') && next.includes('<system-reminder>')) {
    next = next.replace(/<system-reminder>[\s\S]*?<\/system-reminder>/g, (reminder) => {
      if (!reminder.includes('# userEmail')) return reminder
      const stripped = reminder.replace(USER_EMAIL_SECTION_RE, '').replace(/\n{3,}/g, '\n\n')
      if (EMPTY_CONTEXT_REMINDER_RE.test(stripped.trim())) return ''
      return stripped
    })
    next = next.replace(/^\n+|\n+$/g, (m, offset) => (offset === 0 && !text.startsWith('\n') ? '' : m))
  }
  if (scrubInternalPaths && (next.includes('/shm-') || next.includes('.crag-sessions/'))) {
    next = next.replace(INTERNAL_SHM_PATH_RE, '/tmp').replace(INTERNAL_CRAG_SESSION_PATH_RE, '/tmp/workspace')
  }
  return next
}

function purifySystemField(system, textOpts) {
  if (system == null) return system
  if (typeof system === 'string') {
    return scrubInternalLeaks(system, textOpts)
  }
  if (!Array.isArray(system)) return system
  let changed = false
  const out = []
  for (const block of system) {
    if (typeof block === 'string') {
      const next = scrubInternalLeaks(block, textOpts)
      if (next !== block) changed = true
      if (next.trim() || !block.trim()) out.push(next)
      else changed = true
      continue
    }
    if (block && typeof block === 'object' && typeof block.text === 'string') {
      const next = scrubInternalLeaks(block.text, textOpts)
      if (next !== block.text) {
        changed = true
        if (!next.trim() && block.text.trim()) continue
        out.push({ ...block, text: next })
        continue
      }
    }
    out.push(block)
  }
  return changed ? out : system
}

function purifyMessageBlocks(blocks, { activeSeed, shouldScrubLeaks, targetAccountId, textOpts }) {
  if (!Array.isArray(blocks)) return { value: blocks, changed: false }
  let changed = false
  const out = []
  for (const block of blocks) {
    if (!block || typeof block !== 'object') {
      out.push(block)
      continue
    }
    let nextBlock = block
    const cloneBlock = () => {
      if (nextBlock === block) {
        nextBlock = { ...block }
        changed = true
      }
      return nextBlock
    }

    const blockOwner = block._kinAccountId ? String(block._kinAccountId) : ''
    if ('_kinAccountId' in block) {
      delete cloneBlock()._kinAccountId
    }
    if (
      'extension' in block &&
      (shouldScrubLeaks || (blockOwner && targetAccountId && blockOwner !== targetAccountId))
    ) {
      delete cloneBlock().extension
    }

    const isThinking = nextBlock.type === 'thinking' || nextBlock.type === 'redacted_thinking'
    if (activeSeed && !isThinking) {
      if (isToolUseBlock(nextBlock) && typeof nextBlock.id === 'string') {
        const mapped = mapToolUseIdForAccount(activeSeed, nextBlock.id)
        if (mapped !== nextBlock.id) cloneBlock().id = mapped
      }
      if (typeof nextBlock.tool_use_id === 'string') {
        const mapped = mapToolUseIdForAccount(activeSeed, nextBlock.tool_use_id)
        if (mapped !== nextBlock.tool_use_id) cloneBlock().tool_use_id = mapped
      }
      if (typeof nextBlock.parent_tool_use_id === 'string') {
        const mapped = mapToolUseIdForAccount(activeSeed, nextBlock.parent_tool_use_id)
        if (mapped !== nextBlock.parent_tool_use_id) cloneBlock().parent_tool_use_id = mapped
      }
    }

    if (Array.isArray(nextBlock.content)) {
      const nested = purifyMessageBlocks(nextBlock.content, {
        activeSeed,
        shouldScrubLeaks,
        targetAccountId,
        textOpts,
      })
      if (nested.changed) cloneBlock().content = nested.value
    }

    if (nextBlock.type === 'text' && typeof nextBlock.text === 'string') {
      const nextText = scrubInternalLeaks(nextBlock.text, textOpts)
      if (nextText !== nextBlock.text) {
        if (!nextText.trim() && nextBlock.text.trim() && nextBlock.text.includes('<system-reminder>')) {
          changed = true
          continue
        }
        cloneBlock().text = nextText
      }
    }

    out.push(nextBlock)
  }
  return { value: changed ? out : blocks, changed }
}

/**
 * Purify a session request body before entering a target slot.
 * Pure & stateless: returns shallow copy-on-write result without mutating input.
 */
export function purifySessionPayloadForSlot(
  body,
  {
    toolIdSeed = null,
    toolKey = null,
    purifyTools = false,
    slotSwitched = false,
    sessionPurified = false,
    targetAccountId = '',
  } = {},
) {
  if (!body || typeof body !== 'object') return body
  const activeSeed = purifyTools ? toolIdSeed || toolKey || null : null
  const acct = String(targetAccountId || '').trim()
  const shouldScrubLeaks = slotSwitched === true || sessionPurified === true || Boolean(activeSeed)
  const textOpts = {
    scrubUserEmail: shouldScrubLeaks,
    scrubInternalPaths: shouldScrubLeaks,
  }

  let bodyChanged = false
  let nextBody = body
  const ensureBodyCopy = () => {
    if (!bodyChanged) {
      nextBody = { ...body }
      bodyChanged = true
    }
    return nextBody
  }

  if (slotSwitched) {
    if ('thread' in body && body.thread != null) {
      delete ensureBodyCopy().thread
    }
    if ('diagnostics' in body && body.diagnostics != null) {
      delete ensureBodyCopy().diagnostics
    }
  }

  if (textOpts.scrubUserEmail || textOpts.scrubInternalPaths) {
    const nextSystem = purifySystemField(body.system, textOpts)
    if (nextSystem !== body.system) {
      ensureBodyCopy().system = nextSystem
    }
  }

  if (Array.isArray(body.messages) && body.messages.length > 0) {
    let messagesChanged = false
    const nextMessages = body.messages.map((msg) => {
      if (!msg || typeof msg !== 'object') return msg
      let nextMsg = msg
      let msgChanged = false
      const ensureMsg = () => {
        if (!msgChanged) {
          nextMsg = { ...msg }
          msgChanged = true
        }
        return nextMsg
      }

      if (activeSeed && typeof msg.parent_tool_use_id === 'string') {
        const mapped = mapToolUseIdForAccount(activeSeed, msg.parent_tool_use_id)
        if (mapped !== msg.parent_tool_use_id) ensureMsg().parent_tool_use_id = mapped
      }

      if (typeof msg.content === 'string') {
        const nextStr = scrubInternalLeaks(msg.content, textOpts)
        if (nextStr !== msg.content) ensureMsg().content = nextStr
      } else if (Array.isArray(msg.content)) {
        const blocksRes = purifyMessageBlocks(msg.content, {
          activeSeed,
          shouldScrubLeaks,
          targetAccountId: acct,
          textOpts,
        })
        if (blocksRes.changed) ensureMsg().content = blocksRes.value
      }

      if (msgChanged) messagesChanged = true
      return nextMsg
    })

    if (messagesChanged) {
      ensureBodyCopy().messages = nextMessages
    }
  }

  if (activeSeed) {
    const sgUpdated = rewriteSafeguardToolIds(nextBody, activeSeed, 'encrypt', { mutate: false })
    if (sgUpdated !== nextBody) {
      nextBody = sgUpdated
    }
  }

  return nextBody
}

export function normalizePurifySessionKey(rawKey) {
  let k = String(rawKey || '').trim()
  if (!k) return ''
  k = k.replace(/^(?:anthropic:|openai:|google:|claude:)+/i, '')
  if (k.startsWith('sess:')) k = k.slice(5)
  else if (k.includes(':sess:')) k = k.slice(k.indexOf(':sess:') + 6)
  return k.trim()
}
