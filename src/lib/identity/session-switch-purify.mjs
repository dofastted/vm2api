import crypto from 'node:crypto'

const BASE62 = '0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz'
const CHAR_TO_VAL = new Int16Array(128).fill(-1)
for (let i = 0; i < BASE62.length; i += 1) {
  CHAR_TO_VAL[BASE62.charCodeAt(i)] = i
}

const DEFAULT_PEPPER = 'vm2api:tool-id-feistel-default-pepper:v1'
const HKDF_SALT = Buffer.from('vm2api:tool-id-feistel:v1', 'utf8')
const FEISTEL_ROUNDS = 6

const TOOL_ID_PREFIX_RE =
  /^(toolu_01|srvtoolu_01|mcptoolu_01|toolu_bdrk_|toolu_vrtx_|toolu_plugin_|toolu_patch_|toolu_|call_)([A-Za-z0-9_-]{8,64})$/

const READONLY_TOOL_CALL_RE = /(\[tool call [^\s\]]+\s+)((?:toolu_|srvtoolu_|mcptoolu_|call_)[A-Za-z0-9_-]{8,64})(\])/g
const READONLY_TOOL_RESULT_RE = /(\[tool result\s+)((?:toolu_|srvtoolu_|mcptoolu_|call_)[A-Za-z0-9_-]{8,64})(\s|\])/g

const INTERNAL_SHM_PATH_RE = /\/(?:[^\s"'`<>]+\/)?shm-(?:w|egress)-?\d+-[0-9a-f]{6,32}(?:\/[^\s"'`<>]*)?/g
const INTERNAL_CRAG_SESSION_PATH_RE = /\/[^\s"'`<>]*\.crag-sessions\/sessions\/[^\s"'`<>]+/g

const KEY_CACHE_MAX = 2048
const derivedKeyCache = new Map()

/**
 * Derive an account-isolated 32-byte Feistel key via HKDF-SHA256.
 * Two distinct upstream accounts produce cryptographically independent keys.
 */
export function deriveAccountToolIdKey(accountKey, secret = '') {
  const acct = String(accountKey || '').trim()
  if (!acct) return null
  const rawSecret = String(secret || process.env.VM2API_DB_SECRET || DEFAULT_PEPPER)
  const cacheId = `${acct}\u0000${crypto.createHash('sha256').update(rawSecret).digest('hex').slice(0, 16)}`
  const hit = derivedKeyCache.get(cacheId)
  if (hit) return hit
  const key = Buffer.from(
    crypto.hkdfSync('sha256', Buffer.from(rawSecret, 'utf8'), HKDF_SALT, Buffer.from(`acct:${acct}`, 'utf8'), 32),
  )
  if (derivedKeyCache.size >= KEY_CACHE_MAX) {
    const oldest = derivedKeyCache.keys().next().value
    derivedKeyCache.delete(oldest)
  }
  derivedKeyCache.set(cacheId, key)
  return key
}

function normalizeKeyBuffer(key) {
  if (!key) return null
  if (Buffer.isBuffer(key) && key.length === 32) return key
  if (key instanceof Uint8Array && key.byteLength === 32) return Buffer.from(key)
  if (typeof key === 'string' && key.trim()) return deriveAccountToolIdKey(key)
  return null
}

function digitsToBigInt(digits, start, len) {
  let acc = 0n
  for (let i = 0; i < len; i += 1) {
    acc = acc * 62n + BigInt(digits[start + i])
  }
  return acc
}

function bigIntToDigits(value, len) {
  const out = new Array(len)
  let rem = value
  for (let i = len - 1; i >= 0; i -= 1) {
    out[i] = Number(rem % 62n)
    rem /= 62n
  }
  return out
}

function bigIntToBase62Fixed(value, len) {
  const digits = bigIntToDigits(value, len)
  let str = ''
  for (let i = 0; i < len; i += 1) str += BASE62[digits[i]]
  return str
}

function feistelRound(keyBuf, round, halfLen, rightVal, mod) {
  const rightStr = bigIntToBase62Fixed(rightVal, halfLen)
  const digest = crypto.createHmac('sha256', keyBuf).update(`${round}:${halfLen}:${rightStr}`).digest('hex')
  return BigInt(`0x${digest}`) % mod
}

function parsePermutableToolId(rawId) {
  if (typeof rawId !== 'string' || rawId.length < 13 || rawId.length > 80) return null
  const match = TOOL_ID_PREFIX_RE.exec(rawId)
  if (!match) return null
  const prefix = match[1]
  const body = match[2]
  const chars = Array.from(body)
  const positions = []
  const digits = []
  for (let i = 0; i < chars.length; i += 1) {
    const code = chars[i].charCodeAt(0)
    const val = code < 128 ? CHAR_TO_VAL[code] : -1
    if (val >= 0) {
      positions.push(i)
      digits.push(val)
    }
  }
  if (digits.length < 8) return null
  return { prefix, chars, positions, digits }
}

/**
 * Format-preserving Base62 balanced Feistel forward bijection (public/client ID -> account upstream ID).
 * Preserves prefix (`toolu_01`, `call_`, etc.), total length, and any `-`/`_` punctuation positions.
 */
export function encodeToolIdForAccount(rawId, key) {
  const keyBuf = normalizeKeyBuffer(key)
  if (!keyBuf) return rawId
  const parsed = parsePermutableToolId(rawId)
  if (!parsed) return rawId
  const { prefix, chars, positions, digits } = parsed
  const n = digits.length
  const k = Math.floor(n / 2)
  const mod = 62n ** BigInt(k)

  let left = digitsToBigInt(digits, 0, k)
  let right = digitsToBigInt(digits, k, k)
  for (let r = 0; r < FEISTEL_ROUNDS; r += 1) {
    const f = feistelRound(keyBuf, r, k, right, mod)
    const nextLeft = right
    const nextRight = (left + f) % mod
    left = nextLeft
    right = nextRight
  }

  const outDigits = [...bigIntToDigits(left, k), ...bigIntToDigits(right, k)]
  if (n === 2 * k + 1) {
    let pairStr = ''
    for (let i = 0; i < 2 * k; i += 1) pairStr += BASE62[outDigits[i]]
    const shift = crypto.createHmac('sha256', keyBuf).update(`tail:${pairStr}`).digest()[0] % 62
    outDigits.push((digits[2 * k] + shift) % 62)
  }

  const outChars = chars.slice()
  for (let i = 0; i < n; i += 1) {
    outChars[positions[i]] = BASE62[outDigits[i]]
  }
  return prefix + outChars.join('')
}

/**
 * Exact inverse of `encodeToolIdForAccount` (account upstream ID -> public/client ID).
 * Guarantees `encodeToolIdForAccount(decodeToolIdFromAccount(x, k), k) === x` for all valid IDs.
 */
export function decodeToolIdFromAccount(rawId, key) {
  const keyBuf = normalizeKeyBuffer(key)
  if (!keyBuf) return rawId
  const parsed = parsePermutableToolId(rawId)
  if (!parsed) return rawId
  const { prefix, chars, positions, digits } = parsed
  const n = digits.length
  const k = Math.floor(n / 2)
  const mod = 62n ** BigInt(k)

  const work = digits.slice()
  if (n === 2 * k + 1) {
    let pairStr = ''
    for (let i = 0; i < 2 * k; i += 1) pairStr += BASE62[work[i]]
    const shift = crypto.createHmac('sha256', keyBuf).update(`tail:${pairStr}`).digest()[0] % 62
    work[2 * k] = (work[2 * k] - shift + 62) % 62
  }

  let left = digitsToBigInt(work, 0, k)
  let right = digitsToBigInt(work, k, k)
  for (let r = FEISTEL_ROUNDS - 1; r >= 0; r -= 1) {
    const prevRight = left
    const f = feistelRound(keyBuf, r, k, prevRight, mod)
    const prevLeft = (((right - f) % mod) + mod) % mod
    left = prevLeft
    right = prevRight
  }

  const plainLeft = bigIntToDigits(left, k)
  const plainRight = bigIntToDigits(right, k)
  for (let i = 0; i < k; i += 1) {
    work[i] = plainLeft[i]
    work[k + i] = plainRight[i]
  }

  const outChars = chars.slice()
  for (let i = 0; i < n; i += 1) {
    outChars[positions[i]] = BASE62[work[i]]
  }
  return prefix + outChars.join('')
}

export function isToolUseBlock(block) {
  return (
    block != null &&
    typeof block === 'object' &&
    (block.type === 'tool_use' || block.type === 'server_tool_use' || block.type === 'mcp_tool_use')
  )
}

/**
 * Bounded LRU tracking which upstream account originally minted a public `toolu_*` ID.
 * Detects cross-account tool replay even after sticky binding expiry or manual deletion.
 */
export function createToolIdOwnerTracker({ maxEntries = 8192 } = {}) {
  const owners = new Map()

  function recordId(id, accountId) {
    if (typeof id !== 'string' || !id || !accountId) return
    if (!parsePermutableToolId(id)) return
    owners.delete(id)
    owners.set(id, String(accountId))
    while (owners.size > maxEntries) {
      const oldest = owners.keys().next().value
      owners.delete(oldest)
    }
  }

  function recordMessage(message, accountId) {
    const acct = String(accountId || '').trim()
    if (!acct || !message || typeof message !== 'object') return
    const content = Array.isArray(message.content)
      ? message.content
      : Array.isArray(message.message?.content)
        ? message.message.content
        : null
    if (!content) return
    for (const block of content) {
      if (isToolUseBlock(block) && typeof block.id === 'string') {
        recordId(block.id, acct)
      }
    }
  }

  function recordSSELine(line, accountId) {
    const acct = String(accountId || '').trim()
    if (!acct || typeof line !== 'string' || !line.includes('data:')) return
    if (
      !line.includes('toolu_') &&
      !line.includes('srvtoolu_') &&
      !line.includes('mcptoolu_') &&
      !line.includes('call_')
    )
      return
    const idx = line.indexOf('data:')
    try {
      const payload = JSON.parse(line.slice(idx + 5).trim())
      if (payload?.type === 'content_block_start' && isToolUseBlock(payload.content_block)) {
        recordId(payload.content_block.id, acct)
      }
    } catch {}
  }

  function hasForeignToolIds(body, targetAccountId) {
    const acct = String(targetAccountId || '').trim()
    if (!acct || !owners.size || !body || typeof body !== 'object') return false
    const messages = Array.isArray(body.messages) ? body.messages : []
    for (const msg of messages) {
      if (!Array.isArray(msg?.content)) continue
      for (const block of msg.content) {
        if (!block || typeof block !== 'object') continue
        if (block._kinAccountId && String(block._kinAccountId) !== acct) return true
        if (isToolUseBlock(block) && typeof block.id === 'string') {
          const owner = owners.get(block.id)
          if (owner && owner !== acct) return true
        }
        if (typeof block.tool_use_id === 'string') {
          const owner = owners.get(block.tool_use_id)
          if (owner && owner !== acct) return true
        }
      }
    }
    return false
  }

  return {
    recordId,
    recordMessage,
    recordSSELine,
    hasForeignToolIds,
    ownerOf: (id) => owners.get(id) || null,
    clear: () => owners.clear(),
    size: () => owners.size,
  }
}

export const defaultToolIdOwners = createToolIdOwnerTracker()

const USER_EMAIL_SECTION_RE =
  /(?:^|\n)# userEmail\r?\n[^\r\n]*(?:\r?\n(?![ \t]*#\s|[ \t]*<\/system-reminder>)[^\r\n]*)*/g
const EMPTY_CONTEXT_REMINDER_RE =
  /^<system-reminder>\s*(?:As you answer the user's questions, you can use the following context:\s*)?<\/system-reminder>$/i

function scrubReminderAndInternalLeaks(
  text,
  { scrubUserEmail = false, targetEmail = '', scrubInternalPaths = false } = {},
) {
  if (typeof text !== 'string' || !text) return text
  let next = text
  if (scrubUserEmail && next.includes('# userEmail') && next.includes('<system-reminder>')) {
    const cleanTarget = String(targetEmail || '').trim()
    next = next.replace(/<system-reminder>[\s\S]*?<\/system-reminder>/g, (reminder) => {
      if (!reminder.includes('# userEmail')) return reminder
      if (cleanTarget) {
        return reminder.replace(
          /(# userEmail\r?\nThe user's email address is )([^\s.\r\n]+@[^\s.\r\n]+)(\.?)/g,
          (_, p1, _old, p3) => `${p1}${cleanTarget}${p3}`,
        )
      }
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

function rewriteReadonlySummaryToolIds(text, encodeFn) {
  if (typeof text !== 'string' || typeof encodeFn !== 'function') return text
  if (!text.includes('[tool call ') && !text.includes('[tool result ')) return text
  return text
    .replace(READONLY_TOOL_CALL_RE, (_, p1, id, p3) => `${p1}${encodeFn(id)}${p3}`)
    .replace(READONLY_TOOL_RESULT_RE, (_, p1, id, p3) => `${p1}${encodeFn(id)}${p3}`)
}

function purifySystemField(system, textOpts) {
  if (system == null) return system
  if (typeof system === 'string') {
    return scrubReminderAndInternalLeaks(system, textOpts)
  }
  if (!Array.isArray(system)) return system
  let changed = false
  const out = []
  for (const block of system) {
    if (typeof block === 'string') {
      const next = scrubReminderAndInternalLeaks(block, textOpts)
      if (next !== block) changed = true
      if (next.trim() || !block.trim()) out.push(next)
      else changed = true
      continue
    }
    if (block && typeof block === 'object' && typeof block.text === 'string') {
      const next = scrubReminderAndInternalLeaks(block.text, textOpts)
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

/**
 * Purifies a session request body before entering a target CRAG slot:
 * 1. Strips cross-slot stateful handles (`thread`, `diagnostics`, foreign `tool_use.extension`, `_kinAccountId`).
 * 2. Bijectively permutes all `tool_use.id`, `tool_result.tool_use_id`, summary tool markers, and
 *    `safeguards[].classifier_context.prior_turn_context[].tool_use_ids` under the target account's Feistel key.
 * 3. Scrubs foreign `# userEmail` inside `<system-reminder>` and any leaked internal worker paths on slot switch.
 */
export function purifySessionPayloadForSlot(
  body,
  {
    toolKey = null,
    purifyTools = false,
    slotSwitched = false,
    sessionPurified = false,
    encodeSummaryToolId = null,
    targetAccountId = '',
    targetEmail = '',
  } = {},
) {
  if (!body || typeof body !== 'object') return body
  const keyBuf = purifyTools ? normalizeKeyBuffer(toolKey) : null
  const summaryToolEncoder = keyBuf
    ? (id) => encodeToolIdForAccount(id, keyBuf)
    : typeof encodeSummaryToolId === 'function'
      ? encodeSummaryToolId
      : null
  const acct = String(targetAccountId || '').trim()
  const shouldScrubLeaks = slotSwitched === true || sessionPurified === true || Boolean(purifyTools)
  const textOpts = {
    scrubUserEmail: shouldScrubLeaks,
    targetEmail,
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
      if (typeof msg.content === 'string') {
        let nextStr = scrubReminderAndInternalLeaks(msg.content, textOpts)
        if (summaryToolEncoder) nextStr = rewriteReadonlySummaryToolIds(nextStr, summaryToolEncoder)
        if (nextStr !== msg.content) {
          messagesChanged = true
          return { ...msg, content: nextStr }
        }
        return msg
      }
      if (!Array.isArray(msg.content)) return msg

      let contentChanged = false
      const nextContent = []
      for (const block of msg.content) {
        if (!block || typeof block !== 'object') {
          nextContent.push(block)
          continue
        }
        let nextBlock = block
        const cloneBlock = () => {
          if (nextBlock === block) {
            nextBlock = { ...block }
            contentChanged = true
          }
          return nextBlock
        }

        const blockOwner = block._kinAccountId ? String(block._kinAccountId) : ''
        if ('_kinAccountId' in block) {
          delete cloneBlock()._kinAccountId
        }
        if ('extension' in block && (shouldScrubLeaks || (blockOwner && acct && blockOwner !== acct))) {
          delete cloneBlock().extension
        }

        if (keyBuf) {
          if (isToolUseBlock(nextBlock) && typeof nextBlock.id === 'string') {
            const mapped = encodeToolIdForAccount(nextBlock.id, keyBuf)
            if (mapped !== nextBlock.id) cloneBlock().id = mapped
          }
          if (typeof nextBlock.tool_use_id === 'string') {
            const mapped = encodeToolIdForAccount(nextBlock.tool_use_id, keyBuf)
            if (mapped !== nextBlock.tool_use_id) cloneBlock().tool_use_id = mapped
          }
        }

        if (nextBlock.type === 'text' && typeof nextBlock.text === 'string') {
          let nextText = scrubReminderAndInternalLeaks(nextBlock.text, textOpts)
          if (summaryToolEncoder) nextText = rewriteReadonlySummaryToolIds(nextText, summaryToolEncoder)
          if (nextText !== nextBlock.text) {
            if (!nextText.trim() && nextBlock.text.trim() && nextBlock.text.includes('<system-reminder>')) {
              contentChanged = true
              continue
            }
            cloneBlock().text = nextText
          }
        }

        nextContent.push(nextBlock)
      }

      if (!contentChanged) return msg
      messagesChanged = true
      return { ...msg, content: nextContent }
    })

    if (messagesChanged) {
      ensureBodyCopy().messages = nextMessages
    }
  }

  if (keyBuf && Array.isArray(body.safeguards) && body.safeguards.length > 0) {
    let sgChanged = false
    const nextSafeguards = body.safeguards.map((sg) => {
      const prior = sg?.classifier_context?.prior_turn_context
      if (!Array.isArray(prior)) return sg
      let priorChanged = false
      const nextPrior = prior.map((turn) => {
        if (!Array.isArray(turn?.tool_use_ids)) return turn
        let idsChanged = false
        const nextIds = turn.tool_use_ids.map((id) => {
          if (typeof id !== 'string') return id
          const mapped = encodeToolIdForAccount(id, keyBuf)
          if (mapped !== id) idsChanged = true
          return mapped
        })
        if (!idsChanged) return turn
        priorChanged = true
        return { ...turn, tool_use_ids: nextIds }
      })
      if (!priorChanged) return sg
      sgChanged = true
      return {
        ...sg,
        classifier_context: {
          ...sg.classifier_context,
          prior_turn_context: nextPrior,
        },
      }
    })
    if (sgChanged) {
      ensureBodyCopy().safeguards = nextSafeguards
    }
  }

  return nextBody
}

function decodeSafeguardResults(safeguardResults, keyBuf) {
  if (!Array.isArray(safeguardResults)) return { value: safeguardResults, changed: false }
  let changed = false
  const out = safeguardResults.map((entry) => {
    const toolUses = entry?.status?.tool_uses
    if (!toolUses || typeof toolUses !== 'object' || Array.isArray(toolUses)) return entry
    let mapChanged = false
    const nextToolUses = {}
    for (const [rawId, verdict] of Object.entries(toolUses)) {
      const decoded = decodeToolIdFromAccount(rawId, keyBuf)
      if (decoded !== rawId) mapChanged = true
      nextToolUses[decoded] = verdict
    }
    if (!mapChanged) return entry
    changed = true
    return {
      ...entry,
      status: {
        ...entry.status,
        tool_uses: nextToolUses,
      },
    }
  })
  return { value: changed ? out : safeguardResults, changed }
}

function decodeContentBlocks(content, keyBuf) {
  if (!Array.isArray(content)) return { value: content, changed: false }
  let changed = false
  const out = content.map((block) => {
    if (!block || typeof block !== 'object') return block
    let nextBlock = block
    if (isToolUseBlock(block) && typeof block.id === 'string') {
      const decoded = decodeToolIdFromAccount(block.id, keyBuf)
      if (decoded !== block.id) {
        nextBlock = { ...nextBlock, id: decoded }
        changed = true
      }
    }
    if (typeof block.tool_use_id === 'string') {
      const decoded = decodeToolIdFromAccount(block.tool_use_id, keyBuf)
      if (decoded !== block.tool_use_id) {
        nextBlock = { ...nextBlock, tool_use_id: decoded }
        changed = true
      }
    }
    return nextBlock
  })
  return { value: changed ? out : content, changed }
}

/**
 * Restores account-encoded tool IDs back to public/client tool IDs on a single SSE `data:` line.
 * Zero-parse fast path when `key` is null or line contains no tool ID prefix.
 */
export function restoreToolIdsInSSELine(line, key) {
  const keyBuf = normalizeKeyBuffer(key)
  if (!keyBuf) return line
  const str = String(line)
  if (!str.startsWith('data:')) return line
  if (!str.includes('toolu_') && !str.includes('srvtoolu_') && !str.includes('mcptoolu_') && !str.includes('call_')) {
    return line
  }
  const dataPos = str.indexOf('data:')
  const prefix = str.slice(0, dataPos + 5)
  const trailingNewline = str.endsWith('\r\n') ? '\r\n' : str.endsWith('\n') ? '\n' : ''
  const raw = str.slice(dataPos + 5).trim()
  if (!raw || raw === '[DONE]') return line

  let payload
  try {
    payload = JSON.parse(raw)
  } catch {
    return line
  }
  if (!payload || typeof payload !== 'object') return line

  let changed = false
  if (payload.type === 'content_block_start' && payload.content_block && typeof payload.content_block === 'object') {
    const cb = payload.content_block
    if (isToolUseBlock(cb) && typeof cb.id === 'string') {
      const decoded = decodeToolIdFromAccount(cb.id, keyBuf)
      if (decoded !== cb.id) {
        payload = { ...payload, content_block: { ...cb, id: decoded } }
        changed = true
      }
    } else if (typeof cb.tool_use_id === 'string') {
      const decoded = decodeToolIdFromAccount(cb.tool_use_id, keyBuf)
      if (decoded !== cb.tool_use_id) {
        payload = { ...payload, content_block: { ...cb, tool_use_id: decoded } }
        changed = true
      }
    }
  } else if (payload.type === 'message_delta' && payload.delta?.safeguard_results) {
    const sr = decodeSafeguardResults(payload.delta.safeguard_results, keyBuf)
    if (sr.changed) {
      payload = { ...payload, delta: { ...payload.delta, safeguard_results: sr.value } }
      changed = true
    }
  } else if (payload.type === 'message_start' && Array.isArray(payload.message?.content)) {
    const cb = decodeContentBlocks(payload.message.content, keyBuf)
    if (cb.changed) {
      payload = { ...payload, message: { ...payload.message, content: cb.value } }
      changed = true
    }
  }

  if (!changed) return line
  const space = str.slice(dataPos + 5).startsWith(' ') ? ' ' : ''
  return `${prefix}${space}${JSON.stringify(payload)}${trailingNewline}`
}

/**
 * Restores account-encoded tool IDs back to public/client tool IDs in an assembled Anthropic message.
 */
export function restoreToolIdsInMessage(response, key) {
  const keyBuf = normalizeKeyBuffer(key)
  if (!keyBuf || !response || typeof response !== 'object') return response
  let changed = false
  let out = response

  const topBlocks = decodeContentBlocks(response.content, keyBuf)
  if (topBlocks.changed) {
    out = { ...out, content: topBlocks.value }
    changed = true
  }
  if (response.message && typeof response.message === 'object') {
    const nested = decodeContentBlocks(response.message.content, keyBuf)
    if (nested.changed) {
      out = { ...(changed ? out : response), message: { ...response.message, content: nested.value } }
      changed = true
    }
  }
  if (response.safeguard_results) {
    const sr = decodeSafeguardResults(response.safeguard_results, keyBuf)
    if (sr.changed) {
      out = { ...(changed ? out : response), safeguard_results: sr.value }
      changed = true
    }
  }
  return out
}

export function normalizePurifySessionKey(rawKey) {
  let k = String(rawKey || '').trim()
  if (!k) return ''
  k = k.replace(/^(?:anthropic:|openai:|google:|claude:)+/i, '')
  if (k.startsWith('sess:')) k = k.slice(5)
  else if (k.includes(':sess:')) k = k.slice(k.indexOf(':sess:') + 6)
  return k.trim()
}

/**
 * Bounded in-memory ledger tracking outbound slot/session lineage for Rust-SSOT
 * session-switch purification (zero SQLite/PG writes, zero StickyRouter coupling).
 */
export function createOutboundSlotPurifyLedger({ maxEntries = 8192, ttlMs = 24 * 3600 * 1000 } = {}) {
  const entries = new Map()
  const resetTombstones = new Map()

  const touchMap = (map, key, val) => {
    map.delete(key)
    map.set(key, val)
    while (map.size > maxEntries) {
      const oldest = map.keys().next().value
      map.delete(oldest)
    }
  }

  return {
    inspectBeforeHop(rawKey, now = Date.now()) {
      const key = normalizePurifySessionKey(rawKey)
      if (!key) return { explicitReset: false, prior: null }
      const tombstoneExp = resetTombstones.get(key)
      let explicitReset = false
      if (tombstoneExp != null) {
        if (tombstoneExp > now) explicitReset = true
        else resetTombstones.delete(key)
      }
      if (explicitReset) return { explicitReset: true, prior: null }
      const rec = entries.get(key)
      if (!rec) return { explicitReset: false, prior: null }
      if (rec.expiresAt <= now) {
        entries.delete(key)
        return { explicitReset: false, prior: null }
      }
      return {
        explicitReset: false,
        prior: {
          vmId: rec.vmId,
          accountId: rec.accountId,
          sessionId: rec.sessionId,
          generation: rec.generation,
        },
      }
    },

    commitSlotHop(
      rawKey,
      { vmId = '', accountId = '', sessionId = '', slotSwitched = false, sessionPurified = false } = {},
      now = Date.now(),
    ) {
      const key = normalizePurifySessionKey(rawKey)
      if (!key || !sessionId) return null
      const tombstoneExp = resetTombstones.get(key)
      const wasReset = tombstoneExp != null && tombstoneExp > now
      if (tombstoneExp != null) resetTombstones.delete(key)

      const prev = entries.get(key)
      const prevValid = prev && prev.expiresAt > now ? prev : null
      const prevGen = Number(prevValid?.generation) || 0
      const changed = Boolean(
        prevValid &&
          ((vmId && prevValid.vmId && prevValid.vmId !== vmId) ||
            (accountId && prevValid.accountId && prevValid.accountId !== accountId)),
      )
      const baseGen = prevValid ? (changed ? prevGen + 1 : prevGen || 1) : 1
      const floorGen = wasReset || slotSwitched || sessionPurified ? 2 : 1
      const generation = Math.max(floorGen, baseGen)
      const next = {
        vmId: String(vmId || ''),
        accountId: String(accountId || ''),
        sessionId: String(sessionId || ''),
        generation,
        expiresAt: now + ttlMs,
      }
      touchMap(entries, key, next)
      return next
    },

    purgeByFilter(filter = {}, now = Date.now()) {
      if (!filter || typeof filter !== 'object') return 0
      const allowAll = Boolean(filter.allowAll || filter.all)
      const rawSession =
        filter.session_id || (filter.scope_kind !== 'machine' && filter.identity_id ? filter.identity_id : '')
      const targetKey = normalizePurifySessionKey(rawSession)
      const nodeKey = String(filter.node_key || '').trim()
      const targetVmId = String(
        filter.node_id || (nodeKey.includes(':') ? nodeKey.slice(nodeKey.indexOf(':') + 1) : ''),
      ).trim()

      let purged = 0
      if (allowAll) {
        for (const k of entries.keys()) {
          touchMap(resetTombstones, k, now + ttlMs)
          purged += 1
        }
        entries.clear()
        return purged
      }
      if (targetKey) {
        if (entries.delete(targetKey)) purged += 1
        touchMap(resetTombstones, targetKey, now + ttlMs)
        return Math.max(1, purged)
      }
      if (targetVmId) {
        for (const [k, rec] of entries) {
          if (rec.vmId === targetVmId) {
            entries.delete(k)
            touchMap(resetTombstones, k, now + ttlMs)
            purged += 1
          }
        }
      }
      return purged
    },

    clear() {
      entries.clear()
      resetTombstones.clear()
    },
  }
}

export const outboundSlotPurifyLedger = createOutboundSlotPurifyLedger()
