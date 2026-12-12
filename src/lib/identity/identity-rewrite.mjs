/**
 * Slot identity rewrite for the Go worker HTTP data plane.
 *
 *   device_id     → slot (VM) device
 *   account_uuid  → real OAuth account of the slot
 *   session_id    → rebuild (default): mint from inbound identity + epoch;
 *                   reuse sticky session_id while the VM is unchanged.
 *                   passthrough: official Claude Code keeps the caller
 *                   session; unofficial hashes the caller token. With no
 *                   caller session, derive a UUID from account + client +
 *                   first user identity text (first non-reminder block).
 *                   Never use a random UUID while any of those anchors exist. A sticky
 *                   row for the same VM reuses the id it already stored.
 *                   Outbound always has a session. Email never goes in
 *                   metadata.user_id (Anthropic 400 has_at).
 *
 * Client settings/env/identity fields are always dropped.
 * Pool sticky prefers metadata.user_id.device_id (parent + sub-agent family),
 * then session headers. Outbound session_id is still rewritten here and is
 * not the pool key.
 */
import crypto from 'node:crypto'
import { formatMetadataUserId } from './vm-identity.mjs'
import { deriveAccountSlotSessionId } from './tool-id-mapping.mjs'
import { xxh64 } from './xxh64.mjs'

export const IDENTITY_REPLACE = Object.freeze([
  'device_id',
  'account_uuid',
  'session_id',
  'authorization',
  'fingerprint',
  'settings',
])

export const CALLER_SESSION_HEADER_KEYS = Object.freeze([
  'x-claude-code-session-id',
  'x-session-id',
  'session-id',
  'session_id',
  'x-conversation-id',
  'conversation_id',
  'x-session-affinity',
  'x-opencode-session',
  'x-opencode-session-id',
  'thread-id',
])

export const CODEX_WINDOW_HEADER_KEY = 'x-codex-window-id'
const GEMINI_CLI_USER_ID_HEADER = 'x-gemini-api-privileged-user-id'

export const CALLER_SESSION_BODY_KEYS = Object.freeze([
  'prompt_cache_key',
  'conversation_id',
  'conversationId',
  'conversation',
  'session_id',
  'thread_id',
])

export const CLIENT_METADATA_SESSION_KEYS = Object.freeze([
  ...CALLER_SESSION_BODY_KEYS,
  ...CALLER_SESSION_HEADER_KEYS.filter((k) => !CALLER_SESSION_BODY_KEYS.includes(k)),
])

export const UNOFFICIAL_SESSION_SEED = 'kin-unofficial-session:'

/** Prefix so a stable seed cannot collide with an unofficial caller hash. */
export const STABLE_SESSION_SEED = 'kin-stable-session:'

/** Prefix so rebuild values cannot collide with unofficial / stable hashes. */
export const REBUILD_SESSION_SEED = 'kin-rebuild-session:'

/** Prefix so a sub-agent session cannot collide with any other derived id. */
export const AGENT_SESSION_SEED = 'kin-claude-code-agent:'

/** Prefix so legacy v1 multi-turn headless scheduler sessions stay isolated from other derived ids. */
export const SCHEDULER_SESSION_SEED = 'kin-scheduler-session:'

/** Prefix for unified v2 3-platform deterministic scheduler session derivation. */
export const SCHEDULER_SESSION_SEED_V2 = 'kin-scheduler-session:v2:'

/** Prefix for authenticated-principal scoping of caller-selected scheduler sessions. */
export const EXPLICIT_SCHEDULER_SESSION_SEED = 'kin-scheduler-explicit-session:v1:'

/** Prefix so purified parent session ids on a switched slot never link back to the previous slot. */
export const PURIFIED_PARENT_SESSION_SEED = 'kin-purified-parent-session:'

/** Precedence order for inbound machine_id headers (never forged from IP/UA). */
export const MACHINE_ID_HEADER_KEYS = Object.freeze(['x-machine-id', 'x-kin-machine-id', 'x-kin-device-id'])

/** Transient per-request trace/request headers that must never act as a session_id. */
export const EPHEMERAL_SESSION_HEADER_KEYS = new Set([
  'x-request-id',
  'x-client-request-id',
  'x-heyroute-ref',
  'x-trace-id',
  'traceparent',
  'tracestate',
  'x-correlation-id',
  'cf-ray',
  'x-amzn-trace-id',
  'x-b3-traceid',
])

export const SHORT_PROBE_MAX_CHARS = 64
const MAX_EXPLICIT_SESSION_CHARS = 255
const MAX_GEMINI_CLI_SCAN_BYTES = 512 * 1024
const NON_TEXT_BLOB_EDGE_BYTES = 4096

export function isEphemeralSessionHeader(key) {
  return EPHEMERAL_SESSION_HEADER_KEYS.has(
    String(key || '')
      .trim()
      .toLowerCase(),
  )
}

/** Reject empty values, ASCII control chars (< 0x20 or 0x7f), and values > 255 Unicode scalar chars. */
export function sanitizeExplicitSessionId(raw) {
  if (typeof raw !== 'string') return ''
  const trimmed = raw.trim()
  if (!trimmed) return ''
  let count = 0
  for (const ch of trimmed) {
    const code = ch.codePointAt(0)
    if (code < 0x20 || code === 0x7f) return ''
    count += 1
    if (count > MAX_EXPLICIT_SESSION_CHARS) return ''
  }
  return trimmed
}

/** Validate OpenAI Responses `previous_response_id` (`^resp_[A-Za-z0-9_-]{4,128}$`). */
export function isValidPreviousResponseId(raw) {
  const clean = sanitizeExplicitSessionId(raw)
  return /^resp_[A-Za-z0-9_-]{4,128}$/.test(clean)
}

/** Unwrap OpenAI Responses WebSocket envelopes (`{"type":"response.*","response":{...}}`). */
export function unwrapWsResponseEnvelope(body) {
  if (body && typeof body === 'object' && !Array.isArray(body)) {
    const t = typeof body.type === 'string' ? body.type.trim() : ''
    if (
      t.length > 9 &&
      t.slice(0, 9).toLowerCase() === 'response.' &&
      body.response &&
      typeof body.response === 'object' &&
      !Array.isArray(body.response)
    ) {
      return { effective: body.response, outer: body }
    }
  }
  return { effective: body, outer: null }
}

/** Lowercase model name with `new-api` virtual thinking suffixes stripped (matches Rust SSOT). */
export function canonicalModelForSession(raw) {
  let s = String(raw || '')
    .trim()
    .toLowerCase()
  if (!s) return ''
  for (let i = 0; i < 2; i++) {
    if (s.endsWith('-nothinking') && s.length > '-nothinking'.length) {
      s = s.slice(0, -'-nothinking'.length)
      continue
    }
    const idx = s.lastIndexOf('-thinking-')
    if (idx > 0) {
      const digits = s.slice(idx + '-thinking-'.length)
      if (digits.length > 0 && /^[0-9]+$/.test(digits)) {
        s = s.slice(0, idx)
        continue
      }
    }
    if (s.endsWith('-thinking') && s.length > '-thinking'.length) {
      s = s.slice(0, -'-thinking'.length)
      continue
    }
    break
  }
  return s
}

function xxh64Hex(input) {
  return xxh64(input, 0n).toString(16).padStart(16, '0')
}

function compareUtf8Keys(a, b) {
  return Buffer.compare(Buffer.from(a, 'utf8'), Buffer.from(b, 'utf8'))
}

function canonicalJsonString(val, { stripId = false, normalizeGeminiTools = false } = {}) {
  if (val === null || typeof val !== 'object') {
    if (typeof val === 'number' && Object.is(val, -0)) return '0'
    return JSON.stringify(val)
  }
  if (Array.isArray(val)) {
    return `[${val.map((item) => (item === undefined ? 'null' : canonicalJsonString(item, { stripId, normalizeGeminiTools }))).join(',')}]`
  }
  const hasCamelFnDecls = normalizeGeminiTools && Object.prototype.hasOwnProperty.call(val, 'functionDeclarations')
  const entries = []
  for (const [k, v] of Object.entries(val)) {
    if (v === undefined) continue
    if (k === 'cache_control' || (stripId && k === 'id')) continue
    const outKey =
      normalizeGeminiTools && !hasCamelFnDecls && k === 'function_declarations' ? 'functionDeclarations' : k
    entries.push([outKey, v])
  }
  entries.sort(([a], [b]) => compareUtf8Keys(a, b))
  return `{${entries.map(([k, v]) => `${JSON.stringify(k)}:${canonicalJsonString(v, { stripId, normalizeGeminiTools })}`).join(',')}}`
}

function isNonEmptyToolValue(val) {
  if (val == null || val === false) return false
  if (Array.isArray(val)) {
    return (
      val.length > 0 &&
      val.some((item) => !(item && typeof item === 'object' && !Array.isArray(item) && Object.keys(item).length === 0))
    )
  }
  if (typeof val === 'object') return Object.keys(val).length > 0
  return true
}

function bodyHasTools(body) {
  const { effective } = unwrapWsResponseEnvelope(body)
  if (!effective || typeof effective !== 'object') return false
  return isNonEmptyToolValue(effective.tools) || isNonEmptyToolValue(effective.functions)
}

/** Deterministic 16-hex `xxh64` fingerprint over inbound `tools` / `functions` (matches Rust SSOT). */
export function canonicalToolsFingerprint(body = {}) {
  const { effective } = unwrapWsResponseEnvelope(body)
  if (!effective || typeof effective !== 'object') return ''
  const source = isNonEmptyToolValue(effective.tools)
    ? effective.tools
    : isNonEmptyToolValue(effective.functions)
      ? effective.functions
      : null
  if (!source) return ''
  const canon = canonicalJsonString(source, { stripId: false, normalizeGeminiTools: true })
  if (!canon || canon === '[]' || canon === '{}') return ''
  return xxh64Hex(Buffer.from(canon, 'utf8'))
}

function hashBlobHex(mime, data) {
  const mimeBuf = Buffer.from(String(mime || ''), 'utf8')
  const dataBuf = Buffer.from(String(data || ''), 'utf8')
  const headerBuf = Buffer.from(`|${dataBuf.length}|`, 'utf8')
  if (dataBuf.length <= NON_TEXT_BLOB_EDGE_BYTES * 2) {
    return xxh64Hex(Buffer.concat([mimeBuf, headerBuf, dataBuf]))
  }
  return xxh64Hex(
    Buffer.concat([
      mimeBuf,
      headerBuf,
      dataBuf.subarray(0, NON_TEXT_BLOB_EDGE_BYTES),
      Buffer.from('|', 'utf8'),
      dataBuf.subarray(dataBuf.length - NON_TEXT_BLOB_EDGE_BYTES),
    ]),
  )
}

const SESSION_UA_PRODUCT = /([A-Za-z0-9._-]+)\/[A-Za-z0-9._-]+/g
const SESSION_UA_VERSION = /\bv?\d+(?:\.\d+){1,3}\b/g

/**
 * Product names only, sorted. CLI version bumps must not mint a new session.
 */
export function normalizeSessionUserAgent(raw) {
  const text = String(raw || '').trim()
  if (!text) return ''
  const products = []
  const seen = new Set()
  for (const match of text.matchAll(SESSION_UA_PRODUCT)) {
    const product = String(match[1] || '')
      .trim()
      .toLowerCase()
    if (!product || seen.has(product)) continue
    seen.add(product)
    products.push(product)
  }
  if (!products.length) {
    return text.toLowerCase().replace(SESSION_UA_VERSION, '').replace(/\s+/g, ' ').trim()
  }
  products.sort()
  return products.join('+')
}

/** IP + normalized UA + API key. Separates clients that share a first message. */
export function sessionContextDiscriminator({ clientIp = '', userAgent = '', apiKeyId = '' } = {}) {
  const ip = String(clientIp || '').trim()
  const ua = normalizeSessionUserAgent(userAgent)
  const key = apiKeyId == null || apiKeyId === '' ? '' : String(apiKeyId).trim()
  return `${ip}:${ua}:${key}`
}

const SYSTEM_REMINDER_PREFIX = '<system-reminder'
const SYSTEM_REMINDER_CLOSE_PREFIX = '</system-reminder'
const INJECTED_WRAPPER_TAGS = Object.freeze([
  ['<environment_context>', '</environment_context>'],
  ['<permissions instructions>', '</permissions instructions>'],
  ['<collaboration_mode>', '</collaboration_mode>'],
  ['<user_instructions>', '</user_instructions>'],
  ['<instructions>', '</instructions>'],
  ['<task-memory>', '</task-memory>'],
])
const BILLING_HEADER_LINE_MULTILINE_RE = /^[ \t]*x-anthropic-billing-header[ \t]*:[^\r\n]*$/gim
const DYNAMIC_DATE_LINE_RE =
  /^[ \t]*(?:today'?s\s+date\s+is|current\s+(?:local\s+)?(?:date|time)|the\s+current\s+(?:local\s+)?(?:date|time)(?:\s+is)?)\s*[:-]?[^\r\n]*$/gim
const ISO_TIMESTAMP_RE = /\b\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?\b/g
const ISO_DATE_RE = /\b\d{4}-\d{2}-\d{2}\b/g

function isAsciiWs(ch) {
  return ch === ' ' || ch === '\t' || ch === '\n' || ch === '\r' || ch === '\f'
}

function matchSystemReminderOpen(s, offset) {
  if (s.length - offset <= SYSTEM_REMINDER_PREFIX.length) return null
  if (s.slice(offset, offset + SYSTEM_REMINDER_PREFIX.length).toLowerCase() !== SYSTEM_REMINDER_PREFIX) return null
  const restStart = offset + SYSTEM_REMINDER_PREFIX.length
  const first = s[restStart]
  if (first === '>') return { len: SYSTEM_REMINDER_PREFIX.length + 1, id: null }
  if (!isAsciiWs(first)) return null
  let gtPos = -1
  for (let i = restStart; i < s.length; i++) {
    const ch = s[i]
    if (ch === '>') {
      gtPos = i
      break
    }
    if (ch === '<' || ch === '\n' || ch === '\r') return null
  }
  if (gtPos < 0) return null
  const len = gtPos - offset + 1
  const attrs = s.slice(restStart, gtPos).trim()
  if (attrs.length >= 5 && attrs.slice(0, 4).toLowerCase() === 'id="') {
    const quotePos = attrs.indexOf('"', 4)
    if (quotePos > 4) {
      const id = attrs.slice(4, quotePos)
      const trailing = attrs.slice(quotePos + 1).trim()
      if (!trailing && id.length >= 16 && id.length <= 32 && /^[0-9a-fA-F]+$/.test(id)) {
        return { len, id }
      }
    }
  }
  return { len, id: null }
}

function findSystemReminderClose(s, start, expectedId) {
  let searchFrom = start
  let depth = 1
  while (searchFrom < s.length) {
    const pos = s.indexOf('<', searchFrom)
    if (pos < 0) break
    if (expectedId == null) {
      const nested = matchSystemReminderOpen(s, pos)
      if (nested && nested.id == null) {
        depth += 1
        searchFrom = pos + nested.len
        continue
      }
    }
    if (pos + SYSTEM_REMINDER_CLOSE_PREFIX.length >= s.length) break
    if (s.slice(pos, pos + SYSTEM_REMINDER_CLOSE_PREFIX.length).toLowerCase() !== SYSTEM_REMINDER_CLOSE_PREFIX) {
      searchFrom = pos + 1
      continue
    }
    const restStart = pos + SYSTEM_REMINDER_CLOSE_PREFIX.length
    if (expectedId == null) {
      let i = restStart
      while (i < s.length && isAsciiWs(s[i])) i += 1
      if (s[i] === '>') {
        depth -= 1
        if (depth === 0) return { start: pos, end: i + 1 }
        searchFrom = i + 1
        continue
      }
    } else if (isAsciiWs(s[restStart])) {
      let i = restStart
      while (i < s.length && isAsciiWs(s[i])) i += 1
      if (s.slice(i, i + 4).toLowerCase() === 'id="') {
        const qpos = s.indexOf('"', i + 4)
        if (qpos > i + 4) {
          const gotId = s.slice(i + 4, qpos)
          let j = qpos + 1
          while (j < s.length && isAsciiWs(s[j])) j += 1
          if (gotId.toLowerCase() === expectedId.toLowerCase() && s[j] === '>') {
            return { start: pos, end: j + 1 }
          }
        }
      }
    }
    searchFrom = pos + 1
  }
  return null
}

function stripSystemReminders(text, replacement = '') {
  const s = String(text ?? '')
  if (!s.includes('<')) return s
  let out = ''
  let last = 0
  let pos = 0
  while (pos < s.length) {
    const idx = s.indexOf('<', pos)
    if (idx < 0) break
    const open = matchSystemReminderOpen(s, idx)
    if (open) {
      const innerStart = idx + open.len
      const close = findSystemReminderClose(s, innerStart, open.id)
      if (close) {
        out += s.slice(last, idx) + replacement
        pos = close.end
        last = pos
        continue
      }
    }
    pos = idx + 1
  }
  if (last === 0) return s
  return out + s.slice(last)
}

function stripCaseInsensitiveTagBlocks(text, openLower, closeLower, replacement) {
  if (!text.includes('<') || text.length < openLower.length + closeLower.length) return text
  let out = ''
  let last = 0
  let pos = 0
  while (pos + openLower.length <= text.length) {
    const idx = text.indexOf('<', pos)
    if (idx < 0 || idx + openLower.length > text.length) break
    if (text.slice(idx, idx + openLower.length).toLowerCase() === openLower) {
      let search = idx + openLower.length
      let foundEnd = -1
      while (search + closeLower.length <= text.length) {
        const cidx = text.indexOf('<', search)
        if (cidx < 0 || cidx + closeLower.length > text.length) break
        if (text.slice(cidx, cidx + closeLower.length).toLowerCase() === closeLower) {
          foundEnd = cidx + closeLower.length
          break
        }
        search = cidx + 1
      }
      if (foundEnd >= 0) {
        out += text.slice(last, idx) + replacement
        pos = foundEnd
        last = pos
        continue
      }
    }
    pos = idx + 1
  }
  if (last === 0) return text
  return out + text.slice(last)
}

/** Strip `<system-reminder>` (bare, attributed, paired hex-ID, nested) and agent wrapper tags. */
export function stripInjectedContextBlocks(text, replacement = '') {
  let s = stripSystemReminders(text, replacement)
  for (const [openTag, closeTag] of INJECTED_WRAPPER_TAGS) {
    s = stripCaseInsensitiveTagBlocks(s, openTag, closeTag, replacement)
  }
  return s
}

/** Nothing but `<system-reminder>` blocks (bare, CC 2.1.337+ hex-ID, or single-line attributed). */
export function isSystemReminderOnly(text) {
  const t = String(text ?? '').trim()
  return t !== '' && stripSystemReminders(t, '').trim() === ''
}

/** Nothing but client-injected non-conversation wrapper blocks (`<system-reminder>`, `<task-memory>`, etc.). */
export function isInjectedContextOnly(text) {
  const t = String(text ?? '').trim()
  return t !== '' && stripInjectedContextBlocks(t, '').trim() === ''
}

/**
 * Session identity of the first user message, from its ordered text blocks:
 * the first block that is not pure injected context (`<system-reminder>` / wrapper tags).
 * All-injected messages fall back to the first non-empty block.
 */
export function firstUserIdentityText(texts = []) {
  const blocks = texts.filter((t) => typeof t === 'string' && t.trim())
  return blocks.find((t) => !isInjectedContextOnly(t)) ?? blocks[0] ?? ''
}

function pushTextBlocks(val, parts, allowInputText = false) {
  if (typeof val === 'string') {
    if (val) parts.push(val)
    return
  }
  if (!Array.isArray(val)) return
  for (const item of val) {
    if (typeof item === 'string') {
      if (item) parts.push(item)
    } else if (
      item &&
      typeof item === 'object' &&
      (item.type === 'text' || (allowInputText && item.type === 'input_text')) &&
      typeof item.text === 'string' &&
      item.text
    ) {
      parts.push(item.text)
    }
  }
}

function pushGeminiSystemParts(val, parts) {
  if (typeof val === 'string') {
    if (val) parts.push(val)
    return
  }
  if (Array.isArray(val)) {
    for (const item of val) pushGeminiSystemParts(item, parts)
    return
  }
  if (!val || typeof val !== 'object') return
  if (Array.isArray(val.parts)) {
    for (const p of val.parts) {
      const s = typeof p === 'string' ? p : typeof p?.text === 'string' ? p.text : ''
      if (s) parts.push(s)
    }
  } else if (typeof val.text === 'string' && val.text) {
    parts.push(val.text)
  }
}

/**
 * Extract raw concatenated system text across all 4 inbound protocols with leading contiguous
 * `system`/`developer` windows on `messages[]` and `input[]` (matches Rust SSOT).
 */
export function extractSystemText(body = {}) {
  const { effective } = unwrapWsResponseEnvelope(body)
  if (!effective || typeof effective !== 'object') return ''
  const parts = []
  if (effective.system !== undefined) pushTextBlocks(effective.system, parts, false)
  if (effective.instructions !== undefined) pushTextBlocks(effective.instructions, parts, true)
  const si = effective.systemInstruction !== undefined ? effective.systemInstruction : effective.system_instruction
  if (si !== undefined) pushGeminiSystemParts(si, parts)
  if (Array.isArray(effective.messages)) {
    for (const msg of effective.messages) {
      const role = typeof msg?.role === 'string' ? msg.role.toLowerCase() : ''
      if (role === 'system' || role === 'developer') {
        if (msg.content !== undefined) pushTextBlocks(msg.content, parts, false)
      } else {
        break
      }
    }
  }
  if (Array.isArray(effective.input)) {
    for (const item of effective.input) {
      const role = typeof item?.role === 'string' ? item.role.toLowerCase() : ''
      if (role === 'system' || role === 'developer') {
        const content = item.content !== undefined ? item.content : item.text
        if (content !== undefined) pushTextBlocks(content, parts, true)
      } else {
        break
      }
    }
  }
  return parts.join('\n')
}

export function normalizeStaticSystemText(body = {}) {
  const raw = extractSystemText(body)
  if (!raw.trim()) return ''
  return stripInjectedContextBlocks(raw, ' ')
    .replace(BILLING_HEADER_LINE_MULTILINE_RE, ' ')
    .replace(DYNAMIC_DATE_LINE_RE, ' ')
    .replace(ISO_TIMESTAMP_RE, ' ')
    .replace(ISO_DATE_RE, ' ')
    .replace(/\s+/g, ' ')
    .trim()
}

/** Stable 128-bit lowercase hex fingerprint of normalized static system prompt (matches Rust SSOT). */
export function staticSystemFingerprint(body = {}) {
  const normalized = normalizeStaticSystemText(body)
  if (!normalized) return ''
  return crypto.createHash('sha256').update(normalized, 'utf8').digest('hex').slice(0, 32)
}

function extractStrictTextOnlyContent(content, allowInputText = false) {
  if (typeof content === 'string') return content
  if (!Array.isArray(content)) return null
  let text = ''
  for (const part of content) {
    if (typeof part === 'string') text += part
    else if (
      part &&
      typeof part === 'object' &&
      (part.type === 'text' || (allowInputText && part.type === 'input_text')) &&
      typeof part.text === 'string'
    ) {
      text += part.text
    } else {
      return null
    }
  }
  return text
}

/**
 * One-shot short probe detector across Anthropic/OpenAI Chat `messages` (skipping leading/any
 * system/developer), OpenAI Responses `input` (string or array), and Gemini `contents` (matches Rust SSOT).
 */
export function isShortProbeRequest(rawBody = {}) {
  const { effective: body, outer } = unwrapWsResponseEnvelope(rawBody)
  if (!body || typeof body !== 'object') return false
  if (bodyHasTools(body)) return false
  const prevResp =
    typeof body.previous_response_id === 'string'
      ? body.previous_response_id
      : typeof outer?.previous_response_id === 'string'
        ? outer.previous_response_id
        : ''
  if (prevResp.trim()) return false
  if (Array.isArray(body.messages)) {
    let userMsg = null
    for (const msg of body.messages) {
      const role = String(msg?.role || '').toLowerCase()
      if (role === 'system' || role === 'developer') continue
      if (role !== 'user' || userMsg) return false
      userMsg = msg
    }
    if (!userMsg) return false
    const text = extractStrictTextOnlyContent(userMsg.content, false)
    if (text === null) return false
    const len = text.trim().length
    return len > 0 && len <= SHORT_PROBE_MAX_CHARS
  }
  if (body.input !== undefined) {
    if (typeof body.input === 'string') {
      const len = body.input.trim().length
      return len > 0 && len <= SHORT_PROBE_MAX_CHARS
    }
    if (Array.isArray(body.input)) {
      let userItem = null
      for (const item of body.input) {
        if (typeof item === 'string') {
          if (userItem) return false
          userItem = item
          continue
        }
        const role = String(item?.role || '').toLowerCase()
        if (role === 'system' || role === 'developer') continue
        if (role !== 'user' || userItem) return false
        userItem = item
      }
      if (!userItem) return false
      const text =
        typeof userItem === 'string'
          ? userItem
          : extractStrictTextOnlyContent(userItem.content !== undefined ? userItem.content : userItem.text, true)
      if (text === null) return false
      const len = text.trim().length
      return len > 0 && len <= SHORT_PROBE_MAX_CHARS
    }
  }
  if (Array.isArray(body.contents)) {
    const contents = body.contents
    if (contents.length !== 1) return false
    const first = contents[0]
    if (!first || typeof first !== 'object') {
      if (typeof first === 'string') {
        const t = first.trim()
        return t.length > 0 && t.length <= SHORT_PROBE_MAX_CHARS
      }
      return false
    }
    const role = String(first.role || 'user')
      .trim()
      .toLowerCase()
    if (role !== 'user') return false
    const parts = first.parts
    if (!Array.isArray(parts) || parts.length === 0) return false
    let text = ''
    for (const part of parts) {
      if (typeof part === 'string') {
        text += part
      } else if (
        part &&
        typeof part === 'object' &&
        typeof part.text === 'string' &&
        !part.functionCall &&
        !part.function_call &&
        !part.functionResponse &&
        !part.function_response &&
        !part.inlineData &&
        !part.inline_data &&
        !part.fileData &&
        !part.file_data
      ) {
        text += part.text
      } else {
        return false
      }
    }
    const len = text.trim().length
    return len > 0 && len <= SHORT_PROBE_MAX_CHARS
  }
  return false
}

/** `firstUserIdentityText` of the first `role: user` message (Anthropic / Chat shape). */
export function extractFirstUserIdentity(messages) {
  if (!Array.isArray(messages)) return ''
  const user = messages.find((m) => m?.role === 'user')
  const content = user?.content
  if (typeof content === 'string') return firstUserIdentityText([content])
  if (!Array.isArray(content)) return ''
  return firstUserIdentityText(
    content.map((block) =>
      typeof block === 'string' ? block : block?.type === 'text' && typeof block.text === 'string' ? block.text : '',
    ),
  )
}

/**
 * Account + client + first user identity text. Appending later messages does
 * not change the seed. This is not the pool sticky key.
 */
export function buildStableSessionSeed(accountId, clientDiscriminator, firstUserIdentity) {
  return `${String(accountId ?? '').trim()}::${String(clientDiscriminator ?? '')}::${String(firstUserIdentity ?? '')}`
}

/**
 * Stable outbound session UUID incorporating `staticSystemFp` (matches Rust
 * `gateway-proto::derive_stable_outbound_session_id`).
 */
export function deriveStableOutboundSessionId(accountId, clientDiscriminator, firstUserAnchor, staticSystemFp = '') {
  const seed = `${STABLE_SESSION_SEED}${String(accountId ?? '').trim()}::${String(clientDiscriminator ?? '')}::${String(firstUserAnchor ?? '')}::${String(staticSystemFp ?? '').trim()}`
  return uuidFromSeed(seed)
}

function stableSessionMaterial(accountId, clientDiscriminator, firstUserIdentity) {
  if (String(accountId || '').trim()) return true
  if (String(firstUserIdentity || '').trim()) return true
  return (
    String(clientDiscriminator || '')
      .replace(/:/g, '')
      .trim() !== ''
  )
}

/** Deterministic v4-shaped UUID. Used for unofficial / rebuild outbound session_id. */
export function uuidFromSeed(seed) {
  const hex = crypto
    .createHash('sha256')
    .update(String(seed || ''))
    .digest('hex')
  return [
    hex.slice(0, 8),
    hex.slice(8, 12),
    '4' + hex.slice(13, 16),
    ((parseInt(hex.slice(16, 18), 16) & 0x3f) | 0x80).toString(16).padStart(2, '0') + hex.slice(18, 20),
    hex.slice(20, 32),
  ].join('-')
}

/**
 * Convert a caller-selected protocol identifier into a principal-isolated scheduler identifier.
 * Empty principals retain legacy behavior for internal callers without a managed API-key record.
 */
export function derivePrincipalScopedSessionId(apiKeyId, explicitSessionId) {
  const principal = String(apiKeyId || '').trim()
  const protocolId = sanitizeExplicitSessionId(explicitSessionId)
  if (!principal || !protocolId) return protocolId
  return uuidFromSeed([EXPLICIT_SCHEDULER_SESSION_SEED, principal, protocolId].join('\u0000'))
}

export function parseUserId(raw) {
  if (!raw) return null
  if (typeof raw === 'object') {
    const machineId =
      cleanIdentityValue(raw.machine_id) ||
      cleanIdentityValue(raw.machineId) ||
      cleanIdentityValue(raw.meachine_id) ||
      cleanIdentityValue(raw.meachineId)
    return {
      device_id: raw.device_id || raw.deviceId || '',
      ...(machineId ? { machine_id: machineId } : {}),
      account_uuid: raw.account_uuid || raw.accountUuid || '',
      session_id: raw.session_id || raw.sessionId || '',
      parent_session_id: raw.parent_session_id || raw.parentSessionId || '',
      root_session_id: raw.root_session_id || raw.rootSessionId || '',
    }
  }
  const s = String(raw)
  try {
    const p = JSON.parse(s)
    if (p && typeof p === 'object') return parseUserId(p)
  } catch {}
  const m = /^user_(.*?)_account_(.*?)_session_(.*)$/.exec(s)
  if (m) return { device_id: m[1], account_uuid: m[2], session_id: m[3] }
  return null
}

function headerValue(headers, key) {
  if (!headers || typeof headers !== 'object') return ''
  const want = String(key).toLowerCase()
  for (const [k, v] of Object.entries(headers)) {
    if (String(k).toLowerCase() !== want) continue
    if (v == null || v === '') continue
    return String(Array.isArray(v) ? v[0] : v)
  }
  return ''
}

function cleanIdentityValue(value) {
  return String(value || '').trim()
}

function firstMachineField(obj) {
  if (!obj || typeof obj !== 'object') return ''
  return (
    cleanIdentityValue(obj.machine_id) ||
    cleanIdentityValue(obj.machineId) ||
    cleanIdentityValue(obj.meachine_id) ||
    cleanIdentityValue(obj.meachineId)
  )
}

function firstDeviceField(obj) {
  if (!obj || typeof obj !== 'object') return ''
  return cleanIdentityValue(obj.device_id) || cleanIdentityValue(obj.deviceId)
}

/**
 * Extract inbound machine_id in strict priority order (never forged from IP/UA/API key):
 * 1. HTTP Headers: x-machine-id > x-kin-machine-id > x-kin-device-id
 * 2. metadata.user_id (via parseUserId): machine_id/machineId/meachine_id > device_id/deviceId
 *    (followed by direct metadata.{machine_id,...} > metadata.{device_id,...})
 * 3. Top-level body: machine_id/machineId/meachine_id > device_id/deviceId
 * @returns {{ machineId: string, machineSource: string }}
 */
export function extractMachineIdentity({ inbound = {}, body = {}, headers = {} } = {}) {
  for (const key of MACHINE_ID_HEADER_KEYS) {
    const value = cleanIdentityValue(headerValue(headers, key))
    if (value) return { machineId: value, machineSource: `header:${key}` }
  }

  const parsedUserIds = [inbound?.metadata?.user_id, body?.metadata?.user_id]
    .map((raw) => parseUserId(raw))
    .filter(Boolean)
  for (const parsed of parsedUserIds) {
    const mid = cleanIdentityValue(parsed.machine_id)
    if (mid) return { machineId: mid, machineSource: 'metadata:machine_id' }
  }
  for (const parsed of parsedUserIds) {
    const did = cleanIdentityValue(parsed.device_id)
    if (did) return { machineId: did, machineSource: 'metadata:device_id' }
  }

  const metadataSources = [inbound?.metadata, body?.metadata]
  for (const meta of metadataSources) {
    const mid = firstMachineField(meta)
    if (mid) return { machineId: mid, machineSource: 'metadata:machine_id' }
  }
  for (const meta of metadataSources) {
    const did = firstDeviceField(meta)
    if (did) return { machineId: did, machineSource: 'metadata:device_id' }
  }

  const bodySources = [inbound, body]
  for (const src of bodySources) {
    const mid = firstMachineField(src)
    if (mid) return { machineId: mid, machineSource: 'body:machine_id' }
  }
  for (const src of bodySources) {
    const did = firstDeviceField(src)
    if (did) return { machineId: did, machineSource: 'body:device_id' }
  }

  return { machineId: '', machineSource: 'none' }
}

function attachMachineIdentity(base, machineId, machineSource) {
  // Defined non-enumerably so legacy strict deepEqual checks on
  // { sessionId, deviceId, source } remain 100% compatible while callers
  // directly read or destructure .machineId and .machineSource.
  return Object.defineProperties(base, {
    machineId: { value: machineId, enumerable: false, configurable: true },
    machineSource: { value: machineSource, enumerable: false, configurable: true },
  })
}

/**
 * Trusted inbound identity for pool routing. Priority:
 * metadata.user_id.session_id/device_id > explicit inbound device_id field/header.
 * Also attaches non-enumerable machineId & machineSource (header > metadata > body).
 * Never falls back to API key, IP, UA, or content fingerprint.
 * @returns {{ sessionId: string, deviceId: string, source: 'metadata'|'explicit-device'|'none', machineId: string, machineSource: string }}
 */
export function resolveInboundIdentity({ inbound = {}, body = {}, headers = {} } = {}) {
  const { machineId, machineSource } = extractMachineIdentity({ inbound, body, headers })
  let sessionId = ''
  let deviceId = ''
  for (const raw of [inbound?.metadata?.user_id, body?.metadata?.user_id]) {
    const parsed = parseUserId(raw)
    if (!parsed) continue
    if (!sessionId) sessionId = cleanIdentityValue(parsed.session_id)
    if (!deviceId) deviceId = cleanIdentityValue(parsed.device_id)
    if (sessionId && deviceId) break
  }
  // A sub-agent hop keeps the main session_id; it is its own session.
  sessionId = agentSessionId(sessionId, claudeCodeAgentId(headers, identityBody(inbound, body)))
  if (deviceId) return attachMachineIdentity({ sessionId, deviceId, source: 'metadata' }, machineId, machineSource)

  const explicitDevice =
    cleanIdentityValue(inbound?.device_id) ||
    cleanIdentityValue(body?.device_id) ||
    headerValue(headers, 'x-kin-device-id').trim()
  if (explicitDevice) {
    return attachMachineIdentity(
      { sessionId, deviceId: explicitDevice, source: 'explicit-device' },
      machineId,
      machineSource,
    )
  }
  // A metadata session_id without any device still pins its own session.
  if (sessionId) return attachMachineIdentity({ sessionId, deviceId: '', source: 'metadata' }, machineId, machineSource)
  return attachMachineIdentity({ sessionId: '', deviceId: '', source: 'none' }, machineId, machineSource)
}

function seatHash(parts) {
  const hash = crypto.createHash('sha256')
  for (const part of parts) hash.update(`${String(part ?? '')}\u0000`)
  return hash.digest('hex')
}

function blockText(block) {
  if (typeof block === 'string') return block
  if (block?.type === 'text' && typeof block.text === 'string') return block.text
  return ''
}

function contentBlocks(content) {
  if (Array.isArray(content)) return content
  return content == null ? [] : [content]
}

function systemText(system) {
  return contentBlocks(system).map(blockText).filter(Boolean).join('\n')
}

/** Text of every system / message block the client marked `cache_control: { type: 'ephemeral' }`. */
function ephemeralCacheText(body = {}) {
  const marked = (block) =>
    block && typeof block === 'object' && String(block.cache_control?.type || '') === 'ephemeral'
  const parts = []
  for (const block of contentBlocks(body?.system)) if (marked(block)) parts.push(blockText(block))
  for (const message of Array.isArray(body?.messages) ? body.messages : []) {
    for (const block of contentBlocks(message?.content)) if (marked(block)) parts.push(blockText(block))
  }
  return parts.filter(Boolean).join('\n')
}

/**
 * Pool seat identity: one key per client session. A session that lands on a
 * VM keeps that slot until sticky TTL, or until the home is unschedulable /
 * an error moves it. Precedence: caller session (metadata.user_id, then
 * `x-session-id` and the other caller session headers/body keys) → device id
 * (no session) → short one-shot probe (no seat) → hash of
 * `cache_control: ephemeral` content → hash of client IP + normalized UA +
 * system + first user turn. The API key never takes part. Two sessions on
 * the same device are two seats.
 * @returns {{ key: string|null, source: 'session'|'device'|'probe'|'cache'|'fingerprint' }}
 */
export function resolveSeatIdentity({ inbound = {}, body = {}, headers = {}, clientIp = '' } = {}) {
  const sessionId = cleanIdentityValue(extractCallerSession({ inbound, body, headers }))
  if (sessionId) return { key: `seat:sess:${sessionId}`, source: 'session' }
  const identity = resolveInboundIdentity({ inbound, body, headers })
  if (identity.deviceId) return { key: `seat:dev:${identity.deviceId}`, source: 'device' }
  if (isShortProbeRequest(inbound)) return { key: null, source: 'probe' }
  const cached = ephemeralCacheText(inbound)
  if (cached) return { key: `seat:h:${seatHash(['cache', cached])}`, source: 'cache' }
  const fingerprint = seatHash([
    'fingerprint',
    String(clientIp || '').trim(),
    normalizeSessionUserAgent(headerValue(headers, 'user-agent')),
    systemText(inbound?.system),
    extractFirstUserIdentity(inbound?.messages),
  ])
  return { key: `seat:h:${fingerprint}`, source: 'fingerprint' }
}

/**
 * Claude Code (>= 2.1.139) sends the main session_id on every hop and marks
 * sub-agent hops with x-claude-code-agent-id (nested agents add
 * x-claude-code-parent-agent-id). Main-thread hops carry neither.
 *
 * Some clients lose that header before it reaches us (seen with Claude
 * Desktop's third-party mode behind a gateway). Every sub-agent hop then
 * carries the bare main session_id, and the SessionGate serializes the main
 * thread and all of its agents into one FIFO. The body still says what the
 * hop is: Claude Code writes `cc_is_subagent=true;` into its billing system
 * block on sub-agent hops only. Pass the inbound body and a header-less
 * sub-agent hop is identified by that marker plus its first instruction,
 * which stays the same for the agent's whole lifetime.
 */
export function claudeCodeAgentId(headers = {}, body = null) {
  const fromHeader = sanitizeExplicitSessionId(headerValue(headers, 'x-claude-code-agent-id'))
  if (fromHeader || !body) return fromHeader
  return claudeCodeBodyAgentId(body)
}

const BILLING_HEADER_LINE_RE = /^\s*x-anthropic-billing-header\s*:[^\r\n]*/i
const SUBAGENT_BILLING_FLAG_RE = /(?:^|[\s:;])cc_is_subagent=true\s*(?:;|$)/i
export const BODY_AGENT_ID_PREFIX = 'body:'

/**
 * `cc_is_subagent=true` on the billing header line of Claude Code's billing
 * system block. Only that line is billing (same rule as stripSubagentBilling);
 * later lines and user content are ordinary text.
 */
export function isClaudeCodeSubagentBody(body = {}) {
  const system = body?.system
  const blocks = typeof system === 'string' ? [system] : Array.isArray(system) ? system : []
  for (const block of blocks) {
    const text = typeof block === 'string' ? block : typeof block?.text === 'string' ? block.text : ''
    const line = BILLING_HEADER_LINE_RE.exec(text)?.[0]
    if (line) return SUBAGENT_BILLING_FLAG_RE.test(line)
  }
  return false
}

/**
 * Agent id for a sub-agent hop that arrived without x-claude-code-agent-id:
 * the agent's first instruction (first non-reminder text of its first user
 * message) never changes across its hops and differs between agents. '' when
 * the body is not a marked sub-agent hop or has no instruction to anchor on.
 */
export function claudeCodeBodyAgentId(body = {}) {
  const { effective } = unwrapWsResponseEnvelope(body)
  if (!isClaudeCodeSubagentBody(effective)) return ''
  const instruction = cleanIdentityValue(extractFirstUserAnchor(effective).anchor)
  if (!instruction || isSystemReminderOnly(instruction)) return ''
  return BODY_AGENT_ID_PREFIX + crypto.createHash('sha256').update(instruction).digest('hex').slice(0, 16)
}

/** The raw caller body when present (identity reads the client's request, not our rewrite). */
function identityBody(inbound, body) {
  return inbound && typeof inbound === 'object' && Object.keys(inbound).length ? inbound : body
}

/**
 * One CLI session per sub-agent, stable for the agent's lifetime. Without an
 * agent id the root session is the session. UUID-shaped because official
 * passthrough sends it upstream as metadata.user_id.session_id.
 */
export function agentSessionId(rootSessionId, agentId) {
  const root = String(rootSessionId || '').trim()
  const agent = String(agentId || '').trim()
  if (!root || !agent) return root
  return uuidFromSeed(`${AGENT_SESSION_SEED}${root}#${agent}`)
}

/** Main session a Claude Code sub-agent hop belongs to; '' on main-thread hops. */
export function claudeCodeAgentRootSession({ inbound = {}, body = {}, headers = {} } = {}) {
  if (!claudeCodeAgentId(headers, identityBody(inbound, body))) return ''
  return rootCallerSession({ inbound, body, headers })
}

/** Agents use the same root as their derived session; an unmarked summary carries its root in metadata. */
export function subagentRootSession(body, headers, summary = false) {
  const metadata = body?.metadata
  const agentRoot = cleanIdentityValue(claudeCodeAgentRootSession({ inbound: body, headers }))
  if (agentRoot) return agentRoot
  if (summary) return cleanIdentityValue(parseUserId(metadata?.user_id)?.session_id) || null
  return cleanIdentityValue(metadata?.root_session_id || headerValue(headers, 'x-kin-root-session')) || null
}

/**
 * Caller session, in official order: metadata.user_id → sticky headers → body keys.
 * A Claude Code sub-agent hop gets its own session under that root.
 */
export function extractCallerSession({ inbound = {}, body = {}, headers = {} } = {}) {
  return agentSessionId(
    rootCallerSession({ inbound, body, headers }),
    claudeCodeAgentId(headers, identityBody(inbound, body)),
  )
}

function extractBodySessionField(obj, key) {
  if (!obj || typeof obj !== 'object' || Array.isArray(obj)) return ''
  const val = obj[key]
  if (key === 'conversation') {
    if (typeof val === 'string') return sanitizeExplicitSessionId(val)
    if (val && typeof val === 'object' && !Array.isArray(val) && typeof val.id === 'string') {
      return sanitizeExplicitSessionId(val.id)
    }
    return ''
  }
  return typeof val === 'string' ? sanitizeExplicitSessionId(val) : ''
}

function collectCandidateBodies(inbound, body) {
  const out = []
  const push = (src) => {
    if (!src || typeof src !== 'object' || Array.isArray(src)) return
    const { effective, outer } = unwrapWsResponseEnvelope(src)
    if (effective && !out.includes(effective)) out.push(effective)
    if (outer && !out.includes(outer)) out.push(outer)
  }
  push(inbound)
  push(body)
  return out
}

function extractGeminiCachedContentSession(apiKeyId, sources) {
  for (const src of sources) {
    const raw =
      typeof src.cachedContent === 'string'
        ? sanitizeExplicitSessionId(src.cachedContent)
        : typeof src.cached_content === 'string'
          ? sanitizeExplicitSessionId(src.cached_content)
          : ''
    if (!raw || !raw.startsWith('cachedContents/')) continue
    const suffix = raw.slice('cachedContents/'.length)
    if (!suffix.trim()) continue
    return `gcache:${xxh64Hex(Buffer.from(`${cleanIdentityValue(apiKeyId)}|${raw}`, 'utf8'))}`
  }
  return ''
}

const GEMINI_CLI_TMP_RE = /(?:\/|\\)\.gemini(?:\/|\\)tmp(?:\/|\\)([0-9a-fA-F]{64})(?![0-9a-fA-F])/i
const GEMINI_CLI_SKIP_KEYS = new Set(['data', 'file_data', 'image_url', 'thoughtSignature', 'thought_signature'])

function scanValueForGeminiTmpHash(val, state) {
  if (state.budget <= 0 || val == null) return ''
  if (typeof val === 'string') {
    const buf = Buffer.from(val, 'utf8')
    let slice = val
    if (buf.length > state.budget) {
      slice = buf.subarray(0, state.budget).toString('utf8')
      state.budget = 0
    } else {
      state.budget -= buf.length
    }
    const m = GEMINI_CLI_TMP_RE.exec(slice)
    return m ? m[1].toLowerCase() : ''
  }
  if (Array.isArray(val)) {
    for (const item of val) {
      const hit = scanValueForGeminiTmpHash(item, state)
      if (hit) return hit
      if (state.budget <= 0) break
    }
    return ''
  }
  if (typeof val === 'object') {
    for (const [k, v] of Object.entries(val)) {
      if (GEMINI_CLI_SKIP_KEYS.has(k)) continue
      const hit = scanValueForGeminiTmpHash(v, state)
      if (hit) return hit
      if (state.budget <= 0) break
    }
  }
  return ''
}

function extractGeminiCliSession(headers, eff) {
  if (!eff || typeof eff !== 'object') return ''
  const state = { budget: MAX_GEMINI_CLI_SCAN_BYTES }
  let tmpHash = ''
  for (const field of [
    'systemInstruction',
    'system_instruction',
    'contents',
    'system',
    'instructions',
    'messages',
    'input',
  ]) {
    if (eff[field] === undefined) continue
    const hit = scanValueForGeminiTmpHash(eff[field], state)
    if (hit) {
      tmpHash = hit
      break
    }
  }
  if (!tmpHash) return ''
  const uid = sanitizeExplicitSessionId(headerValue(headers, GEMINI_CLI_USER_ID_HEADER))
  if (uid) {
    const hex = crypto.createHash('sha256').update(`${uid}|${tmpHash}`, 'utf8').digest('hex').slice(0, 24)
    return `gcli:${hex}`
  }
  return `gcli:${tmpHash.slice(0, 24)}`
}

function rootCallerSession({ inbound, body, headers }) {
  const sources = collectCandidateBodies(inbound, body)
  for (const src of sources) {
    const parsed = parseUserId(src?.metadata?.user_id)
    const sid = sanitizeExplicitSessionId(parsed?.session_id)
    if (sid) return sid
  }
  for (const key of CALLER_SESSION_HEADER_KEYS) {
    if (isEphemeralSessionHeader(key)) continue
    const v = sanitizeExplicitSessionId(headerValue(headers, key))
    if (v) return v
  }
  for (const src of sources) {
    for (const key of CALLER_SESSION_BODY_KEYS) {
      const v = extractBodySessionField(src, key)
      if (v) return v
    }
  }
  for (const src of sources) {
    const meta = src?.metadata
    if (!meta || typeof meta !== 'object' || Array.isArray(meta)) continue
    for (const key of CALLER_SESSION_BODY_KEYS) {
      const v = extractBodySessionField(meta, key)
      if (v) return v
    }
  }
  for (const src of sources) {
    const meta = src?.client_metadata
    if (!meta || typeof meta !== 'object' || Array.isArray(meta)) continue
    for (const key of CLIENT_METADATA_SESSION_KEYS) {
      if (isEphemeralSessionHeader(key)) continue
      const v = extractBodySessionField(meta, key)
      if (v) return v
    }
  }
  const codexWindow = sanitizeExplicitSessionId(headerValue(headers, CODEX_WINDOW_HEADER_KEY))
  if (codexWindow) return codexWindow
  return ''
}

function extractNonTextAnchorFromContentParts(parts) {
  if (!Array.isArray(parts)) return ''
  for (const part of parts) {
    if (!part || typeof part !== 'object') continue
    const kind = typeof part.type === 'string' ? part.type.trim() : ''
    if (kind === 'image' || kind === 'document') {
      const src = part.source
      if (src && typeof src === 'object' && !Array.isArray(src)) {
        const mime = typeof src.media_type === 'string' ? src.media_type.trim() : ''
        if (typeof src.data === 'string' && src.data) {
          return `nontext:${kind}:${hashBlobHex(mime, src.data)}`
        }
        if (typeof src.url === 'string' && src.url.trim()) {
          return `nontext:${kind}:${xxh64Hex(Buffer.from(`${mime}|${src.url.trim()}`, 'utf8'))}`
        }
      }
    } else if (kind === 'image_url') {
      const rawUrl = typeof part.image_url === 'string' ? part.image_url : part.image_url?.url
      const url = typeof rawUrl === 'string' ? rawUrl.trim() : ''
      if (url) {
        const h =
          url.slice(0, 5).toLowerCase() === 'data:' ? hashBlobHex('data_url', url) : xxh64Hex(Buffer.from(url, 'utf8'))
        return `nontext:image_url:${h}`
      }
    } else if (kind === 'input_image') {
      const rawUrl = typeof part.image_url === 'string' ? part.image_url : part.image_url?.url
      const url = typeof rawUrl === 'string' ? rawUrl.trim() : ''
      if (url) {
        const h =
          url.slice(0, 5).toLowerCase() === 'data:' ? hashBlobHex('data_url', url) : xxh64Hex(Buffer.from(url, 'utf8'))
        return `nontext:input_image:${h}`
      }
      const fid = typeof part.file_id === 'string' ? part.file_id.trim() : ''
      if (fid) return `nontext:input_image:${xxh64Hex(Buffer.from(`file_id|${fid}`, 'utf8'))}`
    } else if (kind === 'input_file') {
      const fname = typeof part.filename === 'string' ? part.filename.trim() : ''
      if (typeof part.file_data === 'string' && part.file_data) {
        return `nontext:input_file:${hashBlobHex(fname, part.file_data)}`
      }
      const url = typeof part.file_url === 'string' ? part.file_url.trim() : ''
      if (url) return `nontext:input_file:${xxh64Hex(Buffer.from(`${fname}|${url}`, 'utf8'))}`
      const fid = typeof part.file_id === 'string' ? part.file_id.trim() : ''
      if (fid) return `nontext:input_file:${xxh64Hex(Buffer.from(`file_id|${fid}`, 'utf8'))}`
    }
  }
  return ''
}

function extractNonTextAnchorFromMessage(msg) {
  if (String(msg?.role || '').toLowerCase() !== 'user') return ''
  return extractNonTextAnchorFromContentParts(msg?.content)
}

function extractNonTextAnchorFromResponsesItem(item) {
  if (String(item?.role || '').toLowerCase() !== 'user') return ''
  return extractNonTextAnchorFromContentParts(item?.content)
}

function extractNonTextAnchorFromGeminiItem(item) {
  if (!item || typeof item !== 'object' || Array.isArray(item)) return ''
  const role = String(item.role || '')
    .trim()
    .toLowerCase()
  if (role && role !== 'user') return ''
  if (!Array.isArray(item.parts)) return ''
  for (const part of item.parts) {
    if (!part || typeof part !== 'object' || Array.isArray(part)) continue
    const inline = part.inlineData ?? part.inline_data
    if (inline && typeof inline === 'object' && !Array.isArray(inline)) {
      const mime = String(inline.mimeType ?? inline.mime_type ?? '').trim()
      if (typeof inline.data === 'string' && inline.data) {
        return `nontext:inline_data:${hashBlobHex(mime, inline.data)}`
      }
    }
    const fd = part.fileData ?? part.file_data
    if (fd && typeof fd === 'object' && !Array.isArray(fd)) {
      const mime = String(fd.mimeType ?? fd.mime_type ?? '').trim()
      const uri = String(fd.fileUri ?? fd.file_uri ?? '').trim()
      if (uri) return `nontext:file_data:${xxh64Hex(Buffer.from(`${mime}|${uri}`, 'utf8'))}`
    }
  }
  return ''
}

function extractGeminiFunctionResponseAnchor(item) {
  if (!item || typeof item !== 'object' || Array.isArray(item)) return ''
  const role = String(item.role || '')
    .trim()
    .toLowerCase()
  if (role && role !== 'user') return ''
  if (!Array.isArray(item.parts)) return ''
  for (const part of item.parts) {
    if (!part || typeof part !== 'object' || Array.isArray(part)) continue
    const fr = part.functionResponse ?? part.function_response
    if (fr && typeof fr === 'object' && !Array.isArray(fr)) {
      const canon = canonicalJsonString(fr, { stripId: true, normalizeGeminiTools: false })
      if (canon && canon !== '{}') {
        return `nontext:function_response:${xxh64Hex(Buffer.from(canon, 'utf8'))}`
      }
    }
  }
  return ''
}

function hasMultipleConversationTurns(items) {
  let nonSys = 0
  for (const item of items) {
    const role = typeof item?.role === 'string' ? item.role.toLowerCase() : ''
    if (role !== 'system' && role !== 'developer') {
      nonSys += 1
      if (nonSys >= 2) return true
    }
  }
  return false
}

function extractFirstUserIdentityFromInput(input) {
  if (!Array.isArray(input)) return ''
  const user = input.find((item) => typeof item === 'string' || String(item?.role || '').toLowerCase() === 'user')
  if (!user) return ''
  if (typeof user === 'string') return firstUserIdentityText([user])
  const content = user.content ?? user.text
  if (typeof content === 'string') return firstUserIdentityText([content])
  if (!Array.isArray(content)) return ''
  return firstUserIdentityText(
    content.map((part) => {
      if (typeof part === 'string') return part
      if ((part?.type === 'text' || part?.type === 'input_text') && typeof part.text === 'string') return part.text
      return ''
    }),
  )
}

function extractFirstUserIdentityFromGemini(contents) {
  if (!Array.isArray(contents)) return ''
  const user = contents.find((item) => {
    if (typeof item === 'string') return true
    if (!item || typeof item !== 'object') return false
    const role = String(item.role || '')
      .trim()
      .toLowerCase()
    return !role || role === 'user'
  })
  if (!user) return ''
  if (typeof user === 'string') return firstUserIdentityText([user])
  if (Array.isArray(user.parts)) {
    return firstUserIdentityText(
      user.parts.map((part) => (typeof part === 'string' ? part : typeof part?.text === 'string' ? part.text : '')),
    )
  }
  if (typeof user.text === 'string') return firstUserIdentityText([user.text])
  return ''
}

/**
 * Conversation anchor across Anthropic/OpenAI Chat `messages`, OpenAI Responses `input`
 * (array or string), and Gemini `contents` (matches Rust `extract_first_user_anchor`).
 */
export function extractFirstUserAnchor(rawSrc) {
  const { effective: src } = unwrapWsResponseEnvelope(rawSrc)
  if (!src || typeof src !== 'object') return { isMultiTurn: false, anchor: '' }
  const hasTools = bodyHasTools(src)
  let items = []
  let extract = extractFirstUserIdentity
  let extractNonText = extractNonTextAnchorFromMessage
  if (Array.isArray(src.messages) && src.messages.length > 0) {
    items = src.messages
  } else if (Array.isArray(src.input) && src.input.length > 0) {
    items = src.input
    extract = extractFirstUserIdentityFromInput
    extractNonText = extractNonTextAnchorFromResponsesItem
  } else if (typeof src.input === 'string') {
    const trimmed = src.input.trim()
    if (trimmed && !isInjectedContextOnly(trimmed)) {
      const cleaned = stripInjectedContextBlocks(trimmed, '').trim()
      if (cleaned) return { isMultiTurn: false, anchor: cleaned }
    }
    return { isMultiTurn: false, anchor: '' }
  } else if (Array.isArray(src.contents) && src.contents.length > 0) {
    items = src.contents
    extract = extractFirstUserIdentityFromGemini
    extractNonText = extractNonTextAnchorFromGeminiItem
  } else {
    return { isMultiTurn: false, anchor: '' }
  }
  const isMultiTurn = items.length >= 2
  const allowNonText = hasTools || hasMultipleConversationTurns(items)
  for (const item of items) {
    const trimmed = cleanIdentityValue(extract([item]))
    if (trimmed && !isInjectedContextOnly(trimmed)) {
      const cleaned = stripInjectedContextBlocks(trimmed, '').trim()
      if (cleaned) return { isMultiTurn, anchor: cleaned }
    }
    if (allowNonText) {
      const nt = extractNonText(item)
      if (nt) return { isMultiTurn, anchor: nt }
    }
  }
  if (hasTools && extractNonText === extractNonTextAnchorFromGeminiItem) {
    for (const item of items) {
      const fr = extractGeminiFunctionResponseAnchor(item)
      if (fr) return { isMultiTurn, anchor: fr }
    }
  }
  return { isMultiTurn, anchor: '' }
}

function extractExplicitParentSession({ inbound = {}, body = {}, headers = {} } = {}) {
  for (const raw of [inbound?.metadata?.user_id, body?.metadata?.user_id]) {
    const parsed = parseUserId(raw)
    const parent = cleanIdentityValue(parsed?.root_session_id || parsed?.parent_session_id)
    if (parent) return parent
  }
  for (const meta of [inbound?.metadata, body?.metadata]) {
    if (!meta || typeof meta !== 'object' || Array.isArray(meta)) continue
    const parent = cleanIdentityValue(meta.root_session_id || meta.parent_session_id)
    if (parent) return parent
  }
  return cleanIdentityValue(headerValue(headers, 'x-kin-root-session') || headerValue(headers, 'x-kin-parent-session'))
}

/**
 * Unified scheduler inbound identity (PRD v4 §4.2 / D3):
 * - Extracts machine_id with strict priority (header > metadata > body), never forged from IP/UA.
 * - Extracts official Claude Code session_id via parseUserId / extractCallerSession,
 *   excluding transient headers (x-request-id, x-client-request-id).
 * - Principal-scopes caller roots, then derives sub-agent sessions via agentSessionId(root, agentId)
 *   and returns the same scoped root as parentSessionId.
 * - When absent, generates a pure RFC-4122 UUIDv4 internally: deterministic seed
 *   mixing poolId/apiKeyId/machineId/firstUserAnchor for multi-turn conversations
 *   (Anthropic/OpenAI messages, Responses input, Gemini contents), or crypto.randomUUID()
 *   for single-turn / anchorless requests. Zero custom prefixes/suffixes or response headers.
 * - Flags ephemeral short probes via isShortProbeRequest.
 */
export function resolveSchedulerIdentity({
  inbound = {},
  body = {},
  headers = {},
  poolId = '',
  apiKeyId = '',
  requestedModel = '',
  wsChainSessionId = '',
  isResponsesWs = false,
} = {}) {
  const primaryRaw = inbound && typeof inbound === 'object' && Object.keys(inbound).length ? inbound : body
  const { effective: primaryBody, outer: primaryOuter } = unwrapWsResponseEnvelope(primaryRaw)
  const sources = collectCandidateBodies(inbound, body)
  const { machineId: rawMachineId, machineSource } = extractMachineIdentity({ inbound, body, headers })
  const machineId = rawMachineId || null
  const baseInbound = resolveInboundIdentity({ inbound, body, headers })
  const deviceId = baseInbound.deviceId || null

  const rawModel =
    cleanIdentityValue(requestedModel) ||
    cleanIdentityValue(primaryBody?.model) ||
    cleanIdentityValue(primaryOuter?.model) ||
    cleanIdentityValue(body?.model)
  const canonicalModel = canonicalModelForSession(rawModel)
  const systemFp = staticSystemFingerprint(primaryBody)
  const toolsFp = canonicalToolsFingerprint(primaryBody)
  const { isMultiTurn, anchor: firstUserAnchor } = extractFirstUserAnchor(primaryRaw)
  const agentId = claudeCodeAgentId(headers, primaryBody) || null

  const callerRoot = rootCallerSession({ inbound, body, headers })
  const auditSessionId = callerRoot || null
  const wsRoot = sanitizeExplicitSessionId(wsChainSessionId)
  const explicitParent = sanitizeExplicitSessionId(extractExplicitParentSession({ inbound, body, headers }))
  const scopedExplicitParent = explicitParent
    ? derivePrincipalScopedSessionId(apiKeyId, explicitParent)
    : null
  const cachePin = extractGeminiCachedContentSession(apiKeyId, sources)
  const prevRespRaw = sources
    .map((s) => (typeof s?.previous_response_id === 'string' ? sanitizeExplicitSessionId(s.previous_response_id) : ''))
    .find((v) => v && isValidPreviousResponseId(v))
  const isEphemeralProbe = cachePin || isResponsesWs || Boolean(wsRoot) ? false : isShortProbeRequest(primaryRaw)

  let sessionId = ''
  let legacySessionId = null
  let parentSessionId = null
  let sessionSource = 'generated_random'
  let generated = false

  if (cachePin) {
    sessionId = cachePin
    parentSessionId = scopedExplicitParent
    sessionSource = 'explicit_cache'
    generated = false
  } else {
    const explicitRoot = callerRoot || wsRoot || extractGeminiCliSession(headers, primaryBody) || prevRespRaw || ''
    if (explicitRoot) {
      const scopedRoot = derivePrincipalScopedSessionId(apiKeyId, explicitRoot)
      if (agentId) {
        sessionId = agentSessionId(scopedRoot, agentId)
        parentSessionId = scopedRoot
        sessionSource = 'subagent'
      } else {
        sessionId = scopedRoot
        parentSessionId = explicitParent && explicitParent !== explicitRoot ? scopedExplicitParent : null
        sessionSource = 'explicit'
      }
    } else {
      generated = true
      let baseSession = ''
      let legacyBase = null
      if (!isEphemeralProbe && firstUserAnchor) {
        const poolTrim = cleanIdentityValue(poolId)
        const keyTrim = cleanIdentityValue(apiKeyId)
        const machineTrim = machineId || ''
        const v2Seed = [
          SCHEDULER_SESSION_SEED_V2,
          poolTrim,
          keyTrim,
          machineTrim,
          canonicalModel,
          systemFp,
          toolsFp,
          firstUserAnchor,
        ].join('\u0000')
        baseSession = uuidFromSeed(v2Seed)
        if (!firstUserAnchor.startsWith('nontext:')) {
          const v1Parts = [SCHEDULER_SESSION_SEED, poolTrim, keyTrim, machineTrim, firstUserAnchor]
          if (systemFp) v1Parts.push(systemFp)
          legacyBase = uuidFromSeed(v1Parts.join('\u0000'))
        }
        sessionSource = isMultiTurn ? 'derived_multi_turn' : 'derived_first_turn'
      } else {
        baseSession = crypto.randomUUID()
        sessionSource = 'generated_random'
      }
      if (agentId) {
        sessionId = agentSessionId(baseSession, agentId)
        legacySessionId = legacyBase ? agentSessionId(legacyBase, agentId) : null
        parentSessionId = !isEphemeralProbe && firstUserAnchor ? baseSession : null
        sessionSource = 'subagent'
      } else {
        sessionId = baseSession
        legacySessionId = legacyBase
        parentSessionId = scopedExplicitParent
      }
    }
  }

  return Object.freeze({
    sessionId,
    legacySessionId,
    auditSessionId,
    parentSessionId,
    sessionSource,
    generated,
    machineId,
    machineSource,
    deviceId,
    agentId,
    isEphemeralProbe,
    staticSystemFingerprint: systemFp,
    toolsFingerprint: toolsFp,
    canonicalModel,
    firstUserAnchor,
  })
}

export function sessionIdFromOutboundBody(body = {}) {
  return parseUserId(body?.metadata?.user_id)?.session_id || ''
}

export function outboundSessionMode(routing) {
  const raw = String(routing?.sticky?.outbound_session || '')
    .trim()
    .toLowerCase()
  return raw === 'passthrough' ? 'passthrough' : 'rebuild'
}

/** Deterministic outbound session for one identity + bind-generation epoch. */
export function rebuildOutboundSession({ identity, epoch } = {}) {
  return uuidFromSeed(`${REBUILD_SESSION_SEED}${String(identity ?? '')}#${epoch}`)
}

function resolvePassthroughOutboundSessionId(caller, opts) {
  const officialClient = opts.officialClient === true
  if (officialClient && caller) return caller
  if (!officialClient && caller) return uuidFromSeed(UNOFFICIAL_SESSION_SEED + caller)

  const accountId = String(opts.accountId || '').trim()
  const boundAccountId = String(opts.boundAccountId || '').trim()
  const boundSessionId = String(opts.boundSessionId || '').trim()
  const sameAccount = !boundAccountId || !accountId || boundAccountId === accountId
  if (boundSessionId && sameAccount) return boundSessionId

  const discriminator =
    opts.clientDiscriminator != null
      ? String(opts.clientDiscriminator)
      : sessionContextDiscriminator({
          clientIp: opts.clientIp,
          userAgent: opts.userAgent,
          apiKeyId: opts.apiKeyId,
        })
  const firstUserIdentity = String(opts.firstUserIdentity || '')
  if (stableSessionMaterial(accountId, discriminator, firstUserIdentity)) {
    return uuidFromSeed(STABLE_SESSION_SEED + buildStableSessionSeed(accountId, discriminator, firstUserIdentity))
  }
  return crypto.randomUUID()
}

/**
 * Derives a slot-isolated parent session UUID when a sub-agent hop switches slots,
 * keeping parent/child correlation consistent inside the target slot while severing
 * cross-slot linkage. Depends only on `(parentSessionId, accountId, vmId, parentEpoch)`
 * (or `sessionIdSeed` + `parentEpoch`), never child `outboundSessionId`.
 */
export function derivePurifiedParentSessionId(
  parentSessionId,
  { accountId = '', vmId = '', parentEpoch = '', sessionIdSeed = '' } = {},
) {
  const parent = String(parentSessionId || '').trim()
  if (!parent) return ''
  const cleanSeed = String(sessionIdSeed || '').trim()
  if (cleanSeed) {
    return deriveAccountSlotSessionId({
      sessionIdSeed: cleanSeed,
      clientSessionId: parent,
      vmId,
      slotEpoch: Number.isInteger(parentEpoch) && parentEpoch >= 0 ? parentEpoch : 0,
    })
  }
  const epochTag = parentEpoch === '' || parentEpoch == null ? '' : String(parentEpoch).trim()
  const scope = `${String(accountId || '').trim()}|${String(vmId || '').trim()}${epochTag ? `#${epochTag}` : ''}`
  return uuidFromSeed(`${PURIFIED_PARENT_SESSION_SEED}${scope}#${parent}`)
}

/**
 * rebuild (default): same VM + same account reuses the sticky outbound id;
 * otherwise mint from inbound A (or the stable seed) + epoch.
 * passthrough keeps the old official-keeps-A / unofficial-hash behavior unless
 * `slotSwitched` is true or `sessionIdSeed` is active (always bypassed under `strictPassthrough`).
 */
export function resolveOutboundSessionId(callerSession, opts = {}) {
  const caller = String(callerSession || '').trim()
  if (opts.strictPassthrough === true) return resolvePassthroughOutboundSessionId(caller, opts)

  const mode = opts.mode || outboundSessionMode(opts.routing)
  const boundSessionId = String(opts.boundSessionId || '').trim()
  const boundVmId = String(opts.boundVmId || '').trim()
  const vmId = String(opts.vmId || '').trim()
  const boundAccountId = String(opts.boundAccountId || '').trim()
  const accountId = String(opts.accountId || '').trim()
  const sameVm = Boolean(boundVmId && vmId && boundVmId === vmId)
  const sameAccount = !boundAccountId || !accountId || boundAccountId === accountId
  const slotSwitched = opts.slotSwitched === true
  const sessionPurified = opts.sessionPurified === true || slotSwitched

  if (boundSessionId && sameVm && sameAccount && !slotSwitched && (mode !== 'passthrough' || sessionPurified)) {
    return boundSessionId
  }

  const cleanSessionIdSeed = String(opts.sessionIdSeed || '').trim()
  if (mode === 'passthrough' && !slotSwitched && !cleanSessionIdSeed) {
    return resolvePassthroughOutboundSessionId(caller, opts)
  }

  const discriminator =
    opts.clientDiscriminator != null
      ? String(opts.clientDiscriminator)
      : sessionContextDiscriminator({
          clientIp: opts.clientIp,
          userAgent: opts.userAgent,
          apiKeyId: opts.apiKeyId,
        })
  const firstUserIdentity = String(opts.firstUserIdentity || '')
  const baseIdentity = caller || buildStableSessionSeed(accountId, discriminator, firstUserIdentity)

  if (cleanSessionIdSeed) {
    const resolvedEpoch =
      Number.isInteger(opts.slotEpoch) && opts.slotEpoch >= 0
        ? opts.slotEpoch
        : Number.isInteger(opts.epoch) && opts.epoch >= 0
          ? opts.epoch
          : 0
    return deriveAccountSlotSessionId({
      sessionIdSeed: cleanSessionIdSeed,
      clientSessionId: baseIdentity || crypto.randomUUID(),
      vmId,
      slotEpoch: resolvedEpoch,
    })
  }

  if (slotSwitched && mode === 'passthrough') {
    const purifiedSeed = `${accountId}|${vmId}|${baseIdentity || crypto.randomUUID()}`
    return rebuildOutboundSession({ identity: purifiedSeed, epoch: opts.epoch ?? 'pending' })
  }
  if (caller || stableSessionMaterial(accountId, discriminator, firstUserIdentity)) {
    return rebuildOutboundSession({ identity: baseIdentity, epoch: opts.epoch ?? 'pending' })
  }
  return crypto.randomUUID()
}

/**
 * Slot device + credential account + resolved outbound session.
 */
export function applyCrsIdentityReplace(body, identity, inbound = {}, reqHeaders = {}, opts = {}) {
  const out = { ...(body || {}) }
  delete out.settings
  delete out.claude_settings
  delete out.env
  delete out.user
  delete out.user_id
  delete out.machine_id
  delete out.machineId
  delete out.meachine_id
  delete out.meachineId
  delete out.device_id
  delete out.deviceId

  const raw = inbound?.metadata?.user_id || body?.metadata?.user_id
  const parsed = parseUserId(raw) || {}
  const deviceId = identity.deviceId || identity.machineId || ''
  const accountUuid = identity.accountUuid || parsed.account_uuid || ''
  const officialClient = opts.officialClient === true
  const sessionId =
    String(opts.sessionId || '').trim() ||
    resolveOutboundSessionId(extractCallerSession({ inbound, body, headers: reqHeaders }), {
      officialClient,
      mode: opts.mode,
      routing: opts.routing,
      accountId: opts.accountId || identity?.accountId || identity?.vmId || '',
      boundSessionId: opts.boundSessionId,
      boundAccountId: opts.boundAccountId,
      boundVmId: opts.boundVmId,
      vmId: opts.vmId || identity?.vmId || '',
      epoch: opts.epoch,
      slotEpoch: opts.slotEpoch,
      slotSwitched: opts.slotSwitched === true,
      sessionPurified: opts.sessionPurified === true,
      strictPassthrough: opts.strictPassthrough === true,
      sessionIdSeed: opts.sessionIdSeed,
      clientDiscriminator: opts.clientDiscriminator,
      clientIp: opts.clientIp,
      userAgent: opts.userAgent || headerValue(reqHeaders, 'user-agent'),
      apiKeyId: opts.apiKeyId,
      firstUserIdentity: opts.firstUserIdentity,
    })

  const md = {}
  if (out.metadata && typeof out.metadata === 'object') {
    for (const [k, v] of Object.entries(out.metadata)) {
      if (/user|me?achine|device|host|tz|timezone|locale|setting|session_source|email/i.test(k)) continue
      md[k] = v
    }
  }
  md.user_id = formatMetadataUserId({
    deviceId,
    accountUuid,
    sessionId,
  })
  out.metadata = md
  return out
}
