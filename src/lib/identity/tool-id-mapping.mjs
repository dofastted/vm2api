/**
 * Stateless per-account format-preserving Feistel anonymization for Anthropic
 * `tool_use.id` / `tool_result.tool_use_id` values (`toolu_01<22-base62>` and
 * general `(srv)toolu_<A-Za-z0-9_-]+` shapes), plus per-account-slot UUIDv4
 * session ID derivation.
 *
 * Algebraic invariant:
 *   - `mapToolUseIdForAccount(K, unmapToolUseIdFromAccount(K, id)) === id`
 *   - `unmapToolUseIdFromAccount(K, mapToolUseIdForAccount(K, id)) === id`
 *   - `mapToolUseIdForAccount(K_B, unmapToolUseIdFromAccount(K_A, id_A)) !== id_A`
 */
import crypto from 'node:crypto'

const BASE62_ALPHABET = '0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz'
const BASE62_MAP = new Map(Array.from(BASE62_ALPHABET, (ch, idx) => [ch, BigInt(idx)]))
const BASE62_RADIX = 62n
const BASE62_HALF_LEN = 11
const BASE62_HALF_MOD = BASE62_RADIX ** BigInt(BASE62_HALF_LEN)

const TOKEN64_ALPHABET = '0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz_-'
const TOKEN64_MAP = new Map(Array.from(TOKEN64_ALPHABET, (ch, idx) => [ch, BigInt(idx)]))
const TOKEN64_RADIX = 64n

const FEISTEL_ROUNDS = 8
const STANDARD_TOOLU_RE = /^((?:srv)?toolu_01)([0-9A-Za-z]{22})$/
const FALLBACK_TOOLU_RE = /^((?:srv)?toolu_)([0-9A-Za-z_-]{4,128})$/

const RESULT_BLOCK_TYPES = new Set([
  'tool_result',
  'mcp_tool_result',
  'web_search_tool_result',
  'code_execution_tool_result',
  'bash_code_execution_tool_result',
  'text_editor_code_execution_tool_result',
  'advisor_tool_result',
])

const USE_BLOCK_TYPES = new Set(['tool_use', 'server_tool_use', 'mcp_tool_use'])

function seedBuffer(seed) {
  const clean = String(seed ?? '').trim()
  if (!clean) return null
  if (/^[0-9a-fA-F]{64}$/.test(clean)) return Buffer.from(clean, 'hex')
  return crypto.createHash('sha256').update(`kin-tool-seed-v1:${clean}`).digest()
}

function decodeBase(str, charMap, radix) {
  let acc = 0n
  for (let i = 0; i < str.length; i++) {
    const digit = charMap.get(str[i])
    if (digit === undefined) return null
    acc = acc * radix + digit
  }
  return acc
}

function encodeBase(num, len, alphabet, radix) {
  const chars = new Array(len)
  let cur = num
  for (let i = len - 1; i >= 0; i--) {
    const rem = Number(cur % radix)
    chars[i] = alphabet[rem]
    cur /= radix
  }
  return chars.join('')
}

function roundPrf(keyBuf, domain, round, rightVal, mod) {
  const digest = crypto
    .createHmac('sha256', keyBuf)
    .update(`${domain}|r=${round}|${rightVal.toString(16)}`)
    .digest('hex')
  return BigInt(`0x${digest}`) % mod
}

function feistelModEncrypt(keyBuf, domain, left, right, mod) {
  let l = left
  let r = right
  for (let round = 0; round < FEISTEL_ROUNDS; round++) {
    const f = roundPrf(keyBuf, domain, round, r, mod)
    const nextL = r
    const nextR = (l + f) % mod
    l = nextL
    r = nextR
  }
  return [l, r]
}

function feistelModDecrypt(keyBuf, domain, left, right, mod) {
  let l = left
  let r = right
  for (let round = FEISTEL_ROUNDS - 1; round >= 0; round--) {
    const f = roundPrf(keyBuf, domain, round, l, mod)
    const prevR = l
    const prevL = (((r - f) % mod) + mod) % mod
    l = prevL
    r = prevR
  }
  return [l, r]
}

function transformToolUseId(toolIdSeed, rawId, direction) {
  if (typeof rawId !== 'string' || !rawId) return rawId
  const keyBuf = seedBuffer(toolIdSeed)
  if (!keyBuf) return rawId

  const stdMatch = STANDARD_TOOLU_RE.exec(rawId)
  if (stdMatch) {
    const prefix = stdMatch[1]
    const payload = stdMatch[2]
    const left = decodeBase(payload.slice(0, BASE62_HALF_LEN), BASE62_MAP, BASE62_RADIX)
    const right = decodeBase(payload.slice(BASE62_HALF_LEN), BASE62_MAP, BASE62_RADIX)
    if (left === null || right === null) return rawId
    const domain = `toolu01-b62-v1|${prefix}`
    const [outL, outR] =
      direction === 'encrypt'
        ? feistelModEncrypt(keyBuf, domain, left, right, BASE62_HALF_MOD)
        : feistelModDecrypt(keyBuf, domain, left, right, BASE62_HALF_MOD)
    return `${prefix}${encodeBase(outL, BASE62_HALF_LEN, BASE62_ALPHABET, BASE62_RADIX)}${encodeBase(
      outR,
      BASE62_HALF_LEN,
      BASE62_ALPHABET,
      BASE62_RADIX,
    )}`
  }

  const fbMatch = FALLBACK_TOOLU_RE.exec(rawId)
  if (!fbMatch) return rawId

  const prefix = fbMatch[1]
  const payload = fbMatch[2]
  const halfLen = Math.floor(payload.length / 2)
  const hasOddTail = payload.length % 2 === 1
  const mod = TOKEN64_RADIX ** BigInt(halfLen)
  const domain = `toolu-fb64-v1|${prefix}|len=${payload.length}`

  const leftStr = payload.slice(0, halfLen)
  const rightStr = payload.slice(halfLen, halfLen * 2)
  const left = decodeBase(leftStr, TOKEN64_MAP, TOKEN64_RADIX)
  const right = decodeBase(rightStr, TOKEN64_MAP, TOKEN64_RADIX)
  if (left === null || right === null) return rawId

  if (!hasOddTail) {
    // Cycle-walk away from the `toolu_01<22-base62>` standard namespace whenever
    // a 24-char fallback payload lands inside it, preserving a 100% bijection.
    let curL = left
    let curR = right
    let candidate = ''
    do {
      ;[curL, curR] =
        direction === 'encrypt'
          ? feistelModEncrypt(keyBuf, domain, curL, curR, mod)
          : feistelModDecrypt(keyBuf, domain, curL, curR, mod)
      candidate = `${prefix}${encodeBase(curL, halfLen, TOKEN64_ALPHABET, TOKEN64_RADIX)}${encodeBase(
        curR,
        halfLen,
        TOKEN64_ALPHABET,
        TOKEN64_RADIX,
      )}`
    } while (payload.length === 24 && STANDARD_TOOLU_RE.test(candidate))
    return candidate
  }

  const tailVal = TOKEN64_MAP.get(payload[payload.length - 1])
  if (tailVal === undefined) return rawId

  if (direction === 'encrypt') {
    const [outL, outR] = feistelModEncrypt(keyBuf, domain, left, right, mod)
    const shift = roundPrf(keyBuf, `${domain}|tail`, 0, outL * mod + outR, TOKEN64_RADIX)
    const outTail = TOKEN64_ALPHABET[Number((tailVal + shift) % TOKEN64_RADIX)]
    return `${prefix}${encodeBase(outL, halfLen, TOKEN64_ALPHABET, TOKEN64_RADIX)}${encodeBase(
      outR,
      halfLen,
      TOKEN64_ALPHABET,
      TOKEN64_RADIX,
    )}${outTail}`
  }

  const shift = roundPrf(keyBuf, `${domain}|tail`, 0, left * mod + right, TOKEN64_RADIX)
  const origTail = TOKEN64_ALPHABET[Number((((tailVal - shift) % TOKEN64_RADIX) + TOKEN64_RADIX) % TOKEN64_RADIX)]
  const [origL, origR] = feistelModDecrypt(keyBuf, domain, left, right, mod)
  return `${prefix}${encodeBase(origL, halfLen, TOKEN64_ALPHABET, TOKEN64_RADIX)}${encodeBase(
    origR,
    halfLen,
    TOKEN64_ALPHABET,
    TOKEN64_RADIX,
  )}${origTail}`
}

/** Forward-map a canonical/client `tool_use.id` into the target account's ID space. */
export function mapToolUseIdForAccount(toolIdSeed, toolId) {
  return transformToolUseId(toolIdSeed, toolId, 'encrypt')
}

/** Reverse-map an upstream account's `tool_use.id` back into canonical/client ID space. */
export function unmapToolUseIdFromAccount(toolIdSeed, upstreamToolId) {
  return transformToolUseId(toolIdSeed, upstreamToolId, 'decrypt')
}

function rewriteContentBlocks(blocks, fn) {
  if (!Array.isArray(blocks)) return
  for (const block of blocks) {
    if (!block || typeof block !== 'object') continue
    const type = block.type
    if (type === 'thinking' || type === 'redacted_thinking') continue

    if (USE_BLOCK_TYPES.has(type) && typeof block.id === 'string') {
      block.id = fn(block.id)
    }
    if (RESULT_BLOCK_TYPES.has(type) && typeof block.tool_use_id === 'string') {
      block.tool_use_id = fn(block.tool_use_id)
    }
    if (typeof block.parent_tool_use_id === 'string') {
      block.parent_tool_use_id = fn(block.parent_tool_use_id)
    }
    if (Array.isArray(block.content)) {
      rewriteContentBlocks(block.content, fn)
    }
  }
}

/**
 * Rewrite all `tool_use.id` and `tool_result.tool_use_id` references inside an
 * inbound Anthropic request `body` into the target account's Feistel space.
 * Never touches `thinking` or `redacted_thinking` blocks.
 */
export function rewriteRequestToolIds(body, toolIdSeed) {
  if (!body || typeof body !== 'object' || !toolIdSeed) return body
  if (Array.isArray(body.messages)) {
    const fn = (id) => mapToolUseIdForAccount(toolIdSeed, id)
    for (const msg of body.messages) {
      if (!msg || typeof msg !== 'object') continue
      if (typeof msg.parent_tool_use_id === 'string') {
        msg.parent_tool_use_id = fn(msg.parent_tool_use_id)
      }
      if (Array.isArray(msg.content)) {
        rewriteContentBlocks(msg.content, fn)
      }
    }
  }
  return body
}

/**
 * Reverse-map all `tool_use.id` (and nested `tool_use_id`) fields on an outbound
 * Anthropic message object or individual content block back to client ID space.
 * Never touches `thinking` or `redacted_thinking` blocks.
 */
export function rewriteResponseToolIds(messageObj, toolIdSeed) {
  if (!messageObj || typeof messageObj !== 'object' || !toolIdSeed) return messageObj
  const fn = (id) => unmapToolUseIdFromAccount(toolIdSeed, id)
  if (messageObj.type === 'thinking' || messageObj.type === 'redacted_thinking') {
    return messageObj
  }
  if (USE_BLOCK_TYPES.has(messageObj.type) && typeof messageObj.id === 'string') {
    messageObj.id = fn(messageObj.id)
  }
  if (RESULT_BLOCK_TYPES.has(messageObj.type) && typeof messageObj.tool_use_id === 'string') {
    messageObj.tool_use_id = fn(messageObj.tool_use_id)
  }
  if (Array.isArray(messageObj.content)) {
    rewriteContentBlocks(messageObj.content, fn)
  }
  return messageObj
}

/**
 * Deterministically derive an account-and-slot-isolated lowercase RFC 4122 UUIDv4
 * for `X-Claude-Code-Session-Id` / `metadata.user_id.session_id`.
 *
 * Same `(sessionIdSeed, clientSessionId, vmId, slotEpoch)` yields an identical
 * UUIDv4 across turns on the same slot; switching slots, changing accounts, or
 * incrementing `slotEpoch` produces a completely uncorrelated UUIDv4.
 */
export function deriveAccountSlotSessionId({ sessionIdSeed, clientSessionId, vmId, slotEpoch = 0 } = {}) {
  const keyBuf = seedBuffer(sessionIdSeed || 'kin-default-session-seed')
  const cleanClient = String(clientSessionId ?? '').trim() || 'anonymous-session'
  const cleanVm = String(vmId ?? '').trim() || 'default-vm'
  const epoch = Number.isFinite(Number(slotEpoch)) ? Math.trunc(Number(slotEpoch)) : 0

  const digest = crypto
    .createHmac('sha256', keyBuf)
    .update(`account-slot-session-v1|vm=${cleanVm}|epoch=${epoch}|client=${cleanClient}`)
    .digest()

  const bytes = Buffer.from(digest.subarray(0, 16))
  bytes[6] = (bytes[6] & 0x0f) | 0x40
  bytes[8] = (bytes[8] & 0x3f) | 0x80
  const hex = bytes.toString('hex')
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20, 32)}`
}
