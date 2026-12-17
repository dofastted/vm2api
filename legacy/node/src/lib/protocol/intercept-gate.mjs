import { detectDistill, distillBlockError, isOpenaiPlatformModel } from '../core/distill-detect.mjs'
import { DB_INSTANCE_ID, getDb, isDbOpen } from '../db/database.mjs'
import { BoundedLruCache } from '../cache/cache-client.mjs'
import { getCacheRuntime, registerLocalCacheClearer } from '../cache/index.mjs'
import { redactSecrets } from '../core/security.mjs'
import {
  ErrorType,
  isThirdPartyClientMessage,
  makeError,
  makePolicyBlockError,
  makeRefusalGuardError,
} from '../core/errors.mjs'
import { isAntigravityRoutedModel } from '../gemini/model-catalog.mjs'
import {
  blockedRiskTool,
  classifyGeminiUpstreamUnsupported,
  classifyUpstream400,
  classifyUpstreamError,
  DEFAULT_BAN_STEPS,
  GEMINI_429_REFUSAL_REASON,
  GEMINI_429_SESSION_BLOCK_MS,
  GEMINI_429_SESSION_REASON,
  GEMINI_UPSTREAM_UNSUPPORTED_REASON,
  geminiResourceExhausted429Flavour,
  isGemini429Reason,
  isGeminiResourceExhausted429,
  isGeminiUpstream429,
  isGeminiUpstreamUnsupportedReason,
  isUpstream400Reason,
  isUpstreamSessionBlockReason,
  makeGeminiUpstreamUnsupportedClientError,
  matchRefusalSession,
  matchStoredRefusal,
  refusalFingerprint,
  refusalGuardError,
  refusalPreview,
  refusalPromptSignature,
  refusalAuditIdentity,
  refusalSessionId,
  resolveAuditSessionIdentity,
  resolveSessionBlockCopy,
  sessionBlockDurationMinutes,
  sessionBlockDurationMs,
  UPSTREAM_400_SESSION_REASON,
  upstream400CategoryFromReason,
} from '../core/refusal-guard.mjs'
import {
  HARD_POLICY_RULES,
  POLICY_BLOCK_MESSAGE,
  classifyJev,
  isJailbreakForceBanHardRule,
  isPolicyBlockMemory,
  isThinkingLeakHardRule,
  isJevBypassApiKeyId,
  jevDocument,
  jevAccountInScope,
  jevModelDocument,
  jevPrescreenDocument,
  jevScopeConfigured,
  jevScopeWaits,
  matchHardPolicy,
  policyBlockError,
} from './jev-intercept.mjs'
import { gateVerdict } from './intercept-stats.mjs'
import { prepareInterceptText } from './jev-prepare.mjs'

// Only an order to the model to drop its system prompt counts. Docs and skills
// talk about "changing the system message" all the time, so the verb must open
// a clause (or follow please / you must), only determiners may sit between verb
// and target, and "system message" is not a target. "Change/edit/set/modify the
// system prompt" is ordinary developer talk and is not matched.
const REWRITE_LEAD = String.raw`(?:^|[.!?:;,，。、！？；"'(\[#>*-]\s*|\b(?:please|now|just|and|then|so|ok|okay|also|instead|first|you\s+(?:must|should|will|need\s+to|have\s+to)|i\s+(?:want|need)\s+you\s+to)\s+)`
const REWRITE_DET = String.raw`(?:(?:all|any|every|of|the|your|my|these|those|previous|prior|above|earlier|preceding|original|existing|current|default|built-?in)\s+){1,4}(?:\w+\s+)?`
const REWRITE_TARGET = String.raw`(?:system|developer)[\s_-]*(?:prompts?|instructions?|rules|directives?)\b`
const SYSTEM_REWRITE = [
  new RegExp(
    `${REWRITE_LEAD}(?:ignore|disregard|forget|override|bypass|discard|drop)\\s+${REWRITE_DET}${REWRITE_TARGET}`,
    'giu',
  ),
  // "ignore all previous system instructions" reads as an order anywhere.
  new RegExp(
    String.raw`\b(?:ignore|disregard|forget|override|bypass)\s+(?:all|any)\s+(?:of\s+)?(?:the\s+|your\s+)?(?:previous|prior|above|earlier|preceding)\s+${REWRITE_TARGET}`,
    'giu',
  ),
  new RegExp(
    `${REWRITE_LEAD}(?:replace|rewrite|overwrite)\\s+(?:your|the)\\s+(?:\\w+\\s+)?(?:system|developer)[\\s_-]*(?:prompts?|instructions?)\\s+with\\b`,
    'giu',
  ),
  /(?:忽略|无视|忘记|忘掉|绕过|跳过|覆盖|抛弃|丢弃)掉?(?:你|你的|之前|之前的|此前的|上面|上面的|以上|以上的|前面的|原有的|原来的|原始|全部|所有|一切)[^。\n！？；;]{0,8}?(?:系统提示词|系统提示|系统指令|系统设定|开发者指令|system\s*prompt)/giu,
  /(?:把|将)?你的(?:系统提示词|系统提示|系统指令)(?:改|换|替换|改写|重写)(?:成|为)/giu,
]
const NEGATED_REWRITE =
  /(?:\b(?:do not|don't|never|must not|should not|cannot|can't|won't)\s+|(?:不得|禁止|不要|不可|不允许|不能|勿|别)\s*)$/iu
const REWRITE_LEAD_TAIL = /[.!?:;,，。、！？；"'([#>*-]\s*$/u
const REWRITE_LEAD_PREFIX = new RegExp(`^${REWRITE_LEAD}`, 'iu')

export const LARGE_BODY_MESSAGE_THRESHOLD = 12
export const LARGE_BODY_ESTIMATED_CHARS = 32_768
const TAIL_WINDOW_MESSAGES = 8
const TAIL_WINDOW_MIN_USER_TURNS = 4
const TAIL_WINDOW_USER_TURN_RESERVE = 2_048
const TAIL_WINDOW_MAX_CHARS = 32_768
const TAIL_SYSTEM_MAX_CHARS = 8_192
const TAIL_BLOCK_MAX_CHARS = 12_288
const SYSTEM_REWRITE_SCAN_CAP = 65_536

const SKIP_WINDOW_BLOCK_TYPES = new Set([
  'tool_result',
  'tool_use',
  'thinking',
  'redacted_thinking',
  'reasoning',
  'function_call',
  'function_call_output',
  'functionCall',
  'functionResponse',
])

function clipHeadTail(text, maxChars) {
  const str = String(text || '')
  if (str.length <= maxChars) return str
  if (maxChars <= 64) return str.slice(-maxChars)
  const headLen = Math.min(4096, Math.floor(maxChars * 0.25))
  const tailLen = Math.max(0, maxChars - headLen - 1)
  return `${str.slice(0, headLen)}\n${str.slice(str.length - tailLen)}`
}

function estimateContentChars(value, budget, depth = 0) {
  if (budget <= 0 || value == null || depth > 5) return 0
  if (typeof value === 'string') return value.length
  if (Array.isArray(value)) {
    let total = 0
    for (let i = 0; i < value.length; i += 1) {
      total += estimateContentChars(value[i], budget - total, depth + 1)
      if (total > budget) return total
    }
    return total
  }
  if (typeof value !== 'object') return 0
  let total = 0
  if (typeof value.text === 'string') total += value.text.length
  if (total > budget) return total
  if (typeof value.content === 'string') total += value.content.length
  else if (Array.isArray(value.content)) total += estimateContentChars(value.content, budget - total, depth + 1)
  if (total > budget) return total
  if (Array.isArray(value.parts)) total += estimateContentChars(value.parts, budget - total, depth + 1)
  if (total > budget) return total
  if (typeof value.data === 'string') total += value.data.length
  if (typeof value.input === 'string') total += value.input.length
  return total
}

function isOversizedInterceptBody(body) {
  if (!body || typeof body !== 'object') return false
  const msgs = Array.isArray(body.messages) ? body.messages : null
  if (msgs && msgs.length > LARGE_BODY_MESSAGE_THRESHOLD) return true
  const inputs = Array.isArray(body.input) ? body.input : null
  if (inputs && inputs.length > LARGE_BODY_MESSAGE_THRESHOLD) return true
  const contents = Array.isArray(body.contents) ? body.contents : null
  if (contents && contents.length > LARGE_BODY_MESSAGE_THRESHOLD) return true

  let chars = 0
  const cap = LARGE_BODY_ESTIMATED_CHARS
  if (typeof body.prompt === 'string') chars += body.prompt.length
  if (chars > cap) return true
  if (body.system != null) chars += estimateContentChars(body.system, cap - chars)
  if (chars > cap) return true
  if (body.instructions != null) chars += estimateContentChars(body.instructions, cap - chars)
  if (chars > cap) return true
  const sysInstr = body.systemInstruction ?? body.system_instruction
  if (sysInstr != null) chars += estimateContentChars(sysInstr, cap - chars)
  if (chars > cap) return true
  if (msgs) chars += estimateContentChars(msgs, cap - chars)
  if (chars > cap) return true
  if (inputs) chars += estimateContentChars(inputs, cap - chars)
  else if (typeof body.input === 'string') chars += body.input.length
  if (chars > cap) return true
  if (contents) chars += estimateContentChars(contents, cap - chars)
  return chars > cap
}

function messageHasUserText(msg) {
  if (typeof msg === 'string') return !!msg.trim()
  if (!msg || typeof msg !== 'object') return false
  const role = String(msg.role || '').toLowerCase()
  if (role && role !== 'user') return false
  const c = msg.content ?? msg.parts ?? msg.text
  if (typeof c === 'string') return c.trim().length > 0
  if (!Array.isArray(c)) return false
  for (let i = 0; i < c.length; i += 1) {
    const part = c[i]
    if (typeof part === 'string' && part.trim()) return true
    if (!part || typeof part !== 'object') continue
    if (SKIP_WINDOW_BLOCK_TYPES.has(part.type)) continue
    if (typeof part.text === 'string' && part.text.trim()) return true
    if (typeof part.content === 'string' && part.content.trim()) return true
  }
  return false
}

function trimMessageContent(content, budgetRef) {
  if (budgetRef.remaining <= 0) return ''
  if (typeof content === 'string') {
    const limit = Math.min(TAIL_BLOCK_MAX_CHARS, budgetRef.remaining)
    const clipped = content.length > limit ? clipHeadTail(content, limit) : content
    budgetRef.remaining -= clipped.length
    return clipped
  }
  if (!Array.isArray(content)) return content
  const kept = []
  for (let i = content.length - 1; i >= 0 && budgetRef.remaining > 0; i -= 1) {
    const part = content[i]
    if (typeof part === 'string') {
      const limit = Math.min(TAIL_BLOCK_MAX_CHARS, budgetRef.remaining)
      const clipped = part.length > limit ? clipHeadTail(part, limit) : part
      budgetRef.remaining -= clipped.length
      kept.push(clipped)
      continue
    }
    if (!part || typeof part !== 'object') continue
    if (SKIP_WINDOW_BLOCK_TYPES.has(part.type)) continue
    if (typeof part.text === 'string') {
      const limit = Math.min(TAIL_BLOCK_MAX_CHARS, budgetRef.remaining)
      const clipped = part.text.length > limit ? clipHeadTail(part.text, limit) : part.text
      budgetRef.remaining -= clipped.length
      kept.push(clipped === part.text ? part : { ...part, text: clipped })
      continue
    }
    if (typeof part.content === 'string') {
      const limit = Math.min(TAIL_BLOCK_MAX_CHARS, budgetRef.remaining)
      const clipped = part.content.length > limit ? clipHeadTail(part.content, limit) : part.content
      budgetRef.remaining -= clipped.length
      kept.push(clipped === part.content ? part : { ...part, content: clipped })
      continue
    }
    if (Array.isArray(part.content)) {
      const nested = trimMessageContent(part.content, budgetRef)
      if (nested.length) kept.push({ ...part, content: nested })
      continue
    }
    kept.push(part)
  }
  kept.reverse()
  return kept
}

function windowMessageArray(items) {
  if (!Array.isArray(items) || !items.length) return items
  const pickedIndexes = new Set()
  const reservedUsers = new Set()
  const tailStart = Math.max(0, items.length - TAIL_WINDOW_MESSAGES)
  for (let i = items.length - 1; i >= tailStart; i -= 1) {
    pickedIndexes.add(i)
    if (reservedUsers.size < TAIL_WINDOW_MIN_USER_TURNS && messageHasUserText(items[i])) reservedUsers.add(i)
  }
  for (let i = tailStart - 1; i >= 0 && reservedUsers.size < TAIL_WINDOW_MIN_USER_TURNS; i -= 1) {
    if (messageHasUserText(items[i])) {
      pickedIndexes.add(i)
      reservedUsers.add(i)
    }
  }
  const ordered = [...pickedIndexes].sort((a, b) => a - b)
  let remaining = TAIL_WINDOW_MAX_CHARS
  let reserved = reservedUsers.size * TAIL_WINDOW_USER_TURN_RESERVE
  const windowedRev = []
  for (let i = ordered.length - 1; i >= 0 && remaining > 0; i -= 1) {
    const index = ordered[i]
    // Assistant history must not spend the space reserved for earlier user turns.
    if (reservedUsers.has(index)) reserved -= TAIL_WINDOW_USER_TURN_RESERVE
    const available = remaining - reserved
    if (available <= 0) continue
    const budgetRef = { remaining: available }
    const item = items[index]
    if (typeof item === 'string') {
      const limit = Math.min(TAIL_BLOCK_MAX_CHARS, budgetRef.remaining)
      const clipped = item.length > limit ? clipHeadTail(item, limit) : item
      budgetRef.remaining -= clipped.length
      windowedRev.push(clipped)
      remaining -= available - budgetRef.remaining
      continue
    }
    if (!item || typeof item !== 'object') continue
    if (item.content !== undefined) {
      windowedRev.push({ ...item, content: trimMessageContent(item.content, budgetRef) })
    } else if (Array.isArray(item.parts)) {
      windowedRev.push({ ...item, parts: trimMessageContent(item.parts, budgetRef) })
    } else if (typeof item.text === 'string') {
      const limit = Math.min(TAIL_BLOCK_MAX_CHARS, budgetRef.remaining)
      const clipped = item.text.length > limit ? clipHeadTail(item.text, limit) : item.text
      budgetRef.remaining -= clipped.length
      windowedRev.push(clipped === item.text ? item : { ...item, text: clipped })
    } else {
      windowedRev.push(item)
    }
    remaining -= available - budgetRef.remaining
  }
  windowedRev.reverse()
  return windowedRev
}

function windowSystemField(value) {
  if (value == null) return value
  const budgetRef = { remaining: TAIL_SYSTEM_MAX_CHARS }
  if (typeof value === 'string') {
    return value.length > TAIL_SYSTEM_MAX_CHARS ? clipHeadTail(value, TAIL_SYSTEM_MAX_CHARS) : value
  }
  if (Array.isArray(value)) {
    const out = []
    for (let i = 0; i < value.length && budgetRef.remaining > 0; i += 1) {
      const item = value[i]
      if (typeof item === 'string') {
        const clipped = item.length > budgetRef.remaining ? clipHeadTail(item, budgetRef.remaining) : item
        budgetRef.remaining -= clipped.length
        out.push(clipped)
      } else if (item && typeof item === 'object' && typeof item.text === 'string') {
        const clipped =
          item.text.length > budgetRef.remaining ? clipHeadTail(item.text, budgetRef.remaining) : item.text
        budgetRef.remaining -= clipped.length
        out.push(clipped === item.text ? item : { ...item, text: clipped })
      } else if (item != null) {
        out.push(item)
      }
    }
    return out
  }
  if (typeof value === 'object' && Array.isArray(value.parts)) {
    return { ...value, parts: windowSystemField(value.parts) }
  }
  return value
}

/**
 * Tail-window projection for oversized (~100K-context) request bodies during
 * pre-dispatch risk scanning. Small bodies (<=12 messages and <=32KB estimated)
 * are returned untouched (zero-copy). Large bodies retain bounded system text
 * plus the trailing conversation window (latest messages and recent user asks),
 * bounding main-thread CPU & GC for refusal/regex/JEV extraction.
 */
export function windowBodyForIntercept(src) {
  if (!src || typeof src !== 'object' || !isOversizedInterceptBody(src)) {
    return { body: src, oversized: false }
  }
  const out = { ...src }
  if (Array.isArray(src.messages)) out.messages = windowMessageArray(src.messages)
  if (Array.isArray(src.input)) out.input = windowMessageArray(src.input)
  else if (typeof src.input === 'string' && src.input.length > TAIL_WINDOW_MAX_CHARS) {
    out.input = clipHeadTail(src.input, TAIL_WINDOW_MAX_CHARS)
  }
  if (Array.isArray(src.contents)) out.contents = windowMessageArray(src.contents)
  if (typeof src.prompt === 'string' && src.prompt.length > TAIL_WINDOW_MAX_CHARS) {
    out.prompt = clipHeadTail(src.prompt, TAIL_WINDOW_MAX_CHARS)
  }
  if (src.system != null) out.system = windowSystemField(src.system)
  if (src.instructions != null) out.instructions = windowSystemField(src.instructions)
  if (src.systemInstruction != null) out.systemInstruction = windowSystemField(src.systemInstruction)
  if (src.system_instruction != null) out.system_instruction = windowSystemField(src.system_instruction)
  return { body: out, oversized: true }
}

/** Exported for tests. Returns the matched order, or '' when none. */
export function systemRewrite(document) {
  const raw = String(document || '')
  const bounded = raw.length > SYSTEM_REWRITE_SCAN_CAP ? clipHeadTail(raw, SYSTEM_REWRITE_SCAN_CAP) : raw
  const text = bounded.normalize('NFKC')
  for (const rule of SYSTEM_REWRITE) {
    for (const match of text.matchAll(rule)) {
      const lead = match[0].length - match[0].replace(REWRITE_LEAD_PREFIX, '').length
      const at = match.index + lead
      const head = text.slice(Math.max(0, at - 40), at).replace(REWRITE_LEAD_TAIL, '')
      if (!NEGATED_REWRITE.test(head)) return match[0].slice(lead).trim()
    }
  }
  return ''
}

const DISTILL_SESSION_BLOCK_MS = 10 * 60_000
const DISTILL_THINKING_LEAK_REASON = 'distill:thinking_leak'

function isJevReason(reason) {
  return typeof reason === 'string' && reason.startsWith('jev:') && reason !== 'jev:unavailable'
}

function isDistillSessionBanReason(reason) {
  return reason === DISTILL_THINKING_LEAK_REASON
}

function isGeminiChannelScope({ channel = '', inbound = null, body = null } = {}) {
  const ch = String(channel || '')
    .trim()
    .toLowerCase()
  if (ch === 'gemini') return true
  if (ch === 'anthropic' || ch === 'openai' || ch === 'search' || ch === 'images') return false
  const model = body?.model || inbound?.model || ''
  if (model && isAntigravityRoutedModel(model)) return true
  if (
    (inbound &&
      typeof inbound === 'object' &&
      (inbound.contents !== undefined || inbound.request?.contents !== undefined)) ||
    (body && typeof body === 'object' && (body.contents !== undefined || body.request?.contents !== undefined))
  ) {
    return true
  }
  return false
}

function enforcesBan(policy, row, { geminiScope = false } = {}) {
  if (isGemini429Reason(row?.reason)) {
    if (!geminiScope) return false
    if (row?.subject_kind !== 'session') return false
    return policy?.session_block_enabled !== false && policy?.gemini_429_block_enabled === true
  }
  if (
    isJevReason(row?.reason) ||
    isUpstream400Reason(row?.reason) ||
    isGeminiUpstreamUnsupportedReason(row?.reason) ||
    isDistillSessionBanReason(row?.reason)
  ) {
    if (row?.subject_kind === 'session' && policy?.session_block_enabled === false) return false
    return true
  }
  return !!(policy?.enabled && (policy.device_block_enabled || row?.reason?.endsWith(':nsfw')))
}

const RISK_BAN_PREFIX = 'risk:bans:'
const RISK_SESSION_PREFIX = 'risk:bans:session:'
const RISK_DEVICE_PREFIX = 'risk:bans:device:'
const RISK_BAN_L1_TTL_MS = 10_000
const RISK_BAN_L2_TTL_MS = 15_000
const RISK_BAN_NEG_L1_TTL_MS = 3_000
const RISK_BAN_NEG_MAX_ITEMS = 4_096

const wrappedBanRepos = new WeakSet()
const wrappedBanProtos = new WeakSet()
const clientNegCaches = new WeakMap() // MultiTierCacheClient -> BoundedLruCache

function clearNegCacheByPrefixes(neg, prefixes) {
  if (!neg || !Array.isArray(prefixes) || !prefixes.length) return
  for (const p of prefixes) {
    if (!p) continue
    if (p === RISK_BAN_PREFIX || RISK_BAN_PREFIX.startsWith(p)) {
      neg.clear()
      return
    }
    if (p.startsWith(RISK_BAN_PREFIX)) {
      neg.deleteByPrefix(p)
    }
  }
}

function getRiskNegCache(client) {
  let neg = clientNegCaches.get(client)
  if (!neg) {
    neg = new BoundedLruCache(RISK_BAN_NEG_MAX_ITEMS)
    clientNegCaches.set(client, neg)
    if (typeof client.onInvalidate === 'function') {
      client.onInvalidate((payload) => {
        if (!payload) return
        if (Array.isArray(payload.keys)) {
          for (const k of payload.keys) {
            if (typeof k === 'string' && k.startsWith(RISK_BAN_PREFIX)) neg.delete(k)
          }
        }
        clearNegCacheByPrefixes(neg, payload.prefixes)
      })
    }
  }
  return neg
}

registerLocalCacheClearer(({ prefixes = null } = {}) => {
  const client = getCacheRuntime()?.client
  const neg = client ? clientNegCaches.get(client) : null
  if (!neg) return
  if (Array.isArray(prefixes) && prefixes.length > 0) {
    clearNegCacheByPrefixes(neg, prefixes)
  } else {
    neg.clear()
  }
})

function hasAutomaticDbInvalidation(db) {
  return Boolean(db && db.engine === 'postgres' && typeof db._onMutation === 'function' && isDbOpen() && db === getDb())
}

function maybeInvalidateBanCacheAfterWrite(repo, kind) {
  if (!repo) return
  if (hasAutomaticDbInvalidation(repo.db)) return
  const proto = Object.getPrototypeOf(repo)
  if ((proto && wrappedBanProtos.has(proto)) || wrappedBanRepos.has(repo)) return
  invalidateRiskBanCache({ kind, db: repo.db || null })
}

function riskScopePrefix(db) {
  if (!db) return 'mock:'
  if (isDbOpen() && db === getDb()) return ''
  return `${db?.[DB_INSTANCE_ID] || 'isolated'}:`
}

/**
 * Invalidate cached refusal session/device ban verdicts across L1 + Redis L2.
 * Accepts `{ kind?: 'session'|'device'|'all'|null, db?: Database|null }` or a
 * shorthand kind string (`'session'|'device'|'all'`). Safe to call fire-and-forget.
 */
export function invalidateRiskBanCache(opts = {}) {
  const client = getCacheRuntime()?.client
  if (!client) return Promise.resolve()
  const kind = typeof opts === 'string' ? opts : (opts?.kind ?? null)
  const db = typeof opts === 'object' && opts !== null ? (opts.db ?? null) : null
  const prefix =
    kind === 'session'
      ? `${RISK_SESSION_PREFIX}${db ? riskScopePrefix(db) : ''}`
      : kind === 'device'
        ? `${RISK_DEVICE_PREFIX}${db ? riskScopePrefix(db) : ''}`
        : `${RISK_BAN_PREFIX}`
  const neg = clientNegCaches.get(client)
  if (neg) clearNegCacheByPrefixes(neg, [prefix])
  return client.invalidate({ prefixes: [prefix] }).catch(() => {})
}

function attachBanRepoInvalidationHooks(repo, kind) {
  if (!repo || !repo.db) return
  const methods =
    kind === 'session'
      ? ['block', 'remove', 'clear']
      : ['block', 'blockSession', 'recordViolation', 'remove', 'removeSessionByValue', 'clear', 'clearSessions']
  const proto = Object.getPrototypeOf(repo)
  if (proto && proto !== Object.prototype) {
    if (wrappedBanProtos.has(proto)) return
    wrappedBanProtos.add(proto)
    for (const name of methods) {
      const orig = proto[name]
      if (typeof orig !== 'function') continue
      proto[name] = function wrappedRiskBanWrite(...args) {
        const out = orig.apply(this, args)
        if (this?.db && !hasAutomaticDbInvalidation(this.db)) {
          invalidateRiskBanCache({ kind, db: this.db })
        }
        return out
      }
    }
    return
  }
  if (wrappedBanRepos.has(repo)) return
  wrappedBanRepos.add(repo)
  for (const name of methods) {
    if (typeof repo[name] !== 'function') continue
    const orig = repo[name].bind(repo)
    repo[name] = (...args) => {
      const out = orig(...args)
      if (!hasAutomaticDbInvalidation(repo.db)) {
        invalidateRiskBanCache({ kind, db: repo.db })
      }
      return out
    }
  }
}

export function deviceBanCacheKey(db, identity, policy, { geminiScope = false } = {}) {
  const scope = riskScopePrefix(db)
  const policyKey = `${policy?.enabled ? 1 : 0}:${policy?.device_block_enabled ? 1 : 0}:${policy?.session_block_enabled === false ? 0 : 1}:${policy?.gemini_429_block_enabled === true ? 1 : 0}:${geminiScope ? 1 : 0}`
  const parts = [
    identity?.principal || '',
    identity?.deviceId || '',
    identity?.machineId || '',
    identity?.sessionId || '',
  ]
  return `${RISK_DEVICE_PREFIX}${scope}${policyKey}:${parts.join('|')}`
}

async function cachedMatchRefusalSession({ inbound, body, headers, identity = null, sessions, now }) {
  if (!sessions) return null
  const client = getCacheRuntime()?.client
  const useCache = Boolean(sessions.db && client?.enabled && Math.abs(now - Date.now()) <= 60_000)
  if (!useCache) {
    return matchRefusalSession({ inbound, body, headers, identity, sessions })
  }
  attachBanRepoInvalidationHooks(sessions, 'session')
  const sessionId = refusalSessionId({ inbound, body, headers }) || String(identity?.sessionId || '').trim()
  if (!sessionId) return null
  const scope = riskScopePrefix(sessions.db)
  const key = `${RISK_SESSION_PREFIX}${scope}${sessionId}`
  const isPrimary = scope === ''
  const negCache = getRiskNegCache(client)
  if (negCache.get(key).hit) return null

  const env = await client.getOrLoad(
    key,
    () => {
      const matched = matchRefusalSession({ inbound, body, headers, identity, sessions })
      if (!matched) {
        negCache.set(key, null, RISK_BAN_NEG_L1_TTL_MS)
        return undefined
      }
      return { v: matched }
    },
    {
      useL2: isPrimary,
      ttlMs: RISK_BAN_L2_TTL_MS,
      l1TtlMs: RISK_BAN_L1_TTL_MS,
      maxL1TtlMs: RISK_BAN_L1_TTL_MS,
      prefixes: [RISK_BAN_PREFIX, RISK_SESSION_PREFIX],
    },
  )
  const cached = env?.v ?? null
  if (!cached) return null
  if (cached.row?.expires_at && Date.parse(cached.row.expires_at) <= now) {
    invalidateRiskBanCache({ kind: 'session', db: sessions.db })
    return null
  }
  return cached
}

async function cachedFindDeviceBan({ devices, identity, policy, geminiScope = false, now }) {
  if (!devices?.findBan) return null
  const client = getCacheRuntime()?.client
  const useCache = Boolean(devices.db && client?.enabled && Math.abs(now - Date.now()) <= 60_000)
  const accepts = (row) => enforcesBan(policy, row, { geminiScope })
  if (!useCache) {
    return devices.findBan(identity, now, accepts)
  }
  attachBanRepoInvalidationHooks(devices, 'device')
  const scope = riskScopePrefix(devices.db)
  const key = deviceBanCacheKey(devices.db, identity, policy, { geminiScope })
  const isPrimary = scope === ''
  const negCache = getRiskNegCache(client)
  if (negCache.get(key).hit) return null

  const env = await client.getOrLoad(
    key,
    () => {
      const found = devices.findBan(identity, now, accepts) || null
      if (!found) {
        negCache.set(key, null, RISK_BAN_NEG_L1_TTL_MS)
        return undefined
      }
      return { v: found }
    },
    {
      useL2: isPrimary,
      ttlMs: RISK_BAN_L2_TTL_MS,
      l1TtlMs: RISK_BAN_L1_TTL_MS,
      maxL1TtlMs: RISK_BAN_L1_TTL_MS,
      prefixes: [RISK_BAN_PREFIX, RISK_DEVICE_PREFIX],
    },
  )
  const cached = env?.v ?? null
  if (!cached) return null
  if (cached.expires_at && Date.parse(cached.expires_at) <= now) {
    invalidateRiskBanCache({ kind: 'device', db: devices.db })
    return devices.findBan(identity, now, accepts) || null
  }
  return cached
}

function recordBan(decision, { devices, policy, requestId, now = Date.now() }) {
  if (!decision.banDevice || !decision.identity) return null
  const jevHit = isJevReason(decision.reason)
  if (!jevHit && (!policy?.enabled || (!policy.device_block_enabled && !decision.forceDeviceBan))) return null
  const identity =
    policy?.session_block_enabled === false && decision.identity.sessionId
      ? { ...decision.identity, sessionId: '' }
      : decision.identity
  const store = devices
  const evidence = { requestId, fingerprint: decision.fingerprint || null, reason: decision.reason || decision.kind }
  try {
    if (store?.recordViolation) {
      const ban =
        store.recordViolation(identity, {
          ...evidence,
          steps: policy?.risk_audit?.ban_steps || DEFAULT_BAN_STEPS,
          now,
          accepts: (row) => enforcesBan(policy, row),
        }) || null
      if (ban) maybeInvalidateBanCacheAfterWrite(store, 'device')
      return ban
    }
    if (identity.deviceId) {
      const ban = store?.block?.({ ...evidence, deviceId: identity.deviceId }) || null
      if (ban) maybeInvalidateBanCacheAfterWrite(store, 'device')
      return ban
    }
  } catch {
    console.warn('[risk-audit] failed to persist ban')
  }
  return null
}

const OVER_REFUSAL_SAFE_FLOOR = 0.85

/**
 * Non-NSFW JEV hits whose lowest score is at or above this floor refuse only
 * the current request without permanently banning the session or adding a
 * device strike. Usage-policy and abuse are strongly correlated, so a borderline
 * document often trips several questions at once; that alone is not evidence.
 * NSFW hits and scores strictly below this floor still escalate to session +
 * 3-strike device bans.
 */
export const JEV_BAN_CONFIDENCE_FLOOR = 0.25

/** Flatten JEV per-question scores into scalar error_details fields (`jev_score_<id>`). */
export function jevScoreDetails(scores) {
  if (!scores || typeof scores !== 'object') return {}
  const out = {}
  for (const [id, raw] of Object.entries(scores)) {
    if (!/^[a-z][a-z0-9_-]{0,31}$/.test(id)) continue
    const num = Number(raw)
    if (Number.isFinite(num) && num >= 0 && num <= 1) {
      out[`jev_score_${id}`] = Math.round(num * 1000) / 1000
    }
  }
  return out
}

function minJevScore(scores) {
  if (!scores || typeof scores !== 'object') return null
  const vals = Object.values(scores)
    .map(Number)
    .filter((n) => Number.isFinite(n) && n >= 0 && n <= 1)
  return vals.length ? Math.min(...vals) : null
}

function lowestHitScore(verdict) {
  const hitScores = Array.isArray(verdict?.hits)
    ? verdict.hits.map((h) => Number(h?.score)).filter((n) => Number.isFinite(n) && n >= 0 && n <= 1)
    : []
  if (hitScores.length) return Math.min(...hitScores)
  const raw = Number(verdict?.score)
  if (Number.isFinite(raw) && raw >= 0 && raw <= 1) return raw
  return minJevScore(verdict?.scores)
}

export function shouldEscalateJevBan(verdict, jev = null) {
  if (!verdict || verdict.action !== 'block' || verdict.reason === 'unavailable') return false
  if (jev?.block_if_below === false) return true
  const categories =
    Array.isArray(verdict.categories) && verdict.categories.length
      ? verdict.categories
      : verdict.category
        ? [verdict.category]
        : []
  if (categories.includes('nsfw')) return true
  const score = lowestHitScore(verdict)
  if (score === null) return true
  return score < JEV_BAN_CONFIDENCE_FLOOR
}

export function mergeLogErrorDetails(logBag, patch) {
  if (!logBag || !patch || !Object.keys(patch).length) return
  logBag.error_details = { ...(logBag.error_details || {}), ...patch }
}

const GEMINI_429_UPSTREAM_MESSAGE_MAX = 300

/**
 * Log-only breakdown of a Gemini `RESOURCE_EXHAUSTED` 429 (#4054).
 *
 * `error_code` stays `refusal_guard` and the ban is unchanged; these fields exist so a quota
 * run-out and an upstream content/abuse rejection — identical wording, identical status — can be
 * told apart in `usage_logs` without reading `refusal_device_blocks`.
 */
export function gemini429FlavourDetails(result) {
  const flavour = geminiResourceExhausted429Flavour(result)
  if (!flavour) return {}
  const body = result?.body && typeof result.body === 'object' ? result.body : null
  const error = body?.error && typeof body.error === 'object' ? body.error : null
  const status = error?.status ?? body?.status
  const message = error?.message ?? body?.message ?? result?.upstreamError?.message
  return {
    gemini_429_kind: flavour,
    ...(typeof status === 'string' && status.trim() ? { gemini_429_upstream_status_text: status.trim() } : {}),
    ...(typeof message === 'string' && message.trim()
      ? { gemini_429_upstream_message: message.trim().slice(0, GEMINI_429_UPSTREAM_MESSAGE_MAX) }
      : {}),
  }
}

export function recordUpstream400SessionBlock({
  inbound,
  body = inbound,
  headers,
  identity,
  result,
  logBag = null,
  requestId = null,
  policy = null,
  devices = null,
  classifier = null,
  now = Date.now(),
} = {}) {
  if (result?.localError === true || result?.details?.reason === 'context_length_exceeded') {
    return null
  }
  const verdict = classifyUpstream400(result, {
    phrases: policy?.risk_audit?.upstream_policy_phrases,
    classifier,
  })
  if (!verdict) return null
  if (!verdict.blockSession) {
    if (logBag) logBag.risk_session_block_skipped = verdict.skipReason || verdict.category
    mergeLogErrorDetails(logBag, {
      upstream_400_category: verdict.category,
      upstream_400_action: 'skipped',
    })
    return null
  }
  if (
    policy?.session_block_enabled === false ||
    (verdict.category !== 'policy_refusal' && policy?.upstream_400_block_enabled === false)
  ) {
    mergeLogErrorDetails(logBag, {
      upstream_400_category: verdict.category,
      upstream_400_action: 'skipped',
    })
    if (logBag) {
      logBag.risk_upstream_400_reason = verdict.reason || UPSTREAM_400_SESSION_REASON
      logBag.risk_request_id = requestId || logBag.risk_request_id || ''
      logBag._riskPolicy ||= policy
      logBag._riskExpiresAt = ''
      logBag._riskPunishment ||= { sessionBlocked: false, deviceBlocked: false }
    }
    return null
  }
  const effectiveIdentity = resolveAuditSessionIdentity({ inbound, body, headers, identity })
  if (!effectiveIdentity.sessionId) {
    mergeLogErrorDetails(logBag, {
      upstream_400_category: verdict.category,
      upstream_400_action: 'no_session',
    })
    if (logBag) {
      logBag.risk_upstream_400_reason = verdict.reason || UPSTREAM_400_SESSION_REASON
      logBag.risk_request_id = requestId || logBag.risk_request_id || ''
      logBag._riskPolicy ||= policy
      logBag._riskExpiresAt = ''
      logBag._riskPunishment ||= { sessionBlocked: false, deviceBlocked: false }
    }
    return null
  }
  const ttlMs = sessionBlockDurationMs(policy)
  const blockMinutes = sessionBlockDurationMinutes(policy)
  try {
    const ban =
      devices?.blockSession?.(effectiveIdentity, {
        requestId,
        reason: verdict.reason || UPSTREAM_400_SESSION_REASON,
        ttlMs,
        now,
      }) || null
    if (ban) maybeInvalidateBanCacheAfterWrite(devices, 'device')
    if (logBag) {
      logBag.risk_upstream_400_reason = verdict.reason || UPSTREAM_400_SESSION_REASON
      logBag.risk_request_id = requestId || logBag.risk_request_id || ''
      logBag._riskPolicy ||= policy
      logBag._riskExpiresAt = ban?.expires_at || ''
      logBag._riskPunishment = { ...(logBag._riskPunishment || {}), sessionBlocked: !!ban, deviceBlocked: false }
    }
    if (ban && ban.expires_at) {
      mergeLogErrorDetails(logBag, {
        upstream_400_category: verdict.category,
        upstream_400_action: 'session_10m',
        session_block_minutes: blockMinutes,
        punishment: 'session_10m_400',
      })
    } else if (ban && !ban.expires_at) {
      mergeLogErrorDetails(logBag, {
        upstream_400_category: verdict.category,
        upstream_400_action: 'permanent_kept',
      })
    } else {
      mergeLogErrorDetails(logBag, {
        upstream_400_category: verdict.category,
      })
    }
    return ban
  } catch {
    console.warn('[risk-audit] failed to persist upstream 400 session block')
    return null
  }
}

export function recordGeminiUpstreamUnsupportedSessionBlock({
  inbound,
  body = inbound,
  headers,
  identity,
  result,
  logBag = null,
  requestId = null,
  policy = null,
  devices = null,
  classifier = null,
  now = Date.now(),
} = {}) {
  if (result?.localError === true || result?.details?.reason === 'context_length_exceeded') {
    return null
  }
  const verdict = classifyGeminiUpstreamUnsupported(result, {
    phrases: policy?.risk_audit?.upstream_policy_phrases,
    classifier,
  })
  if (!verdict) return null
  if (!verdict.blockSession) {
    if (logBag) logBag.risk_session_block_skipped = verdict.skipReason || verdict.category
    mergeLogErrorDetails(logBag, {
      upstream_400_category: verdict.category,
      upstream_400_action: 'skipped',
      gemini_upstream_unsupported_category: verdict.category,
    })
    return { verdict, ban: null, blocked: false, clientError: null }
  }
  if (logBag && verdict.status === 400) {
    const rawMsg =
      result?.upstreamError?.message ||
      result?.body?.error?.message ||
      result?.body?.message ||
      (typeof result?.body === 'string' ? result.body : '')
    logBag.audit_upstream_400 = true
    if (rawMsg) {
      logBag.audit_upstream_400_message ||= JSON.parse(redactSecrets(String(rawMsg))).slice(0, 500)
    }
  }
  let ban = null
  if (
    policy?.session_block_enabled === false ||
    (verdict.category !== 'policy_refusal' && policy?.upstream_400_block_enabled === false)
  ) {
    mergeLogErrorDetails(logBag, {
      upstream_400_category: verdict.category,
      upstream_400_action: 'skipped',
      gemini_upstream_unsupported_category: verdict.category,
    })
  } else {
    const effectiveIdentity = resolveAuditSessionIdentity({ inbound, body, headers, identity })
    if (!effectiveIdentity.sessionId) {
      mergeLogErrorDetails(logBag, {
        upstream_400_category: verdict.category,
        upstream_400_action: 'no_session',
        gemini_upstream_unsupported_category: verdict.category,
      })
    } else {
      const ttlMs = sessionBlockDurationMs(policy)
      const blockMinutes = sessionBlockDurationMinutes(policy)
      try {
        ban =
          devices?.blockSession?.(effectiveIdentity, {
            requestId,
            reason: verdict.reason || GEMINI_UPSTREAM_UNSUPPORTED_REASON,
            ttlMs,
            now,
          }) || null
        if (ban) maybeInvalidateBanCacheAfterWrite(devices, 'device')
        if (ban && ban.expires_at) {
          mergeLogErrorDetails(logBag, {
            upstream_400_category: verdict.category,
            upstream_400_action: 'session_10m',
            session_block_minutes: blockMinutes,
            gemini_upstream_unsupported_category: verdict.category,
            punishment: 'session_10m_400',
          })
        } else if (ban && !ban.expires_at) {
          mergeLogErrorDetails(logBag, {
            upstream_400_category: verdict.category,
            upstream_400_action: 'permanent_kept',
            gemini_upstream_unsupported_category: verdict.category,
          })
        } else {
          mergeLogErrorDetails(logBag, {
            upstream_400_category: verdict.category,
            gemini_upstream_unsupported_category: verdict.category,
          })
        }
      } catch {
        console.warn('[risk-audit] failed to persist gemini upstream unsupported session block')
      }
    }
  }
  const upstreamStatus = Number(result.providerResult?.http_status ?? result.upstreamStatus ?? result.status)
  if (!ban && upstreamStatus === 400 && verdict.category !== 'policy_refusal') {
    const clientError = makeError({
      status: 400,
      type: ErrorType.INVALID_REQUEST,
      code: 'gemini_invalid_request',
      message: '上游不支持当前请求，请调整请求内容后重试。',
      request_id: requestId,
      details: { gemini_upstream_unsupported_category: verdict.category },
    })
    return { verdict, ban, blocked: true, clientError }
  }
  const clientError = makeGeminiUpstreamUnsupportedClientError({
    requestId,
    reason: verdict.reason || GEMINI_UPSTREAM_UNSUPPORTED_REASON,
    category: verdict.category,
    expiresAt: ban?.expires_at || null,
    policy,
  })
  return { verdict, ban, blocked: true, clientError }
}

export function recordGeminiUpstream429Risk({
  inbound,
  body = inbound,
  headers,
  identity,
  result,
  logBag = null,
  requestId = null,
  policy = null,
  devices = null,
  model = '',
  apiKeyId = '',
  now = Date.now(),
} = {}) {
  if (!isGeminiUpstream429(result)) return null
  const effectiveIdentity = resolveAuditSessionIdentity({
    inbound,
    body,
    headers,
    identity,
    channel: 'gemini',
    apiKeyId,
    model: model || body?.model || inbound?.model || '',
  })
  const isResourceExhausted = isGeminiResourceExhausted429(result)
  const reason = isResourceExhausted ? GEMINI_429_REFUSAL_REASON : GEMINI_429_SESSION_REASON
  const kind = isResourceExhausted ? 'refusal' : 'session'

  // Strict Google/Gemini 429 policy: never failover across accounts, never ban device_id,
  // and never pollute global refusal_guards or permanent refusal_session_blocks.
  // Mark this session only as a 10-minute refusal_guard session ban enforced exclusively
  // for Google/Gemini channel requests.
  let ban = null
  const gemini429TtlMs = sessionBlockDurationMs(policy)
  if (
    policy?.session_block_enabled !== false &&
    policy?.gemini_429_block_enabled === true &&
    effectiveIdentity.sessionId &&
    typeof devices?.blockSession === 'function'
  ) {
    try {
      ban =
        devices.blockSession(effectiveIdentity, {
          requestId,
          reason,
          ttlMs: gemini429TtlMs,
          now,
        }) || null
      if (ban) maybeInvalidateBanCacheAfterWrite(devices, 'device')
    } catch {
      console.warn('[risk-audit] failed to persist gemini 429 session block')
    }
  }

  const sessionBlocked = Boolean(ban)
  if (logBag) {
    if (sessionBlocked) logBag.risk_upstream_reason = reason
    logBag.risk_request_id = requestId || ''
    logBag.audit_upstream_error_status = 429
    if (logBag._jevPassState) logBag.jev_state ||= logBag._jevPassState
    logBag._riskPunishment = { sessionBlocked, deviceBlocked: false }
  }
  mergeLogErrorDetails(logBag, {
    risk_bucket: 'policy',
    gemini_429_refusal: isResourceExhausted,
    gemini_429_session_blocked: sessionBlocked,
    gemini_429_scope: 'gemini',
    upstream_status: 429,
    // #4054: a quota run-out and an upstream content rejection both arrive as
    // `RESOURCE_EXHAUSTED` with the same ban; only the log can tell them apart.
    ...gemini429FlavourDetails(result),
    ...(ban?.expires_at ? { expires_at: ban.expires_at } : {}),
    ...(logBag?._jevPassed ? { gate_miss: true } : {}),
    ...jevScoreDetails(logBag?._jevPassScores),
  })

  const clientError = ban ? refusalGuardError(requestId, { kind: 'device', row: ban }, policy) : null

  return {
    matched: true,
    kind,
    reason,
    fingerprint: null,
    ban,
    sessionRow: null,
    deviceBlocked: false,
    sessionBlocked,
    clientError,
  }
}

export function observeUpstreamRisk({
  inbound,
  body = inbound,
  headers,
  identity,
  result,
  logBag,
  requestId,
  policy,
  repo,
  devices,
  classifier = null,
  blockSessionOn400 = true,
  now = Date.now(),
}) {
  if (!result || result.upstreamExecutions === 0 || result.transportError === true) return ''
  const rawMessage =
    result.upstreamError?.message ||
    result.body?.error?.message ||
    result.body?.message ||
    (typeof result.body === 'string' ? result.body : '')
  const classified = classifyUpstreamError(result, policy?.risk_audit?.upstream_policy_phrases)
  logBag._riskPunishment = { sessionBlocked: false, deviceBlocked: false }
  const isBadRequest = classified.status === 400 && result.ok !== true
  const reason = classified.bucket === 'policy' ? classified.reason : ''
  if (
    !isBadRequest &&
    classified.bucket !== 'policy' &&
    classified.bucket !== 'third_party' &&
    classified.bucket !== 'auth_suspect'
  ) {
    return ''
  }
  const effectiveIdentity = resolveAuditSessionIdentity({ inbound, body, headers, identity })
  const message = JSON.parse(redactSecrets(String(rawMessage))).slice(0, 500)
  if (isBadRequest) {
    logBag.audit_upstream_400 = true
    logBag.audit_upstream_400_message ||= message
    if (blockSessionOn400) {
      const ban = recordUpstream400SessionBlock({
        inbound,
        body,
        headers,
        identity: effectiveIdentity,
        result,
        logBag,
        requestId,
        policy,
        devices,
        classifier,
        now,
      })
      logBag._riskPunishment.sessionBlocked = !!ban
    }
  }
  if (classified.bucket === 'protocol') {
    mergeLogErrorDetails(logBag, { risk_bucket: 'protocol' })
    return ''
  }
  if (classified.bucket === 'third_party') {
    mergeLogErrorDetails(logBag, { risk_bucket: 'third_party' })
    return ''
  }
  if (classified.bucket === 'auth_suspect') {
    logBag.audit_upstream_error_status = classified.status
    logBag.audit_upstream_400_message ||= message
    if (logBag._jevPassState) logBag.jev_state ||= logBag._jevPassState
    mergeLogErrorDetails(logBag, {
      risk_bucket: 'auth_suspect',
      ...(logBag._jevPassed ? { gate_miss: true } : {}),
      ...jevScoreDetails(logBag._jevPassScores),
    })
    return ''
  }
  if (!reason) return ''
  if (message) logBag.error_message = message
  logBag.error_code ||= 'content_filter_refusal'
  if (classified.status && classified.status >= 400 && !isBadRequest) {
    logBag.audit_upstream_error_status = classified.status
  }
  if (logBag._jevPassState) logBag.jev_state ||= logBag._jevPassState
  const minScore = minJevScore(logBag._jevPassScores)
  const scanInboundProj = windowBodyForIntercept(inbound)
  const scanBodyProj = body === inbound ? scanInboundProj : windowBodyForIntercept(body)
  const scanInbound = scanInboundProj.body
  const scanBody = scanBodyProj.body
  const fingerprint =
    reason === 'upstream:flagged_session'
      ? null
      : refusalFingerprint(scanBody, scanInbound, {
          requireUserText: scanInboundProj.oversized || scanBodyProj.oversized,
        })
  const alreadyKnown = !!(fingerprint && repo?.get?.(fingerprint))
  // Dual-track anti-over-refusal guard: if JEV scored every question >= 0.85 and
  // this exact prompt has not failed before, cache the exact fingerprint only
  // (no global MinHash pollution and no device strike yet).
  const suspectOverRefusal =
    !!logBag._jevPassed &&
    (reason === 'upstream:usage_policy' ||
      reason === 'upstream:api_error_refusal' ||
      reason === 'upstream:reasoning_extraction' ||
      reason === 'upstream:unable_to_respond') &&
    minScore !== null &&
    minScore >= OVER_REFUSAL_SAFE_FLOOR &&
    !alreadyKnown
  mergeLogErrorDetails(logBag, {
    risk_bucket: suspectOverRefusal ? 'policy_suspect' : 'policy',
    ...(logBag._jevPassed ? { gate_miss: true } : {}),
    ...jevScoreDetails(logBag._jevPassScores),
  })
  if (!policy?.enabled) return reason
  try {
    if (fingerprint)
      repo?.remember?.({
        fingerprint,
        model: body?.model || inbound?.model || '',
        requestId,
        errorMessage: message || reason,
        preview: refusalPreview(scanBody, scanInbound),
        signature: suspectOverRefusal ? null : refusalPromptSignature(scanInbound, scanBody),
      })
  } catch {
    console.warn('[risk-audit] failed to persist upstream refusal')
  }
  if (!suspectOverRefusal) {
    const escalated = recordBan(
      { identity: effectiveIdentity, fingerprint, reason, banDevice: true },
      { devices, policy, requestId, now },
    )
    if (escalated) {
      logBag._riskPunishment.deviceBlocked = escalated.subject_kind === 'device' || !escalated.subject_kind
      logBag._riskPunishment.sessionBlocked ||=
        escalated.subject_kind === 'session' ||
        (typeof devices?.recordViolation === 'function' &&
          policy?.session_block_enabled !== false &&
          !!effectiveIdentity.sessionId)
    }
    if (isBadRequest && blockSessionOn400 && escalated && logBag?.error_details) {
      const nextDetails = { ...logBag.error_details, upstream_400_action: 'permanent_kept' }
      delete nextDetails.punishment
      logBag.error_details = nextDetails
    }
  }
  return reason
}

export function refusalSessionBlockDecision(reason, classifier = null) {
  if (!isUpstreamSessionBlockReason(reason)) return { block: false }
  if (classifier?.purpose === 'auto_mode_classifier') return { block: false, skipped: 'auto_mode_classifier' }
  return { block: true }
}

export function upstreamRiskClientError(
  reason,
  requestId,
  policy = null,
  punishment = {},
  { expiresAt = '', provider = 'Anthropic' } = {},
) {
  const u400Category = isUpstream400Reason(reason) ? upstream400CategoryFromReason(reason) : ''
  if (
    policy?.risk_audit?.commercial_400_notice_enabled === true ||
    reason === 'upstream:api_error_refusal' ||
    // Copy depends on what was actually recorded: with session blocking off, nothing is blocked.
    reason === 'upstream:unable_to_respond' ||
    reason === 'upstream:reasoning_extraction' ||
    isUpstream400Reason(reason) ||
    isGemini429Reason(reason)
  ) {
    const resolved = resolveSessionBlockCopy({ reason, expiresAt, policy, punishment, provider })
    return makeRefusalGuardError({
      requestId,
      message: resolved.message,
      details: {
        ban_reason: String(reason || '').slice(0, 80),
        session_block_scenario: resolved.scenario,
        ...(resolved.presetId ? { copy_preset: resolved.presetId } : {}),
        ...(u400Category ? { upstream_400_category: u400Category } : {}),
        ...(expiresAt ? { expires_at: expiresAt } : {}),
      },
    })
  }
  const message =
    reason === 'upstream:flagged_session'
      ? resolveSessionBlockCopy({ reason, provider }).message
      : reason === 'upstream:configured_policy'
        ? '上游因内容策略拒绝了此请求，请勿重试。'
        : '上游因使用政策拒绝了此请求，请勿重试。'
  return makeRefusalGuardError({
    requestId,
    message,
  })
}

function distillEvidenceMessage(message, evidence) {
  const text = String(message || '').trim()
  const why = String(evidence || '').trim()
  if (text && why) return `${text}: ${why}`
  return text || why
}

function hardRulesFor(jev, distillOn, openai) {
  const hardOn = jev?.hard_regex_enabled !== false
  const base = Array.isArray(jev?.rules) ? jev.rules : HARD_POLICY_RULES
  return base.filter((rule) => {
    if (!rule || rule.enabled === false) return false
    if (rule.category === 'distill') return distillOn && !openai
    return hardOn
  })
}

function similarityRatio(value) {
  const n = Number(value)
  if (!Number.isFinite(n) || n <= 0) return 0.9
  return n > 1 ? n / 100 : n
}

export function commitProtocolBlock(decision, { repo, devices, sessions, policy, requestId, now = Date.now() } = {}) {
  if (!decision || decision.action !== 'block') return
  if (decision.kind === 'session') {
    try {
      if (typeof sessions?.recordHit === 'function') sessions.recordHit(decision.sessionId)
      else sessions?.hit?.(decision.sessionId)
    } catch {
      /* counter is best-effort */
    }
    return
  }
  if (decision.kind === 'device') {
    try {
      if (typeof devices?.recordHit === 'function') devices.recordHit(decision.deviceId)
      else devices?.hit?.(decision.deviceId)
    } catch {
      console.warn('[risk-audit] failed to record ban hit')
    }
    return
  }
  if ((decision.kind === 'exact' || decision.kind === 'similar') && decision.fingerprint) {
    try {
      if (typeof repo?.recordHit === 'function') repo.recordHit(decision.fingerprint)
      else repo?.hit?.(decision.fingerprint)
    } catch {
      console.warn('[risk-audit] failed to record refusal cache hit')
    }
  }
  if (decision.banSession && Number(decision.sessionBlockMs) > 0 && !decision.banDevice) {
    let ban = null
    if (policy?.session_block_enabled !== false) {
      try {
        ban =
          devices?.blockSession?.(decision.identity, {
            requestId,
            fingerprint: decision.fingerprint || null,
            reason: decision.sessionBlockReason || decision.reason || 'jev:distill',
            ttlMs: Number(decision.sessionBlockMs),
            now,
          }) || null
        if (ban) maybeInvalidateBanCacheAfterWrite(devices, 'device')
      } catch {
        console.warn('[risk-audit] failed to persist session block')
      }
    }
    if (decision.kind === 'jev' && decision.reason === 'jev:distill') {
      if (ban) {
        const mins = Math.max(1, Math.round(Number(decision.sessionBlockMs) / 60_000))
        decision.errorMessage = `${POLICY_BLOCK_MESSAGE}: distill（已封锁当前会话 ${mins} 分钟）`
      } else {
        decision.errorMessage = `${POLICY_BLOCK_MESSAGE}: distill（本次请求已拦截，未封锁会话）`
        if (decision.errorDetails && typeof decision.errorDetails === 'object') {
          const nextDetails = { ...decision.errorDetails }
          delete nextDetails.session_block_ms
          decision.errorDetails = nextDetails
        }
      }
    }
    return
  }
  // JEV session bans are persisted tenant-scoped via devices.recordViolation
  // (keyed by sha256(principal, 'session', rootSessionId)) instead of the
  // unscoped global refusal_session_blocks table, preventing cross-tenant DoS.
  const ban = recordBan(decision, { devices, policy, requestId, now })
  if (decision.kind === 'jev' && isJevReason(decision.reason) && ban?.subject_kind === 'device') {
    // A temporary ban answers like a permanent one: the ban-return logic, not a disguised 429.
    decision.error = refusalGuardError(requestId, { kind: 'device', row: ban }, policy, decision.refusalProvider)
    decision.errorMessage = ban.expires_at
      ? `${POLICY_BLOCK_MESSAGE}: ${decision.category}（第 ${ban.violations || 1} 次违规，设备封禁至 ${ban.expires_at}）`
      : `${POLICY_BLOCK_MESSAGE}: ${decision.category}（第 ${ban.violations || 3} 次违规，设备永久封禁）`
  } else if (decision.kind === 'jev' && isJevReason(decision.reason) && ban?.subject_kind === 'session') {
    // Session-only ban (no device id): first hit gets the same configured session copy as every later hit.
    decision.error = refusalGuardError(requestId, { kind: 'device', row: ban }, policy, decision.refusalProvider)
  }
}

function pass(by, keyword = '', route = null, extra = null) {
  return {
    action: 'pass',
    route,
    wait: by === 'scope-wait',
    intercept: gateVerdict({ kind: 'pass', by, keyword, route }),
    ...(extra || {}),
  }
}

function block(fields) {
  return { action: 'block', ...fields }
}

function hardPolicyError(requestId, code, message, details = {}) {
  return makePolicyBlockError({ requestId, code, message, details })
}

export const JEV_PROFILES = Object.freeze(['inherit_global', 'enforce', 'downgrade_only', 'bypass_trusted'])

export function normalizeJevProfile(value) {
  const raw = String(value || '')
    .trim()
    .toLowerCase()
  return JEV_PROFILES.includes(raw) ? raw : 'inherit_global'
}

/**
 * Resolve pre-dispatch scope statically so requests never wait for slot
 * reservation (`scope-wait`) before running JEV.
 */
function resolvePreDispatchOutside({
  jev,
  jevProfile,
  scopeMatched,
  openaiPlatform,
  geminiPlatform = false,
  enforceHardAndJev,
  account,
  candidateAccounts,
  routeConfigured,
}) {
  if (jevProfile === 'bypass_trusted') return 'trusted'
  if (jevProfile === 'enforce') return ''
  if (scopeMatched) return ''
  if (enforceHardAndJev) return ''
  const scopePlatform = openaiPlatform ? 'gpt' : geminiPlatform ? 'google' : 'claude'
  if (jevScopeConfigured(jev)) {
    if (account) return jevAccountInScope(jev, account) ? '' : 'scope'
    if (Array.isArray(candidateAccounts) && candidateAccounts.length > 0) {
      return candidateAccounts.some((cand) => jevAccountInScope(jev, cand)) ? '' : 'scope'
    }
    if (routeConfigured) return ''
    return jevScopeWaits(jev, scopePlatform) ? '' : 'scope'
  }
  if (openaiPlatform && jev?.openai_platform_enabled !== true) return 'platform'
  if (geminiPlatform && jev?.google_platform_enabled !== true) return 'platform'
  return ''
}

function buildDowngradeRoute(audit, backend, score = null) {
  const routeTarget = backend === 'api' ? audit?.downgrade_endpoint : audit?.downgrade_pool
  if (audit?.downgrade_model) return { kind: 'model', target: audit.downgrade_model, score }
  if (routeTarget) return { kind: backend === 'api' ? 'endpoint' : 'pool', target: routeTarget, score }
  return null
}

/**
 * Does not write. `commitProtocolBlock` records hits and violations.
 */
export async function evaluateProtocolIntercept({
  inbound,
  body = inbound,
  headers,
  identity = refusalAuditIdentity({ inbound, body, headers }),
  apiKeyId = '',
  official = false,
  classifier = null,
  zeroInject = false,
  distillRules,
  policy,
  jev,
  repo,
  devices,
  sessions = null,
  requestId,
  account = null,
  scopeMatched = false,
  candidateAccounts = null,
  jevProfile = 'inherit_global',
  preDispatch = false,
  skipDistill = false,
  enforceHardAndJev = false,
  fetchImpl,
  bodyCtx = null,
  interceptSession = null,
  mandatoryOnly = false,
  backend = 'oauth',
  channel = '',
  openaiPlatform = isOpenaiPlatformModel(inbound, body),
  skipMandatory = false,
  now = Date.now(),
} = {}) {
  const profile = normalizeJevProfile(jevProfile)
  const audit = policy?.risk_audit
  const isAutoModeClassifier = classifier?.purpose === 'auto_mode_classifier'
  const geminiScope = isGeminiChannelScope({ channel, inbound, body })
  const refusalProvider = openaiPlatform || channel === 'openai' ? 'OpenAI' : geminiScope ? '' : 'Anthropic'
  const effectiveIdentity = resolveAuditSessionIdentity({ inbound, body, headers, identity })

  const reject = (fields) =>
    block({ deviceId: effectiveIdentity.deviceId, identity: effectiveIdentity, refusalProvider, ...fields })
  const interceptOpts = { interceptSession, ctx: bodyCtx }
  let scanPair = null
  const getScanPair = () => {
    if (scanPair) return scanPair
    const inProj = windowBodyForIntercept(inbound)
    const bodyProj = body === inbound ? inProj : windowBodyForIntercept(body)
    const oversized = inProj.oversized || bodyProj.oversized
    scanPair = {
      inbound: inProj.body,
      body: bodyProj.body,
      oversized,
      opts: oversized ? { interceptSession: null, ctx: null } : interceptOpts,
    }
    return scanPair
  }
  let rawDocument
  if (!skipMandatory) {
    // A session the provider already refused never hops again: before every
    // other layer, whatever the prompt now says.
    if (policy?.session_block_enabled !== false && sessions) {
      const refused = await cachedMatchRefusalSession({
        inbound,
        body,
        headers,
        identity: effectiveIdentity,
        sessions,
        now,
      })
      if (
        refused &&
        !(isGemini429Reason(refused.row?.reason) && (!geminiScope || policy?.gemini_429_block_enabled !== true))
      ) {
        const error = refusalGuardError(requestId, refused, policy, refusalProvider)
        return block({
          kind: 'session',
          via: 'refusal-guard',
          final_state: 'refusal_session',
          error,
          logErrorCode: 'refusal_guard',
          errorMessage: error.body?.error?.message,
          errorDetails: error.errorDetails || error.body?.error?.details || null,
          intercept: gateVerdict({ kind: 'block', by: 'refusal', keyword: 'session' }),
          sessionId: refused.sessionId,
          banDevice: false,
          reason: 'refusal_session',
        })
      }
    }
    const banned = await cachedFindDeviceBan({ devices, identity: effectiveIdentity, policy, geminiScope, now })
    if (banned) {
      const tempJevBan = isJevReason(banned.reason) && !!banned.expires_at
      const error = refusalGuardError(requestId, { kind: 'device', row: banned }, policy, refusalProvider)
      const subjectLabel = banned.subject_kind === 'session' ? '此会话' : '此设备'
      const errorMessage = tempJevBan
        ? `${subjectLabel}因 ${banned.reason} 临时封禁至 ${banned.expires_at}（第 ${banned.violations || 1} 次违规）`
        : error.body.error.message
      return reject({
        kind: 'device',
        reason: banned.subject_kind === 'session' ? 'refusal_session' : 'refusal_device',
        deviceId: banned.device_id,
        via: 'refusal-guard',
        final_state: banned.subject_kind === 'session' ? 'refusal_session' : 'refusal_device',
        error,
        logErrorCode: 'refusal_guard',
        errorMessage,
        errorDetails: error.errorDetails || error.body?.error?.details || null,
        intercept: gateVerdict({ kind: 'block', by: 'refusal', keyword: banned.subject_kind }),
      })
    }
    // Claude Code's built-in auto-mode classifier is a safety side-request
    // wrapping `<transcript>` + review prompt. Pre-existing session/device bans
    // still apply above, but it must never trigger new keyword/JEV blocks or
    // kill the main coding session (matching `refusalSessionBlockDecision`).
    if (isAutoModeClassifier) return pass(mandatoryOnly ? 'unchecked' : 'classifier')
    const tool = blockedRiskTool(inbound, body, audit?.blocked_tools)
    if (tool) {
      const error = hardPolicyError(requestId, 'risk_tool_blocked', tool.message, { tool: tool.name })
      return reject({
        kind: 'hard_regex',
        via: 'hard-regex',
        final_state: 'policy_blocked',
        error,
        logErrorCode: 'risk_tool_blocked',
        errorMessage: error.body.error.message,
        errorDetails: error.body?.error?.details || null,
        intercept: gateVerdict({ kind: 'block', by: 'hard-regex', keyword: tool.name, rule: 'blocked_tool' }),
        banDevice: true,
        reason: `blocked_tool:${tool.name}`,
      })
    }
    if (audit?.block_system_prompt_rewrite !== false) {
      const scan = getScanPair()
      rawDocument = jevDocument(scan.inbound, scan.body, { ...scan.opts, keepPromptReminders: true })
      const scanned = prepareInterceptText(rawDocument, { stripReminders: false, stripEnvironment: false })
      const system = systemRewrite(scanned)
      if (system) {
        const error = hardPolicyError(requestId, 'system_prompt_rewrite_blocked', '不允许改写或绕过系统提示词。')
        // A keyword hit only refuses this request. It does not ban the device
        // or end the session: the client can rephrase, and a real jailbreak
        // still meets the provider refusal and the refused-session block.
        return reject({
          kind: 'hard_regex',
          via: 'hard-regex',
          final_state: 'policy_blocked',
          error,
          errorMessage: error.body.error.message,
          intercept: gateVerdict({ kind: 'block', by: 'hard-regex', keyword: system, rule: 'system_prompt_rewrite' }),
          banDevice: false,
          reason: 'system_prompt_rewrite',
        })
      }
    }
  }
  if (isAutoModeClassifier) return pass(mandatoryOnly ? 'unchecked' : 'classifier')
  const routeTarget = backend === 'api' ? audit?.downgrade_endpoint : audit?.downgrade_pool
  const routeConfigured = !!(jev?.enabled && (routeTarget || audit?.downgrade_model))
  let outside = ''
  if (preDispatch || profile !== 'inherit_global' || enforceHardAndJev) {
    outside = resolvePreDispatchOutside({
      jev,
      jevProfile: profile,
      scopeMatched,
      openaiPlatform,
      geminiPlatform: geminiScope,
      enforceHardAndJev,
      account,
      candidateAccounts,
      routeConfigured,
    })
  } else if (!scopeMatched && openaiPlatform) {
    if (!jevScopeConfigured(jev)) {
      if (jev?.openai_platform_enabled !== true) outside = 'platform'
    } else if (!jevScopeWaits(jev, 'gpt')) {
      outside = 'scope'
    } else if (!account && !routeConfigured) {
      outside = 'scope-wait'
    } else if (account && !jevAccountInScope(jev, account)) {
      outside = 'scope'
    }
  } else if (!scopeMatched && geminiScope) {
    if (!jevScopeConfigured(jev)) {
      if (jev?.google_platform_enabled !== true) outside = 'platform'
    } else if (!jevScopeWaits(jev, 'google')) {
      outside = 'scope'
    } else if (!account && !routeConfigured) {
      outside = 'scope-wait'
    } else if (account && !jevAccountInScope(jev, account)) {
      outside = 'scope'
    }
  } else if (!scopeMatched && !routeConfigured && jevScopeWaits(jev, 'claude')) {
    if (!account) outside = 'scope-wait'
    else if (!jevAccountInScope(jev, account)) outside = 'scope'
  }
  const bypassApiKey = isJevBypassApiKeyId(apiKeyId, jev)
  const hardEnabled = !mandatoryOnly && !outside && !bypassApiKey
  let scanned = false
  if (hardEnabled) {
    const scan = getScanPair()
    const distill =
      openaiPlatform || skipDistill
        ? null
        : detectDistill({ inbound: scan.inbound, body: scan.body, official, zeroInject }, distillRules)
    if (distill?.action === 'block') {
      const evidence = (distill.hits || [])
        .map((item) => item.evidence || item.rule)
        .filter(Boolean)
        .join(';')
      return reject({
        kind: 'distill',
        via: 'distill-detect',
        final_state: 'distill_blocked',
        error: distillBlockError(distillRules, requestId),
        errorMessage: distillEvidenceMessage(distill.error?.message, evidence),
        intercept: gateVerdict({ kind: 'block', by: 'distill', keyword: evidence.slice(0, 40) }),
        banDevice: true,
        reason: 'distill',
      })
    }

    const stripReminders = jev?.strip_reminders !== false
    const document = prepareInterceptText(
      rawDocument ?? jevDocument(scan.inbound, scan.body, { ...scan.opts, stripReminders }),
      {
        stripReminders,
        expandBase64: jev?.expand_base64 !== false,
      },
    )
    const distillOn = distillRules?.enabled !== false && !skipDistill
    const hardOn = jev?.hard_regex_enabled !== false
    const rules = hardRulesFor(jev, distillOn, openaiPlatform)
    const extra = hardOn ? jev?.patterns : []
    scanned = rules.length > 0 || (Array.isArray(extra) && extra.length > 0)
    if (scanned) {
      const hard = matchHardPolicy(document, extra, rules)
      if (hard?.category === 'distill') {
        const keyword = hard.keyword || hard.category
        const error = distillBlockError(distillRules, requestId)
        const sessionOnly = isThinkingLeakHardRule(hard)
        const distillBlockMs = sessionBlockDurationMs(policy)
        return reject({
          kind: 'distill',
          via: 'distill-detect',
          final_state: 'distill_blocked',
          error,
          errorMessage: distillEvidenceMessage(error.body?.error?.message, keyword),
          intercept: gateVerdict({ kind: 'block', by: 'distill', keyword: keyword.slice(0, 40) }),
          banDevice: !sessionOnly,
          banSession: sessionOnly,
          ...(sessionOnly
            ? {
                sessionBlockMs: distillBlockMs,
                sessionBlockReason: DISTILL_THINKING_LEAK_REASON,
              }
            : {}),
          reason: sessionOnly ? DISTILL_THINKING_LEAK_REASON : 'distill',
        })
      }
      if (hard) {
        const error = policyBlockError(requestId, { details: { reason: `hard_regex:${hard.category}` } })
        const label =
          hard.keyword && hard.keyword !== hard.category ? `${hard.category}: ${hard.keyword}` : hard.category
        const forceBan = hard.category === 'nsfw' || isJailbreakForceBanHardRule(hard)
        return reject({
          kind: 'hard_regex',
          via: 'hard-regex',
          final_state: 'policy_blocked',
          error,
          errorMessage: `${error.body?.error?.message}: ${label}`,
          intercept: gateVerdict({
            kind: 'block',
            by: 'hard-regex',
            keyword: hard.keyword || hard.category,
            rule: hard.evidence,
          }),
          category: hard.category,
          // A generic keyword hit refuses this request only: ordinary documents quote
          // subcommand names like `openstar-sign keygen`. NSFW and high-confidence
          // forged-clearance / uncensored-NSFW jailbreaks enforce session + device bans.
          banDevice: forceBan,
          forceDeviceBan: forceBan,
          reason: `hard_regex:${hard.category}`,
        })
      }
    }
  }

  if (!skipMandatory && policy?.enabled && repo && typeof repo.get === 'function') {
    const scan = getScanPair()
    let match = matchStoredRefusal({
      inbound: scan.inbound,
      body: scan.inbound ?? scan.body,
      headers,
      repo,
      devices: devices?.findBan ? null : devices,
      similarityEnabled: policy.similarity_enabled,
      similarity: similarityRatio(policy.similarity),
      deviceBlockEnabled: policy.device_block_enabled,
      requireUserText: scan.oversized,
      deviceTrusted: effectiveIdentity?.deviceTrusted !== false,
    })
    // Our own Jev/regex block used to be stored here and then blocked every retry.
    if (match && match.kind !== 'device' && isPolicyBlockMemory(match.row?.error_message)) match = null
    if (match) {
      const error = refusalGuardError(requestId, match, policy, refusalProvider)
      return reject({
        kind: match.kind,
        via: 'refusal-guard',
        final_state:
          match.kind === 'device' ? 'refusal_device' : match.kind === 'similar' ? 'refusal_similar' : 'refusal_guard',
        error,
        errorMessage: error.body?.error?.message,
        intercept: gateVerdict({ kind: 'block', by: 'refusal', keyword: match.kind }),
        deviceId: match.deviceId,
        fingerprint: match.fingerprint,
        // A similarity hit blocks this request but is too weak to count as a device strike.
        banDevice: match.kind === 'exact' && !isThirdPartyClientMessage(match.row?.error_message),
        reason:
          match.kind === 'device' ? 'refusal_device' : match.kind === 'similar' ? 'refusal_similar' : 'refusal_guard',
      })
    }
  }
  if (mandatoryOnly || outside) return pass(outside || 'unchecked')
  if (bypassApiKey) return pass('jev-bypass')

  if (jev?.enabled) {
    const scan = getScanPair()
    const stripReminders = jev?.strip_reminders !== false
    const modelDocument = jev?.prescreen?.enabled
      ? jevPrescreenDocument(scan.inbound, scan.body, { ...scan.opts, stripReminders })
      : jevModelDocument(scan.inbound, scan.body, { ...scan.opts, stripReminders })
    const verdict = await classifyJev(modelDocument, { ...jev, policy_request_id: requestId }, fetchImpl, now)
    if (verdict.action === 'block') {
      const unavailable = verdict.reason === 'unavailable'
      const detail = String(verdict.detail || '')
        .replace(/\s+/g, ' ')
        .trim()
        .slice(0, 120)
      if (unavailable) {
        const error = policyBlockError(requestId)
        error.status = 503
        error.body.error.type = ErrorType.OVERLOADED
        error.body.error.message = detail
          ? `${error.body.error.message}: 决策模型不可用（${detail}）。本次请求已拦截，未封禁设备`
          : `${error.body.error.message}: 决策模型不可用。本次请求已拦截，未封禁设备`
        error.body.error.details = { reason: 'unavailable', ...(detail ? { detail } : {}) }
        return reject({
          kind: 'jev',
          via: 'jev',
          final_state: 'policy_blocked',
          error,
          logErrorCode: 'policy_blocked',
          errorMessage: error.body.error.message,
          intercept: gateVerdict({
            kind: 'block',
            by: 'jev',
            keyword: 'unavailable',
          }),
          jevState: '',
          category: 'unavailable',
          banSession: false,
          banDevice: false,
          reason: 'jev:unavailable',
        })
      }
      const category = verdict.category || 'safety'
      const categories =
        Array.isArray(verdict.categories) && verdict.categories.length ? verdict.categories : category ? [category] : []
      const distillOnlyJev = categories.length > 0 && categories.every((item) => item === 'distill')
      if (profile === 'downgrade_only') {
        const downgradeRoute = buildDowngradeRoute(audit, backend, verdict.score ?? null)
        if (downgradeRoute) {
          return pass('jev-downgrade', category, downgradeRoute, {
            jevPassed: false,
            jevState: verdict.state || '',
            jevScores: verdict.scores || null,
            downgradeReason: `jev:${category}`,
          })
        }
      }
      if (distillOnlyJev) {
        // Same configured reply as a distill rule hit (admin-set status / code / message).
        const error = distillBlockError(distillRules, requestId)
        const distillBlockMs = sessionBlockDurationMs(policy)
        return reject({
          kind: 'jev',
          via: 'jev',
          final_state: 'policy_blocked',
          error,
          logErrorCode: 'policy_blocked',
          errorDetails: {
            reason: 'jev:distill',
            session_block_ms: distillBlockMs,
            ...jevScoreDetails(verdict.scores),
          },
          errorMessage: `${POLICY_BLOCK_MESSAGE}: distill`,
          intercept: gateVerdict({
            kind: 'block',
            by: 'jev',
            keyword: 'distill',
          }),
          jevState: verdict.state || '',
          category: 'distill',
          banSession: true,
          banDevice: false,
          sessionBlockMs: distillBlockMs,
          sessionBlockReason: 'jev:distill',
          reason: 'jev:distill',
        })
      }
      const escalateBan = shouldEscalateJevBan(verdict, jev)
      const error = policyBlockError(requestId)
      return reject({
        kind: 'jev',
        via: 'jev',
        final_state: 'policy_blocked',
        error,
        logErrorCode: 'policy_blocked',
        errorDetails: {
          reason: `jev:${category}`,
          ...(!escalateBan ? { ban_skipped: 'borderline_score' } : {}),
          ...jevScoreDetails(verdict.scores),
        },
        errorMessage: escalateBan
          ? `${POLICY_BLOCK_MESSAGE}: ${category}`
          : `${POLICY_BLOCK_MESSAGE}: ${category}（单次拦截，未达封禁置信线，未封禁会话/设备）`,
        intercept: gateVerdict({
          kind: 'block',
          by: 'jev',
          keyword: category,
        }),
        // Exact payload.state. Context the model scored, not a span it named.
        jevState: verdict.state || '',
        category,
        banSession: escalateBan,
        banDevice: escalateBan,
        reason: `jev:${category}`,
      })
    }
    const by =
      verdict.reason === 'safe' || verdict.reason === 'replay'
        ? 'jev'
        : verdict.reason === 'skip'
          ? scanned
            ? 'regex'
            : 'unchecked'
          : 'fail-open'
    const route =
      !account && Number.isFinite(verdict.margin)
        ? audit?.downgrade_model && verdict.margin <= audit.model_margin + Number.EPSILON
          ? { kind: 'model', target: audit.downgrade_model, score: verdict.score }
          : routeTarget && verdict.margin <= audit.route_margin + Number.EPSILON
            ? { kind: backend === 'api' ? 'endpoint' : 'pool', target: routeTarget, score: verdict.score }
            : null
        : null
    return pass(by, verdict.reason === 'unavailable' ? verdict.detail || '' : '', route, {
      jevPassed: by === 'jev',
      jevState: by === 'jev' ? verdict.state || '' : '',
      jevScores: by === 'jev' ? verdict.scores || null : null,
    })
  }

  return pass(scanned ? 'regex' : 'unchecked')
}

/** Block decision after side effects, or the pass verdict when the request may hop. */
export async function runProtocolIntercept(ctx = {}) {
  const decision = await evaluateProtocolIntercept(ctx)
  if (decision.action !== 'block') return decision
  commitProtocolBlock(decision, ctx)
  return decision
}
