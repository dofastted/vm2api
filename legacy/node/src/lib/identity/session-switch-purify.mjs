/**
 * Stateless session-switch payload purifier.
 *
 * Strips cross-slot stateful handles (`thread`, `diagnostics`, `tool_use.extension`,
 * `_kinAccountId`), scrubs leaked `# userEmail` reminders and internal worker paths,
 * and delegates bijective structural tool-ID permutation to `tool-id-mapping.mjs`.
 */
import {
  isPermutableToolId,
  isToolUseBlock,
  mapToolUseIdForAccount,
  rewriteSafeguardToolIds,
  unmapToolUseIdFromAccount,
} from './tool-id-mapping.mjs'

const INTERNAL_SHM_PATH_RE = /\/(?:[^\s"'`<>]+\/)?shm-(?:w|egress)-?\d+-[0-9a-f]{6,32}(?:\/[^\s"'`<>]*)?/g
const INTERNAL_CRAG_SESSION_PATH_RE = /\/[^\s"'`<>]*\.crag-sessions\/sessions\/[^\s"'`<>]+/g
const USER_EMAIL_SECTION_RE =
  /(?:^|\n)# userEmail\r?\n[^\r\n]*(?:\r?\n(?![ \t]*#\s|[ \t]*<\/system-reminder>)[^\r\n]*)*/g
const EMPTY_CONTEXT_REMINDER_RE =
  /^<system-reminder>\s*(?:As you answer the user's questions, you can use the following context:\s*)?<\/system-reminder>$/i
const EMPTY_PLAIN_CONTEXT_RE = /^(?:As you answer the user's questions, you can use the following context:\s*)?$/i

function isSystemContextRole(role) {
  const r = String(role || '')
    .trim()
    .toLowerCase()
  return r === 'system' || r === 'developer'
}

export function scrubInternalLeaks(
  text,
  { scrubUserEmail = false, scrubInternalPaths = false, isSystemContext = false } = {},
) {
  if (typeof text !== 'string' || !text) return text
  let next = text
  if (scrubUserEmail && next.includes('# userEmail')) {
    if (next.includes('<system-reminder>')) {
      next = next.replace(/<system-reminder>[\s\S]*?<\/system-reminder>/g, (reminder) => {
        if (!reminder.includes('# userEmail')) return reminder
        const stripped = reminder.replace(USER_EMAIL_SECTION_RE, '').replace(/\n{3,}/g, '\n\n')
        if (EMPTY_CONTEXT_REMINDER_RE.test(stripped.trim())) return ''
        return stripped
      })
      next = next.replace(/^\n+|\n+$/g, (m, offset) => (offset === 0 && !text.startsWith('\n') ? '' : m))
    }
    if (isSystemContext && next.includes('# userEmail')) {
      next = next.replace(USER_EMAIL_SECTION_RE, '').replace(/\n{3,}/g, '\n\n')
      if (!text.startsWith('\n')) next = next.replace(/^\n+/, '')
      if (!text.endsWith('\n')) next = next.replace(/\n+$/, '')
      if (EMPTY_PLAIN_CONTEXT_RE.test(next.trim())) next = ''
    }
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
        if (
          !nextText.trim() &&
          nextBlock.text.trim() &&
          (textOpts.isSystemContext || nextBlock.text.includes('<system-reminder>'))
        ) {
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
    const nextSystem = purifySystemField(body.system, { ...textOpts, isSystemContext: true })
    if (nextSystem !== body.system) {
      ensureBodyCopy().system = nextSystem
    }
  }

  if (Array.isArray(body.messages) && body.messages.length > 0) {
    let messagesChanged = false
    const nextMessages = []
    for (const msg of body.messages) {
      if (!msg || typeof msg !== 'object') {
        nextMessages.push(msg)
        continue
      }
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

      const isSystemMsg = isSystemContextRole(msg.role)
      const msgTextOpts = isSystemMsg ? { ...textOpts, isSystemContext: true } : textOpts
      const hasTurnControl = msg.output_config != null || msg.clear_at != null || msg.cache_control != null
      let dropEmptiedSystemMsg = false

      if (typeof msg.content === 'string') {
        const nextStr = scrubInternalLeaks(msg.content, msgTextOpts)
        if (nextStr !== msg.content) {
          if (isSystemMsg && !hasTurnControl && msg.content.trim() && !nextStr.trim()) {
            dropEmptiedSystemMsg = true
          } else {
            ensureMsg().content = nextStr
          }
        }
      } else if (Array.isArray(msg.content)) {
        const blocksRes = purifyMessageBlocks(msg.content, {
          activeSeed,
          shouldScrubLeaks,
          targetAccountId: acct,
          textOpts: msgTextOpts,
        })
        if (blocksRes.changed) {
          if (isSystemMsg && !hasTurnControl && msg.content.length > 0 && blocksRes.value.length === 0) {
            dropEmptiedSystemMsg = true
          } else {
            ensureMsg().content = blocksRes.value
          }
        }
      }

      if (dropEmptiedSystemMsg) {
        messagesChanged = true
        continue
      }
      if (msgChanged) messagesChanged = true
      nextMessages.push(nextMsg)
    }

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

const SESSION_HANDLE_BODY_KEYS = Object.freeze([
  'conversation_id',
  'conversationId',
  'session_id',
  'thread_id',
  'prompt_cache_key',
  'thread',
  'diagnostics',
])

const INBOUND_FEATURE_BODY_KEYS = Object.freeze([
  'user',
  'safety_identifier',
  'prompt_cache_key',
  'prompt_cache_retention',
  'conversation_id',
  'conversationId',
  'session_id',
  'sessionId',
  'thread_id',
  'threadId',
  'client_request_id',
  'request_id',
  'cachedContent',
  'cached_content',
  'labels',
  'client_metadata',
  'thread',
  'diagnostics',
])

const INBOUND_FEATURE_METADATA_KEYS = Object.freeze([
  'user_id',
  'session_id',
  'conversation_id',
  'thread_id',
  'request_id',
  'client_request_id',
  'machine_id',
  'device_id',
  'account_id',
  'trace_id',
  'parent_session_id',
])

const RESP_CALL_OR_OUTPUT_TYPE_RE = /(?:_call|_call_output|_output)$/

function mapExplicitToolId(seed, rawId) {
  if (!seed || typeof rawId !== 'string') return rawId
  const trimmed = rawId.trim()
  if (!trimmed) return rawId
  return mapToolUseIdForAccount(seed, trimmed)
}

function unmapExplicitToolId(seed, rawId) {
  if (!seed || typeof rawId !== 'string') return rawId
  const trimmed = rawId.trim()
  if (!trimmed) return rawId
  return unmapToolUseIdFromAccount(seed, trimmed)
}

function isForeignExplicitId(rawId, acct, ownerTracker) {
  if (typeof rawId !== 'string') return false
  const trimmed = rawId.trim()
  if (!trimmed) return false
  const owner = ownerTracker.ownerOf(trimmed)
  return Boolean(owner && owner !== acct)
}

/**
 * Inspect a Gemini / Anthropic / OpenAI Chat / OpenAI Responses request body for any
 * explicit tool-call / tool-result ID previously minted by a different account.
 */
export function hasForeignMultiProtocolToolIds(body, targetAccountId, ownerTracker) {
  const acct = String(targetAccountId || '').trim()
  if (!acct || !ownerTracker || typeof ownerTracker.ownerOf !== 'function' || !body || typeof body !== 'object') {
    return false
  }
  if (typeof ownerTracker.size === 'function' && ownerTracker.size() === 0) return false

  if (Array.isArray(body.contents)) {
    for (const turn of body.contents) {
      if (!turn || typeof turn !== 'object' || !Array.isArray(turn.parts)) continue
      for (const part of turn.parts) {
        if (!part || typeof part !== 'object') continue
        const fc = part.functionCall || part.function_call
        if (fc && typeof fc === 'object' && isForeignExplicitId(fc.id, acct, ownerTracker)) return true
        const fr = part.functionResponse || part.function_response
        if (fr && typeof fr === 'object' && isForeignExplicitId(fr.id, acct, ownerTracker)) return true
      }
    }
  }

  if (Array.isArray(body.messages)) {
    for (const msg of body.messages) {
      if (!msg || typeof msg !== 'object') continue
      if (isForeignExplicitId(msg.tool_call_id, acct, ownerTracker)) return true
      if (Array.isArray(msg.tool_calls)) {
        for (const tc of msg.tool_calls) {
          if (tc && typeof tc === 'object' && isForeignExplicitId(tc.id, acct, ownerTracker)) return true
        }
      }
      if (Array.isArray(msg.content)) {
        for (const blk of msg.content) {
          if (!blk || typeof blk !== 'object') continue
          if (isToolUseBlock(blk) && isForeignExplicitId(blk.id, acct, ownerTracker)) return true
          if (isForeignExplicitId(blk.tool_use_id, acct, ownerTracker)) return true
        }
      }
    }
  }

  if (Array.isArray(body.input)) {
    for (const item of body.input) {
      if (!item || typeof item !== 'object') continue
      if (isForeignExplicitId(item.call_id, acct, ownerTracker)) return true
      if (
        typeof item.type === 'string' &&
        RESP_CALL_OR_OUTPUT_TYPE_RE.test(item.type) &&
        isForeignExplicitId(item.id, acct, ownerTracker)
      ) {
        return true
      }
    }
  }

  return false
}

/**
 * Stateless, copy-on-write multi-protocol session-switch payload purifier (SSOT for Gemini & Codex).
 *
 * - Never fabricates IDs for ID-less Gemini `functionCall`/`functionResponse` parts.
 * - Maps only existing explicit permutable tool IDs under `toolIdSeed` via `tool-id-mapping.mjs`.
 * - Strips cross-account thinking signatures (`thoughtSignature`, `thinking`/`redacted_thinking`,
 *   `reasoning.encrypted_content`, `reasoning_details`) and stale session handles.
 */
export function purifyMultiProtocolPayloadForAccount(
  protocol,
  body,
  {
    toolIdSeed = null,
    stripThoughtSignatures = true,
    stripPreviousResponseId = false,
    stripSessionHandles = true,
    targetAccountId = '',
  } = {},
) {
  if (!body || typeof body !== 'object' || Array.isArray(body)) return body
  const proto = String(protocol || '')
    .trim()
    .toLowerCase()

  let bodyChanged = false
  let nextBody = body
  const ensureBody = () => {
    if (!bodyChanged) {
      nextBody = { ...body }
      bodyChanged = true
    }
    return nextBody
  }

  if (stripSessionHandles) {
    for (const key of SESSION_HANDLE_BODY_KEYS) {
      if (key in nextBody && nextBody[key] !== undefined) {
        delete ensureBody()[key]
      }
    }
  }
  if (stripPreviousResponseId && 'previous_response_id' in nextBody && nextBody.previous_response_id !== undefined) {
    delete ensureBody().previous_response_id
  }

  if (proto === 'anthropic') {
    const purified = purifySessionPayloadForSlot(nextBody, {
      toolIdSeed,
      purifyTools: Boolean(toolIdSeed),
      slotSwitched: true,
      sessionPurified: true,
      targetAccountId,
    })
    if (purified !== nextBody) {
      nextBody = purified
      bodyChanged = true
    }
    if (stripThoughtSignatures && Array.isArray(nextBody.messages)) {
      let msgsChanged = false
      const nextMsgs = nextBody.messages.map((msg) => {
        if (!msg || typeof msg !== 'object' || !Array.isArray(msg.content)) return msg
        let droppedThinking = false
        const kept = []
        for (const blk of msg.content) {
          if (blk && typeof blk === 'object' && (blk.type === 'thinking' || blk.type === 'redacted_thinking')) {
            droppedThinking = true
            continue
          }
          kept.push(blk)
        }
        if (!droppedThinking) return msg
        msgsChanged = true
        return { ...msg, content: kept.length ? kept : [{ type: 'text', text: '...' }] }
      })
      if (msgsChanged) ensureBody().messages = nextMsgs
    }
    return nextBody
  }

  if (proto === 'gemini' || Array.isArray(nextBody.contents)) {
    if (Array.isArray(nextBody.contents)) {
      let contentsChanged = false
      const nextContents = []
      for (const turn of nextBody.contents) {
        if (!turn || typeof turn !== 'object' || !Array.isArray(turn.parts)) {
          nextContents.push(turn)
          continue
        }
        let partsChanged = false
        const nextParts = []
        for (const part of turn.parts) {
          if (!part || typeof part !== 'object') {
            nextParts.push(part)
            continue
          }
          if (stripThoughtSignatures && part.thought === true) {
            partsChanged = true
            continue
          }
          let nextPart = part
          const clonePart = () => {
            if (nextPart === part) {
              nextPart = { ...part }
              partsChanged = true
            }
            return nextPart
          }
          if (stripThoughtSignatures) {
            if ('thoughtSignature' in nextPart) delete clonePart().thoughtSignature
            if ('thought_signature' in nextPart) delete clonePart().thought_signature
          }
          if (toolIdSeed) {
            for (const fcKey of ['functionCall', 'function_call']) {
              const fc = nextPart[fcKey]
              if (fc && typeof fc === 'object' && typeof fc.id === 'string' && fc.id.trim()) {
                const mapped = mapExplicitToolId(toolIdSeed, fc.id)
                if (mapped !== fc.id) clonePart()[fcKey] = { ...fc, id: mapped }
              }
            }
            for (const frKey of ['functionResponse', 'function_response']) {
              const fr = nextPart[frKey]
              if (fr && typeof fr === 'object' && typeof fr.id === 'string' && fr.id.trim()) {
                const mapped = mapExplicitToolId(toolIdSeed, fr.id)
                if (mapped !== fr.id) clonePart()[frKey] = { ...fr, id: mapped }
              }
            }
          }
          if (Object.keys(nextPart).length === 0) {
            partsChanged = true
            continue
          }
          nextParts.push(nextPart)
        }
        if (partsChanged) {
          contentsChanged = true
          if (nextParts.length > 0) nextContents.push({ ...turn, parts: nextParts })
        } else {
          nextContents.push(turn)
        }
      }
      if (contentsChanged) ensureBody().contents = nextContents
    }
    return nextBody
  }

  if (proto === 'openai-chat' && Array.isArray(nextBody.messages)) {
    let msgsChanged = false
    const nextMsgs = nextBody.messages.map((msg) => {
      if (!msg || typeof msg !== 'object') return msg
      let nextMsg = msg
      const cloneMsg = () => {
        if (nextMsg === msg) {
          nextMsg = { ...msg }
          msgsChanged = true
        }
        return nextMsg
      }
      if (stripThoughtSignatures) {
        if ('reasoning_details' in nextMsg) delete cloneMsg().reasoning_details
        if ('thoughtSignature' in nextMsg) delete cloneMsg().thoughtSignature
        if ('thought_signature' in nextMsg) delete cloneMsg().thought_signature
        if (Array.isArray(nextMsg.content)) {
          let arrChanged = false
          const nextArr = nextMsg.content.map((p) => {
            if (!p || typeof p !== 'object') return p
            if ('thoughtSignature' in p || 'thought_signature' in p) {
              arrChanged = true
              const cp = { ...p }
              delete cp.thoughtSignature
              delete cp.thought_signature
              return cp
            }
            return p
          })
          if (arrChanged) cloneMsg().content = nextArr
        }
      }
      if (toolIdSeed) {
        if (Array.isArray(nextMsg.tool_calls)) {
          let tcChanged = false
          const nextTcs = nextMsg.tool_calls.map((tc) => {
            if (!tc || typeof tc !== 'object' || typeof tc.id !== 'string' || !tc.id.trim()) return tc
            const mapped = mapExplicitToolId(toolIdSeed, tc.id)
            if (mapped === tc.id) return tc
            tcChanged = true
            return { ...tc, id: mapped }
          })
          if (tcChanged) cloneMsg().tool_calls = nextTcs
        }
        if (typeof nextMsg.tool_call_id === 'string' && nextMsg.tool_call_id.trim()) {
          const mapped = mapExplicitToolId(toolIdSeed, nextMsg.tool_call_id)
          if (mapped !== nextMsg.tool_call_id) cloneMsg().tool_call_id = mapped
        }
      }
      return nextMsg
    })
    if (msgsChanged) ensureBody().messages = nextMsgs
    return nextBody
  }

  if (proto === 'openai-responses' && Array.isArray(nextBody.input)) {
    let inputChanged = false
    const nextInput = []
    for (const item of nextBody.input) {
      if (!item || typeof item !== 'object') {
        nextInput.push(item)
        continue
      }
      if (stripThoughtSignatures && item.type === 'reasoning') {
        const hasSummary = Array.isArray(item.summary) && item.summary.length > 0
        if (!hasSummary) {
          inputChanged = true
          continue
        }
        if ('encrypted_content' in item || (typeof item.id === 'string' && item.id.startsWith('rs_'))) {
          inputChanged = true
          const cp = { ...item }
          delete cp.encrypted_content
          if (typeof cp.id === 'string' && cp.id.startsWith('rs_')) delete cp.id
          nextInput.push(cp)
          continue
        }
      }
      let nextItem = item
      const cloneItem = () => {
        if (nextItem === item) {
          nextItem = { ...item }
          inputChanged = true
        }
        return nextItem
      }
      if (toolIdSeed) {
        if (typeof nextItem.call_id === 'string' && nextItem.call_id.trim()) {
          const mapped = mapExplicitToolId(toolIdSeed, nextItem.call_id)
          if (mapped !== nextItem.call_id) cloneItem().call_id = mapped
        }
        if (
          typeof nextItem.type === 'string' &&
          RESP_CALL_OR_OUTPUT_TYPE_RE.test(nextItem.type) &&
          typeof nextItem.id === 'string' &&
          isPermutableToolId(nextItem.id.trim())
        ) {
          const mapped = mapExplicitToolId(toolIdSeed, nextItem.id)
          if (mapped !== nextItem.id) cloneItem().id = mapped
        }
      }
      nextInput.push(nextItem)
    }
    if (inputChanged) ensureBody().input = nextInput
    return nextBody
  }

  return nextBody
}

/**
 * Full inbound request feature reset for failover after targeted quota exhaustion (429).
 * Purifies thinking signatures, tool IDs (under a fresh seed), leaked paths/emails, and strips
 * all client-supplied session/identity/cache/correlation fields so the retry on the target account
 * carries no inbound fingerprint from the failed attempt.
 */
export function resetInboundRequestFeaturesForFailover(
  protocol,
  body,
  { toolIdSeed = null, targetAccountId = '', stripPreviousResponseId = false } = {},
) {
  if (!body || typeof body !== 'object' || Array.isArray(body)) return body
  let nextBody = purifyMultiProtocolPayloadForAccount(protocol, body, {
    toolIdSeed,
    stripThoughtSignatures: true,
    stripPreviousResponseId,
    stripSessionHandles: true,
    targetAccountId,
  })
  let bodyChanged = nextBody !== body
  const ensureBody = () => {
    if (!bodyChanged) {
      nextBody = { ...nextBody }
      bodyChanged = true
    }
    return nextBody
  }
  for (const key of INBOUND_FEATURE_BODY_KEYS) {
    if (key in nextBody && nextBody[key] !== undefined) {
      delete ensureBody()[key]
    }
  }
  if (nextBody.metadata && typeof nextBody.metadata === 'object' && !Array.isArray(nextBody.metadata)) {
    let metaChanged = false
    let nextMeta = nextBody.metadata
    for (const mk of INBOUND_FEATURE_METADATA_KEYS) {
      if (mk in nextMeta && nextMeta[mk] !== undefined) {
        if (!metaChanged) {
          nextMeta = { ...nextMeta }
          metaChanged = true
        }
        delete nextMeta[mk]
      }
    }
    if (metaChanged) {
      if (Object.keys(nextMeta).length === 0) {
        delete ensureBody().metadata
      } else {
        ensureBody().metadata = nextMeta
      }
    }
  }
  return nextBody
}

function unmapGeminiCandidatesInPlace(root, seed) {
  let changed = false
  const candidates = Array.isArray(root?.candidates)
    ? root.candidates
    : Array.isArray(root?.response?.candidates)
      ? root.response.candidates
      : null
  if (!candidates) return false
  for (const cand of candidates) {
    const parts = cand?.content?.parts
    if (!Array.isArray(parts)) continue
    for (const part of parts) {
      if (!part || typeof part !== 'object') continue
      for (const fcKey of ['functionCall', 'function_call']) {
        const fc = part[fcKey]
        if (fc && typeof fc === 'object' && typeof fc.id === 'string' && fc.id.trim()) {
          const decoded = unmapExplicitToolId(seed, fc.id)
          if (decoded !== fc.id) {
            fc.id = decoded
            changed = true
          }
        }
      }
    }
  }
  return changed
}

function unmapAnthropicPayloadInPlace(payload, seed) {
  let changed = false
  const decodeBlk = (blk) => {
    if (!blk || typeof blk !== 'object') return
    if (isToolUseBlock(blk) && typeof blk.id === 'string' && blk.id.trim()) {
      const decoded = unmapExplicitToolId(seed, blk.id)
      if (decoded !== blk.id) {
        blk.id = decoded
        changed = true
      }
    }
    if (typeof blk.tool_use_id === 'string' && blk.tool_use_id.trim()) {
      const decoded = unmapExplicitToolId(seed, blk.tool_use_id)
      if (decoded !== blk.tool_use_id) {
        blk.tool_use_id = decoded
        changed = true
      }
    }
  }
  if (payload.content_block) decodeBlk(payload.content_block)
  if (Array.isArray(payload.content)) for (const b of payload.content) decodeBlk(b)
  if (Array.isArray(payload.message?.content)) for (const b of payload.message.content) decodeBlk(b)
  return changed
}

function unmapOpenAIChatPayloadInPlace(payload, seed) {
  let changed = false
  if (!Array.isArray(payload.choices)) return false
  for (const choice of payload.choices) {
    for (const holder of [choice?.delta, choice?.message]) {
      if (!holder || typeof holder !== 'object' || !Array.isArray(holder.tool_calls)) continue
      for (const tc of holder.tool_calls) {
        if (tc && typeof tc === 'object' && typeof tc.id === 'string' && tc.id.trim()) {
          const decoded = unmapExplicitToolId(seed, tc.id)
          if (decoded !== tc.id) {
            tc.id = decoded
            changed = true
          }
        }
      }
    }
  }
  return changed
}

function unmapResponsesItemInPlace(item, seed) {
  if (!item || typeof item !== 'object') return false
  let changed = false
  if (typeof item.call_id === 'string' && item.call_id.trim()) {
    const decoded = unmapExplicitToolId(seed, item.call_id)
    if (decoded !== item.call_id) {
      item.call_id = decoded
      changed = true
    }
  }
  if (
    typeof item.type === 'string' &&
    RESP_CALL_OR_OUTPUT_TYPE_RE.test(item.type) &&
    typeof item.id === 'string' &&
    isPermutableToolId(item.id.trim())
  ) {
    const decoded = unmapExplicitToolId(seed, item.id)
    if (decoded !== item.id) {
      item.id = decoded
      changed = true
    }
  }
  return changed
}

function unmapOpenAIResponsesPayloadInPlace(payload, seed) {
  let changed = false
  if (typeof payload.call_id === 'string' && payload.call_id.trim()) {
    const decoded = unmapExplicitToolId(seed, payload.call_id)
    if (decoded !== payload.call_id) {
      payload.call_id = decoded
      changed = true
    }
  }
  if (payload.item && unmapResponsesItemInPlace(payload.item, seed)) changed = true
  if (Array.isArray(payload.response?.output)) {
    for (const it of payload.response.output) {
      if (unmapResponsesItemInPlace(it, seed)) changed = true
    }
  }
  if (Array.isArray(payload.output)) {
    for (const it of payload.output) {
      if (unmapResponsesItemInPlace(it, seed)) changed = true
    }
  }
  return changed
}

/**
 * Restore account-mapped explicit tool IDs back to client-space IDs on a raw SSE frame
 * across all 4 supported wire protocols. Zero-parse fast path when no permutable prefix exists.
 */
export function unmapMultiProtocolSseFrame(rawFrame, wireProtocol, toolIdSeed) {
  if (!toolIdSeed || typeof rawFrame !== 'string' || !rawFrame) return rawFrame
  if (!rawFrame.includes('call_') && !rawFrame.includes('toolu_')) return rawFrame
  const lines = rawFrame.replace(/\r\n/g, '\n').split('\n')
  const dataLines = []
  let firstDataIdx = -1
  const outLines = []
  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i]
    if (line.startsWith('data:')) {
      if (firstDataIdx < 0) firstDataIdx = outLines.length
      dataLines.push(line.slice(5).trimStart())
    } else {
      outLines.push(line)
    }
  }
  if (!dataLines.length) return rawFrame
  const dataText = dataLines.join('\n').trim()
  if (!dataText || dataText === '[DONE]') return rawFrame
  let payload
  try {
    payload = JSON.parse(dataText)
  } catch {
    return rawFrame
  }
  if (!payload || typeof payload !== 'object' || Array.isArray(payload)) return rawFrame

  const proto = String(wireProtocol || '')
    .trim()
    .toLowerCase()
  let changed = false
  if (proto === 'anthropic') changed = unmapAnthropicPayloadInPlace(payload, toolIdSeed)
  else if (proto === 'openai-chat') changed = unmapOpenAIChatPayloadInPlace(payload, toolIdSeed)
  else if (proto === 'openai-responses') changed = unmapOpenAIResponsesPayloadInPlace(payload, toolIdSeed)
  else changed = unmapGeminiCandidatesInPlace(payload, toolIdSeed)

  if (!changed) return rawFrame
  outLines.splice(firstDataIdx, 0, `data: ${JSON.stringify(payload)}`)
  return `${outLines.join('\n').replace(/\n*$/, '')}\n\n`
}
