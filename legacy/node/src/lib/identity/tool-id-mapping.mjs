/**
 * Unified per-account format-preserving 8-round Feistel anonymization for
 * Anthropic/OpenAI tool IDs (`toolu_01<22-base62>`, `srvtoolu_01*`, `mcptoolu_01*`,
 * `toolu_bdrk_*`, `toolu_vrtx_*`, `toolu_plugin_*`, `toolu_patch_*`, `toolu_*`,
 * `call_*`), bounded public-space tool-ID owner tracking, and deterministic
 * per-account-slot UUIDv4 session ID derivation.
 *
 * Algebraic invariants:
 *   - `mapToolUseIdForAccount(seed, unmapToolUseIdFromAccount(seed, id)) === id`
 *   - `unmapToolUseIdFromAccount(seed, mapToolUseIdForAccount(seed, id)) === id`
 *   - `mapToolUseIdForAccount(seedB, unmapToolUseIdFromAccount(seedA, idA)) !== idA`
 */
import crypto from 'node:crypto'

const BASE62_ALPHABET = '0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz'
const BASE62_MAP = new Map(Array.from(BASE62_ALPHABET, (ch, idx) => [ch, BigInt(idx)]))
const BASE62_RADIX = 62n
const BASE62_HALF_LEN = 11
const BASE62_HALF_MOD = BASE62_RADIX ** BigInt(BASE62_HALF_LEN)
const BASE62_TAIL_MOD = 62n

const FEISTEL_ROUNDS = 8
const STANDARD_TOOLU_RE = /^((?:srv|mcp)?toolu_01)([0-9A-Za-z]{22})$/
const FALLBACK_TOOLU_RE =
  /^(toolu_01|srvtoolu_01|mcptoolu_01|toolu_bdrk_|toolu_vrtx_|toolu_plugin_|toolu_patch_|srvtoolu_|mcptoolu_|toolu_|call_)([0-9A-Za-z_-]{4,128})$/

export const USE_BLOCK_TYPES = Object.freeze(new Set(['tool_use', 'server_tool_use', 'mcp_tool_use']))

export const RESULT_BLOCK_TYPES = Object.freeze(
  new Set([
    'tool_result',
    'mcp_tool_result',
    'web_search_tool_result',
    'web_fetch_tool_result',
    'tool_search_tool_result',
    'code_execution_tool_result',
    'bash_code_execution_tool_result',
    'text_editor_code_execution_tool_result',
    'advisor_tool_result',
  ]),
)

const KEY_CACHE_MAX = 2048
const seedBufferCache = new Map()
const hkdfKeyCache = new Map()

function cacheSet(cache, key, val) {
  if (cache.size >= KEY_CACHE_MAX) {
    const oldest = cache.keys().next().value
    cache.delete(oldest)
  }
  cache.set(key, val)
  return val
}

function resolveDefaultPepper(cfg = null) {
  const fromEnv = String(process.env.KIN_MACHINE_PROFILE_PEPPER ?? '').trim()
  if (fromEnv) return fromEnv
  const fromCfg = String(cfg?.security?.dbSecret ?? '').trim()
  if (fromCfg) return fromCfg
  const dbEnv = String(process.env.VM2API_DB_SECRET ?? '').trim()
  if (dbEnv) return dbEnv
  return 'kin-tool-id-default-pepper-v1'
}

/**
 * Derive a deterministic 64-char hex tool-ID Feistel seed from `slotProfile.tool_id_seed`
 * when present, or via HKDF-SHA256 using `KIN_MACHINE_PROFILE_PEPPER || cfg?.security?.dbSecret`.
 */
export function resolveSlotToolIdSeed({
  slotProfile = null,
  accountUuid = '',
  accountId = '',
  vmId = '',
  cfg = null,
} = {}) {
  const profileSeed = String(slotProfile?.tool_id_seed ?? '').trim()
  if (profileSeed) return profileSeed

  const cleanAcct = String(accountUuid || accountId || '').trim()
  const cleanVm = String(vmId || '').trim()
  if (!cleanAcct && !cleanVm) return null

  const pepper = resolveDefaultPepper(cfg)
  const pepperDigest = crypto.createHash('sha256').update(pepper).digest('hex').slice(0, 16)
  const info = cleanAcct ? `acct:${cleanAcct}|vm:${cleanVm}` : `vm:${cleanVm}`
  const cacheKey = `${pepperDigest}\u0000${info}`
  const hit = hkdfKeyCache.get(cacheKey)
  if (hit) return hit

  const derived = Buffer.from(
    crypto.hkdfSync(
      'sha256',
      Buffer.from(pepper, 'utf8'),
      Buffer.from('kin-tool-id-seed-hkdf-v1', 'utf8'),
      Buffer.from(info, 'utf8'),
      32,
    ),
  ).toString('hex')
  return cacheSet(hkdfKeyCache, cacheKey, derived)
}

/**
 * Derive an account-isolated 32-byte key via HKDF-SHA256 (alias/helper over HKDF).
 */
export function deriveAccountToolIdKey(accountKey, secret = '') {
  const acct = String(accountKey || '').trim()
  if (!acct) return null
  const pepper = String(secret || '').trim() || resolveDefaultPepper(null)
  const pepperDigest = crypto.createHash('sha256').update(pepper).digest('hex').slice(0, 16)
  const cacheKey = `raw:${pepperDigest}\u0000acct:${acct}`
  const hit = hkdfKeyCache.get(cacheKey)
  if (hit) return Buffer.from(hit, 'hex')
  const buf = Buffer.from(
    crypto.hkdfSync(
      'sha256',
      Buffer.from(pepper, 'utf8'),
      Buffer.from('kin-tool-id-seed-hkdf-v1', 'utf8'),
      Buffer.from(`acct:${acct}`, 'utf8'),
      32,
    ),
  )
  cacheSet(hkdfKeyCache, cacheKey, buf.toString('hex'))
  return buf
}

function seedBuffer(seed) {
  if (!seed) return null
  if (Buffer.isBuffer(seed)) return seed.length === 32 ? seed : crypto.createHash('sha256').update(seed).digest()
  if (seed instanceof Uint8Array) {
    const buf = Buffer.from(seed)
    return buf.length === 32 ? buf : crypto.createHash('sha256').update(buf).digest()
  }
  const clean = String(seed ?? '').trim()
  if (!clean) return null
  const hit = seedBufferCache.get(clean)
  if (hit) return hit
  const buf = /^[0-9a-fA-F]{64}$/.test(clean)
    ? Buffer.from(clean, 'hex')
    : crypto.createHash('sha256').update(`kin-tool-seed-v1:${clean}`).digest()
  return cacheSet(seedBufferCache, clean, buf)
}

function decodeBase62Digits(str) {
  let acc = 0n
  for (let i = 0; i < str.length; i++) {
    const digit = BASE62_MAP.get(str[i])
    if (digit === undefined) return null
    acc = acc * BASE62_RADIX + digit
  }
  return acc
}

function decodeDigitsArray(digits, start, len) {
  let acc = 0n
  for (let i = 0; i < len; i++) {
    acc = acc * BASE62_RADIX + digits[start + i]
  }
  return acc
}

function encodeBase62BigInt(num, len) {
  const chars = new Array(len)
  let cur = num
  for (let i = len - 1; i >= 0; i--) {
    chars[i] = BASE62_ALPHABET[Number(cur % BASE62_RADIX)]
    cur /= BASE62_RADIX
  }
  return chars.join('')
}

function encodeDigitsToArray(num, len) {
  const out = new Array(len)
  let cur = num
  for (let i = len - 1; i >= 0; i--) {
    out[i] = Number(cur % BASE62_RADIX)
    cur /= BASE62_RADIX
  }
  return out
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

function parseFallbackToolId(rawId) {
  const fbMatch = FALLBACK_TOOLU_RE.exec(rawId)
  if (!fbMatch) return null
  const prefix = fbMatch[1]
  const body = fbMatch[2]
  const chars = Array.from(body)
  const positions = []
  const digits = []
  for (let i = 0; i < chars.length; i++) {
    const digit = BASE62_MAP.get(chars[i])
    if (digit !== undefined) {
      positions.push(i)
      digits.push(digit)
    }
  }
  // Skip short synthetic test IDs (< 8 alphanumeric digits in body)
  if (digits.length < 8) return null
  return {
    prefix,
    chars,
    positions,
    digits,
    hasPunctuation: positions.length !== chars.length,
  }
}

export function isPermutableToolId(rawId) {
  if (typeof rawId !== 'string' || !rawId || rawId.length > 160) return false
  return STANDARD_TOOLU_RE.test(rawId) || parseFallbackToolId(rawId) !== null
}

function transformToolUseId(toolIdSeed, rawId, direction) {
  if (typeof rawId !== 'string' || !rawId) return rawId
  const keyBuf = seedBuffer(toolIdSeed)
  if (!keyBuf) return rawId

  const stdMatch = STANDARD_TOOLU_RE.exec(rawId)
  if (stdMatch) {
    const prefix = stdMatch[1]
    const payload = stdMatch[2]
    const left = decodeBase62Digits(payload.slice(0, BASE62_HALF_LEN))
    const right = decodeBase62Digits(payload.slice(BASE62_HALF_LEN))
    if (left === null || right === null) return rawId
    const domain = `toolu01-b62-v1|${prefix}`
    const [outL, outR] =
      direction === 'encrypt'
        ? feistelModEncrypt(keyBuf, domain, left, right, BASE62_HALF_MOD)
        : feistelModDecrypt(keyBuf, domain, left, right, BASE62_HALF_MOD)
    return `${prefix}${encodeBase62BigInt(outL, BASE62_HALF_LEN)}${encodeBase62BigInt(outR, BASE62_HALF_LEN)}`
  }

  const parsed = parseFallbackToolId(rawId)
  if (!parsed) return rawId

  const { prefix, chars, positions, digits, hasPunctuation } = parsed
  const n = digits.length
  const halfLen = Math.floor(n / 2)
  const hasOddTail = n % 2 === 1
  const mod = BASE62_RADIX ** BigInt(halfLen)
  const posTag = hasPunctuation ? `p=${positions.join(',')}` : 'dense'
  const domain = `toolu-b62-fb-v1|${prefix}|n=${n}|${posTag}`

  const left = decodeDigitsArray(digits, 0, halfLen)
  const right = decodeDigitsArray(digits, halfLen, halfLen)

  if (!hasOddTail) {
    // Cycle-walk away from the standard `(srv|mcp)?toolu_01<22-base62>` namespace
    // so non-standard `toolu_` 24-char IDs cannot collide with standard `toolu_01` IDs.
    let curL = left
    let curR = right
    let candidate = ''
    do {
      ;[curL, curR] =
        direction === 'encrypt'
          ? feistelModEncrypt(keyBuf, domain, curL, curR, mod)
          : feistelModDecrypt(keyBuf, domain, curL, curR, mod)
      const outDigits = [...encodeDigitsToArray(curL, halfLen), ...encodeDigitsToArray(curR, halfLen)]
      const outChars = chars.slice()
      for (let i = 0; i < n; i++) outChars[positions[i]] = BASE62_ALPHABET[outDigits[i]]
      candidate = prefix + outChars.join('')
    } while (!hasPunctuation && n === 24 && STANDARD_TOOLU_RE.test(candidate))
    return candidate
  }

  const tailVal = digits[n - 1]
  let outL
  let outR
  let outTail
  if (direction === 'encrypt') {
    ;[outL, outR] = feistelModEncrypt(keyBuf, domain, left, right, mod)
    const shift = roundPrf(keyBuf, `${domain}|tail`, 0, outL * mod + outR, BASE62_TAIL_MOD)
    outTail = Number((tailVal + shift) % BASE62_TAIL_MOD)
  } else {
    const shift = roundPrf(keyBuf, `${domain}|tail`, 0, left * mod + right, BASE62_TAIL_MOD)
    outTail = Number((((tailVal - shift) % BASE62_TAIL_MOD) + BASE62_TAIL_MOD) % BASE62_TAIL_MOD)
    ;[outL, outR] = feistelModDecrypt(keyBuf, domain, left, right, mod)
  }

  const outDigits = [...encodeDigitsToArray(outL, halfLen), ...encodeDigitsToArray(outR, halfLen), outTail]
  const outChars = chars.slice()
  for (let i = 0; i < n; i++) outChars[positions[i]] = BASE62_ALPHABET[outDigits[i]]
  return prefix + outChars.join('')
}

/** Forward-map a canonical/public `tool_use.id` into the target account's ID space. */
export function mapToolUseIdForAccount(toolIdSeed, toolId) {
  return transformToolUseId(toolIdSeed, toolId, 'encrypt')
}

/** Reverse-map an upstream account's `tool_use.id` back into canonical/public ID space. */
export function unmapToolUseIdFromAccount(toolIdSeed, upstreamToolId) {
  return transformToolUseId(toolIdSeed, upstreamToolId, 'decrypt')
}

/** Compatibility argument order aliases delegating to the single 8-round Feistel core. */
export function encodeToolIdForAccount(rawId, toolIdSeed) {
  return mapToolUseIdForAccount(toolIdSeed, rawId)
}

export function decodeToolIdFromAccount(upstreamToolId, toolIdSeed) {
  return unmapToolUseIdFromAccount(toolIdSeed, upstreamToolId)
}

export function isToolUseBlock(block) {
  return block != null && typeof block === 'object' && USE_BLOCK_TYPES.has(block.type)
}

function rewriteIdArray(arr, fn, { mutate = false } = {}) {
  if (!Array.isArray(arr)) return { value: arr, changed: false }
  let changed = false
  const out = mutate ? arr : arr.slice()
  for (let i = 0; i < arr.length; i++) {
    const id = arr[i]
    if (typeof id !== 'string') continue
    const mapped = fn(id)
    if (mapped !== id) {
      out[i] = mapped
      changed = true
    }
  }
  return { value: changed || mutate ? out : arr, changed }
}

function rewriteClassifierContext(ctx, fn, { mutate = false } = {}) {
  if (!ctx || typeof ctx !== 'object' || !Array.isArray(ctx.prior_turn_context)) {
    return { value: ctx, changed: false }
  }
  let changed = false
  const nextPrior = mutate ? ctx.prior_turn_context : ctx.prior_turn_context.slice()
  for (let i = 0; i < ctx.prior_turn_context.length; i++) {
    const turn = ctx.prior_turn_context[i]
    if (!turn || typeof turn !== 'object' || !Array.isArray(turn.tool_use_ids)) continue
    const res = rewriteIdArray(turn.tool_use_ids, fn, { mutate })
    if (res.changed) {
      changed = true
      if (mutate) turn.tool_use_ids = res.value
      else nextPrior[i] = { ...turn, tool_use_ids: res.value }
    }
  }
  if (!changed) return { value: ctx, changed: false }
  if (mutate) return { value: ctx, changed: true }
  return { value: { ...ctx, prior_turn_context: nextPrior }, changed: true }
}

function rewriteGuardObject(guard, fn, { mutate = false } = {}) {
  if (!guard || typeof guard !== 'object') return { value: guard, changed: false }
  let changed = false
  let next = guard
  const ensure = () => {
    if (!mutate && next === guard) next = { ...guard }
    changed = true
    return next
  }
  if (Array.isArray(guard.tool_use_ids)) {
    const ids = rewriteIdArray(guard.tool_use_ids, fn, { mutate })
    if (ids.changed) ensure().tool_use_ids = ids.value
  }
  if (guard.classifier_context) {
    const ctx = rewriteClassifierContext(guard.classifier_context, fn, { mutate })
    if (ctx.changed) ensure().classifier_context = ctx.value
  }
  return { value: changed ? next : guard, changed }
}

function rewriteSafeguardResultsArray(safeguardResults, fn, { mutate = false } = {}) {
  if (!Array.isArray(safeguardResults)) return { value: safeguardResults, changed: false }
  let changed = false
  const out = mutate ? safeguardResults : safeguardResults.slice()
  for (let i = 0; i < safeguardResults.length; i++) {
    const entry = safeguardResults[i]
    if (!entry || typeof entry !== 'object') continue
    let entryChanged = false
    let nextEntry = entry
    const ensureEntry = () => {
      if (!mutate && nextEntry === entry) nextEntry = { ...entry }
      entryChanged = true
      return nextEntry
    }

    if (Array.isArray(entry.tool_use_ids)) {
      const ids = rewriteIdArray(entry.tool_use_ids, fn, { mutate })
      if (ids.changed) ensureEntry().tool_use_ids = ids.value
    }

    const toolUses = entry.status?.tool_uses
    if (toolUses && typeof toolUses === 'object' && !Array.isArray(toolUses)) {
      let mapChanged = false
      const nextToolUses = {}
      for (const [rawId, verdict] of Object.entries(toolUses)) {
        const mapped = fn(rawId)
        if (mapped !== rawId) mapChanged = true
        nextToolUses[mapped] = verdict
      }
      if (mapChanged) {
        if (mutate) {
          entry.status.tool_uses = nextToolUses
        } else {
          ensureEntry().status = { ...entry.status, tool_uses: nextToolUses }
        }
        entryChanged = true
      }
    }

    if (entryChanged) {
      changed = true
      if (!mutate) out[i] = nextEntry
    }
  }
  return { value: changed || mutate ? out : safeguardResults, changed }
}

/**
 * Rewrite tool IDs across `guard.tool_use_ids`, `guard.classifier_context.prior_turn_context[].tool_use_ids`,
 * `safeguards[]`, and `safeguard_results[].status.tool_uses` map keys.
 */
export function rewriteSafeguardToolIds(body, toolIdSeed, direction = 'encrypt', { mutate = false } = {}) {
  if (!body || typeof body !== 'object') return body
  const keyBuf = seedBuffer(toolIdSeed)
  if (!keyBuf) return body
  const fn =
    direction === 'decrypt' || direction === 'decode'
      ? (id) => transformToolUseId(keyBuf, id, 'decrypt')
      : (id) => transformToolUseId(keyBuf, id, 'encrypt')

  let changed = false
  let next = body
  const ensure = () => {
    if (!mutate && next === body) next = { ...body }
    changed = true
    return next
  }

  if (body.guard && typeof body.guard === 'object') {
    const res = rewriteGuardObject(body.guard, fn, { mutate })
    if (res.changed) ensure().guard = res.value
  }

  if (Array.isArray(body.safeguards)) {
    let arrChanged = false
    const nextArr = mutate ? body.safeguards : body.safeguards.slice()
    for (let i = 0; i < body.safeguards.length; i++) {
      const res = rewriteGuardObject(body.safeguards[i], fn, { mutate })
      if (res.changed) {
        arrChanged = true
        if (!mutate) nextArr[i] = res.value
      }
    }
    if (arrChanged) ensure().safeguards = nextArr
  }

  if (Array.isArray(body.safeguard_results)) {
    const res = rewriteSafeguardResultsArray(body.safeguard_results, fn, { mutate })
    if (res.changed) ensure().safeguard_results = res.value
  }

  if (body.delta && Array.isArray(body.delta.safeguard_results)) {
    const res = rewriteSafeguardResultsArray(body.delta.safeguard_results, fn, { mutate })
    if (res.changed) {
      if (mutate) body.delta.safeguard_results = res.value
      else ensure().delta = { ...body.delta, safeguard_results: res.value }
    }
  }

  return changed || mutate ? next : body
}

function rewriteContentBlocksMutate(blocks, fn) {
  if (!Array.isArray(blocks)) return
  for (const block of blocks) {
    if (!block || typeof block !== 'object') continue
    const type = block.type
    if (type === 'thinking' || type === 'redacted_thinking') continue

    if (USE_BLOCK_TYPES.has(type) && typeof block.id === 'string') {
      block.id = fn(block.id)
    }
    if (typeof block.tool_use_id === 'string') {
      block.tool_use_id = fn(block.tool_use_id)
    }
    if (typeof block.parent_tool_use_id === 'string') {
      block.parent_tool_use_id = fn(block.parent_tool_use_id)
    }
    if (Array.isArray(block.content)) {
      rewriteContentBlocksMutate(block.content, fn)
    }
  }
}

function rewriteContentBlocksCow(blocks, fn) {
  if (!Array.isArray(blocks)) return { value: blocks, changed: false }
  let changed = false
  const out = blocks.slice()
  for (let i = 0; i < blocks.length; i++) {
    const block = blocks[i]
    if (!block || typeof block !== 'object') continue
    const type = block.type
    if (type === 'thinking' || type === 'redacted_thinking') continue

    let nextBlock = block
    let blockChanged = false
    const ensure = () => {
      if (nextBlock === block) nextBlock = { ...block }
      blockChanged = true
      return nextBlock
    }

    if (USE_BLOCK_TYPES.has(type) && typeof block.id === 'string') {
      const mapped = fn(block.id)
      if (mapped !== block.id) ensure().id = mapped
    }
    if (
      (RESULT_BLOCK_TYPES.has(type) || typeof block.tool_use_id === 'string') &&
      typeof block.tool_use_id === 'string'
    ) {
      const mapped = fn(block.tool_use_id)
      if (mapped !== block.tool_use_id) ensure().tool_use_id = mapped
    }
    if (typeof block.parent_tool_use_id === 'string') {
      const mapped = fn(block.parent_tool_use_id)
      if (mapped !== block.parent_tool_use_id) ensure().parent_tool_use_id = mapped
    }
    if (Array.isArray(block.content)) {
      const nested = rewriteContentBlocksCow(block.content, fn)
      if (nested.changed) ensure().content = nested.value
    }
    if (blockChanged) {
      out[i] = nextBlock
      changed = true
    }
  }
  return { value: changed ? out : blocks, changed }
}

/**
 * Rewrite all `tool_use.id`, `tool_result.tool_use_id`, `parent_tool_use_id`, and
 * safeguard references inside an Anthropic request `body` into the target account's
 * Feistel space. Never touches `thinking` or `redacted_thinking` blocks.
 */
export function rewriteRequestToolIds(body, toolIdSeed) {
  if (!body || typeof body !== 'object') return body
  const keyBuf = seedBuffer(toolIdSeed)
  if (!keyBuf) return body
  const fn = (id) => transformToolUseId(keyBuf, id, 'encrypt')
  if (Array.isArray(body.messages)) {
    for (const msg of body.messages) {
      if (!msg || typeof msg !== 'object') continue
      if (typeof msg.parent_tool_use_id === 'string') {
        msg.parent_tool_use_id = fn(msg.parent_tool_use_id)
      }
      if (Array.isArray(msg.content)) {
        rewriteContentBlocksMutate(msg.content, fn)
      }
    }
  }
  rewriteSafeguardToolIds(body, keyBuf, 'encrypt', { mutate: true })
  return body
}

/**
 * Reverse-map all `tool_use.id`, `tool_use_id`, `parent_tool_use_id`, and
 * `safeguard_results` fields on an Anthropic message object or individual block.
 * Never touches `thinking` or `redacted_thinking` blocks.
 */
export function rewriteResponseToolIds(messageObj, toolIdSeed) {
  if (!messageObj || typeof messageObj !== 'object') return messageObj
  const keyBuf = seedBuffer(toolIdSeed)
  if (!keyBuf) return messageObj
  const fn = (id) => transformToolUseId(keyBuf, id, 'decrypt')
  if (messageObj.type === 'thinking' || messageObj.type === 'redacted_thinking') {
    return messageObj
  }
  if (USE_BLOCK_TYPES.has(messageObj.type) && typeof messageObj.id === 'string') {
    messageObj.id = fn(messageObj.id)
  }
  if (
    (RESULT_BLOCK_TYPES.has(messageObj.type) || typeof messageObj.tool_use_id === 'string') &&
    typeof messageObj.tool_use_id === 'string'
  ) {
    messageObj.tool_use_id = fn(messageObj.tool_use_id)
  }
  if (typeof messageObj.parent_tool_use_id === 'string') {
    messageObj.parent_tool_use_id = fn(messageObj.parent_tool_use_id)
  }
  if (Array.isArray(messageObj.content)) {
    rewriteContentBlocksMutate(messageObj.content, fn)
  }
  rewriteSafeguardToolIds(messageObj, keyBuf, 'decrypt', { mutate: true })
  return messageObj
}

/**
 * Copy-on-write reverse mapping of a single SSE `data:` line back to public/client ID space.
 * Restores `content_block_start` (`block.id`, `block.tool_use_id`, `block.parent_tool_use_id`),
 * `message_start` content blocks, and `message_delta.safeguard_results`.
 */
export function restoreToolIdsInSSELine(line, toolIdSeed) {
  const keyBuf = seedBuffer(toolIdSeed)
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

  const fn = (id) => transformToolUseId(keyBuf, id, 'decrypt')
  let changed = false

  if (typeof payload.parent_tool_use_id === 'string') {
    const decoded = fn(payload.parent_tool_use_id)
    if (decoded !== payload.parent_tool_use_id) {
      payload = { ...payload, parent_tool_use_id: decoded }
      changed = true
    }
  }

  if (payload.type === 'content_block_start' && payload.content_block && typeof payload.content_block === 'object') {
    const cb = payload.content_block
    if (cb.type !== 'thinking' && cb.type !== 'redacted_thinking') {
      let nextCb = cb
      let cbChanged = false
      const ensureCb = () => {
        if (nextCb === cb) nextCb = { ...cb }
        cbChanged = true
        return nextCb
      }
      if (USE_BLOCK_TYPES.has(cb.type) && typeof cb.id === 'string') {
        const decoded = fn(cb.id)
        if (decoded !== cb.id) ensureCb().id = decoded
      }
      if (typeof cb.tool_use_id === 'string') {
        const decoded = fn(cb.tool_use_id)
        if (decoded !== cb.tool_use_id) ensureCb().tool_use_id = decoded
      }
      if (typeof cb.parent_tool_use_id === 'string') {
        const decoded = fn(cb.parent_tool_use_id)
        if (decoded !== cb.parent_tool_use_id) ensureCb().parent_tool_use_id = decoded
      }
      if (Array.isArray(cb.content)) {
        const nested = rewriteContentBlocksCow(cb.content, fn)
        if (nested.changed) ensureCb().content = nested.value
      }
      if (cbChanged) {
        payload = { ...payload, content_block: nextCb }
        changed = true
      }
    }
  } else if (payload.type === 'message_delta' && payload.delta?.safeguard_results) {
    const sr = rewriteSafeguardResultsArray(payload.delta.safeguard_results, fn, { mutate: false })
    if (sr.changed) {
      payload = { ...payload, delta: { ...payload.delta, safeguard_results: sr.value } }
      changed = true
    }
  } else if (payload.type === 'message_start' && payload.message && typeof payload.message === 'object') {
    let nextMsg = payload.message
    let msgChanged = false
    if (typeof payload.message.parent_tool_use_id === 'string') {
      const decoded = fn(payload.message.parent_tool_use_id)
      if (decoded !== payload.message.parent_tool_use_id) {
        nextMsg = { ...nextMsg, parent_tool_use_id: decoded }
        msgChanged = true
      }
    }
    if (Array.isArray(payload.message.content)) {
      const cb = rewriteContentBlocksCow(payload.message.content, fn)
      if (cb.changed) {
        nextMsg = { ...nextMsg, content: cb.value }
        msgChanged = true
      }
    }
    if (msgChanged) {
      payload = { ...payload, message: nextMsg }
      changed = true
    }
  }

  if (!changed) return line
  const space = str.slice(dataPos + 5).startsWith(' ') ? ' ' : ''
  return `${prefix}${space}${JSON.stringify(payload)}${trailingNewline}`
}

/**
 * Copy-on-write reverse mapping of an assembled Anthropic message back to public ID space.
 */
export function restoreToolIdsInMessage(response, toolIdSeed) {
  const keyBuf = seedBuffer(toolIdSeed)
  if (!keyBuf || !response || typeof response !== 'object') return response
  const fn = (id) => transformToolUseId(keyBuf, id, 'decrypt')
  let changed = false
  let out = response

  const ensureOut = () => {
    if (!changed) {
      out = { ...response }
      changed = true
    }
    return out
  }

  if (typeof response.parent_tool_use_id === 'string') {
    const decoded = fn(response.parent_tool_use_id)
    if (decoded !== response.parent_tool_use_id) ensureOut().parent_tool_use_id = decoded
  }

  const topBlocks = rewriteContentBlocksCow(response.content, fn)
  if (topBlocks.changed) ensureOut().content = topBlocks.value

  if (response.message && typeof response.message === 'object') {
    let nextMsg = response.message
    let msgChanged = false
    if (typeof response.message.parent_tool_use_id === 'string') {
      const decoded = fn(response.message.parent_tool_use_id)
      if (decoded !== response.message.parent_tool_use_id) {
        nextMsg = { ...nextMsg, parent_tool_use_id: decoded }
        msgChanged = true
      }
    }
    const nested = rewriteContentBlocksCow(response.message.content, fn)
    if (nested.changed) {
      nextMsg = { ...nextMsg, content: nested.value }
      msgChanged = true
    }
    if (msgChanged) ensureOut().message = nextMsg
  }

  const sgUpdated = rewriteSafeguardToolIds(out, keyBuf, 'decrypt', { mutate: false })
  if (sgUpdated !== out) {
    out = sgUpdated
    changed = true
  }

  return out
}

/**
 * Bounded LRU tracking which upstream account originally minted a public `toolu_*` ID.
 * Detects cross-account tool replay even after sticky binding expiry or manual deletion.
 */
export function createToolIdOwnerTracker({ maxEntries = 8192 } = {}) {
  const owners = new Map()

  function recordId(id, accountId) {
    if (typeof id !== 'string' || !id || !accountId) return
    if (!isPermutableToolId(id)) return
    owners.delete(id)
    owners.set(id, String(accountId))
    while (owners.size > maxEntries) {
      const oldest = owners.keys().next().value
      owners.delete(oldest)
    }
  }

  function recordBlocks(blocks, accountId) {
    if (!Array.isArray(blocks)) return
    for (const block of blocks) {
      if (!block || typeof block !== 'object') continue
      if (isToolUseBlock(block) && typeof block.id === 'string') {
        recordId(block.id, accountId)
      }
      if (Array.isArray(block.content)) {
        recordBlocks(block.content, accountId)
      }
    }
  }

  function recordMessage(message, accountId) {
    const acct = String(accountId || '').trim()
    if (!acct || !message || typeof message !== 'object') return
    if (Array.isArray(message.content)) recordBlocks(message.content, acct)
    if (Array.isArray(message.message?.content)) recordBlocks(message.message.content, acct)
  }

  function recordSSELine(line, accountId) {
    const acct = String(accountId || '').trim()
    if (!acct || typeof line !== 'string' || !line.includes('data:')) return
    if (
      !line.includes('toolu_') &&
      !line.includes('srvtoolu_') &&
      !line.includes('mcptoolu_') &&
      !line.includes('call_')
    ) {
      return
    }
    const idx = line.indexOf('data:')
    try {
      const payload = JSON.parse(line.slice(idx + 5).trim())
      if (payload?.type === 'content_block_start' && isToolUseBlock(payload.content_block)) {
        recordId(payload.content_block.id, acct)
      } else if (payload?.type === 'message_start' && Array.isArray(payload.message?.content)) {
        recordBlocks(payload.message.content, acct)
      }
    } catch {}
  }

  function checkBlocksForeign(blocks, acct) {
    if (!Array.isArray(blocks)) return false
    for (const block of blocks) {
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
      if (typeof block.parent_tool_use_id === 'string') {
        const owner = owners.get(block.parent_tool_use_id)
        if (owner && owner !== acct) return true
      }
      if (Array.isArray(block.content) && checkBlocksForeign(block.content, acct)) return true
    }
    return false
  }

  function hasForeignToolIds(body, targetAccountId) {
    const acct = String(targetAccountId || '').trim()
    if (!acct || !owners.size || !body || typeof body !== 'object') return false
    const messages = Array.isArray(body.messages) ? body.messages : []
    for (const msg of messages) {
      if (checkBlocksForeign(msg?.content, acct)) return true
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
