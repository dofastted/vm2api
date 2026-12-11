/**
 * Best-effort size/cache risk for the 5h/7d critical band.
 *
 * Does not convert dollars to percent. Cache hits and final output cannot be
 * known before the hop. The number compared to the threshold is marginal
 * cache-miss input: the whole prompt when cold, or only the last user turn
 * when this account+session prefix is confirmed warm. max_tokens is an output
 * ceiling, not a cache write, and is not added (#385).
 */
import { createHash } from 'node:crypto'
import { BoundedLruCache } from '../cache/cache-client.mjs'
import { peekCachePrefix } from '../protocol/cache-prefix.mjs'

/**
 * 100k cache-miss tokens: above a normal turn (usually <10k new tokens) and
 * below the #342 sample (514k cache-write). Do not add max_tokens. Claude Code
 * and the gateway default both use 128000, so the ceiling alone used to clear
 * this line and the critical band rejected every Opus request (#385). A cold
 * prompt under the threshold is still admitted; lower
 * large_cold_uncached_tokens to catch it instead of putting the ceiling back.
 */
export const DEFAULT_LARGE_COLD_UNCACHED_TOKENS = 100_000
/** Unknown images are treated as uncached vision tiles. */
const IMAGE_TOKENS = 1600
const IMAGE_TYPES = new Set(['image', 'input_image', 'image_url'])

export function largeColdThresholdOf(quota = {}) {
  const n = Number(quota?.large_cold_uncached_tokens)
  if (Number.isFinite(n) && n > 0) return Math.floor(n)
  return DEFAULT_LARGE_COLD_UNCACHED_TOKENS
}

export function guardLargeColdEnabled(quota = {}) {
  return quota?.guard_large_cold !== false
}

/** Test spy: cache misses are real body walks. Hits reuse WeakMap / quotaRequest. */
export const promptEstimateStats = { misses: 0, hits: 0 }

export function resetPromptEstimateStats() {
  promptEstimateStats.misses = 0
  promptEstimateStats.hits = 0
}

const promptTokenCache = new WeakMap()

/** CJK ≈ 1 token/char; other text chars/3 so the uncached estimate leans high. */
export function estimateTextTokens(text) {
  const s = String(text || '')
  if (!s) return 0
  let cjk = 0
  let other = 0
  for (const ch of s) {
    const cp = ch.codePointAt(0)
    if (cp > 0x2e80) cjk += 1
    else other += 1
  }
  return cjk + Math.ceil(other / 3)
}

function estimateValue(value, depth = 0) {
  if (value == null || depth > 48) return 0
  const t = typeof value
  if (t === 'string') return estimateTextTokens(value)
  if (t === 'number' || t === 'boolean') return 1
  if (Array.isArray(value)) {
    let n = 0
    for (const item of value) n += estimateValue(item, depth + 1)
    return n
  }
  if (t !== 'object') return 0
  const kind = String(value.type || '')
  if (IMAGE_TYPES.has(kind) || value.image_url || value.source?.type === 'base64') return IMAGE_TOKENS
  let n = 0
  for (const [key, child] of Object.entries(value)) {
    if (key === 'cache_control') continue
    n += estimateValue(child, depth + 1)
  }
  return n
}

function lastUserMessage(body) {
  const messages = Array.isArray(body?.messages) ? body.messages : []
  for (let i = messages.length - 1; i >= 0; i--) {
    if (messages[i]?.role === 'user') return messages[i]
  }
  return null
}

function cachedPromptParts(body, quotaRequest = null) {
  if (quotaRequest?._promptParts) {
    promptEstimateStats.hits += 1
    return quotaRequest._promptParts
  }
  if (!body || typeof body !== 'object') {
    const empty = { prompt: 0, lastUser: 0, maxOut: 0 }
    if (quotaRequest) quotaRequest._promptParts = empty
    return empty
  }
  let parts = promptTokenCache.get(body)
  if (parts) {
    promptEstimateStats.hits += 1
    if (quotaRequest) quotaRequest._promptParts = parts
    return parts
  }
  promptEstimateStats.misses += 1
  parts = {
    prompt: estimateValue(body.system) + estimateValue(body.messages) + estimateValue(body.tools),
    lastUser: estimateValue(lastUserMessage(body)),
    maxOut: Math.max(0, Math.floor(Number(body.max_tokens) || 0)),
  }
  promptTokenCache.set(body, parts)
  if (quotaRequest) quotaRequest._promptParts = parts
  return parts
}

export function estimatePromptTokens(body, quotaRequest = null) {
  return cachedPromptParts(body, quotaRequest).prompt
}

/**
 * First turn / prefix break / unconfirmed attempt / missing session → cold.
 * Warm only after a previous hop on this account+session was confirmed.
 */
export function cacheColdForAccount({
  accountId = null,
  sessionId = null,
  body = null,
  now = Date.now(),
  preserveMessageCache = null,
  ctx = null,
} = {}) {
  const account = String(accountId || '').trim()
  const session = String(sessionId || '').trim()
  if (!account || !session || !body) return { cold: true, reason: 'unknown', prefix: null }
  const prefix = peekCachePrefix(`${account}:${session}`, body, now, { preserveMessageCache, ctx })
  if (!prefix) return { cold: true, reason: 'unknown', prefix: null }
  if (prefix.turn <= 1) return { cold: true, reason: 'first_turn', prefix }
  if (!prefix.confirmed) return { cold: true, reason: 'unconfirmed', prefix }
  if (prefix.break) return { cold: true, reason: 'prefix_break', prefix }
  return { cold: false, reason: 'warm', prefix }
}

// The account cache and the caller can keep the same message prefix even when
// the pool rebuilds the outbound session ID. Only credit an upstream-reported
// cache read for the same authenticated conversation, model, pool and account.
function quotaPrefixDigest(body, count) {
  const hash = createHash('sha256')
  hash.update(
    JSON.stringify([body.model, body.tools, body.system, body.tool_choice, body.thinking, body.output_config]),
  )
  for (let i = 0; i < count; i++) hash.update(JSON.stringify(body.messages[i]))
  return hash.digest('hex')
}

export class VerifiedQuotaReads {
  #reads = new BoundedLruCache()
  #misses = new Map()
  #missKeysByScope = new Map()
  #pendingByScope = new Map()

  begin(request) {
    if (!request?.readScope) return
    let pending = this.#pendingByScope.get(request.readScope)
    if (!pending) {
      pending = new Map()
      this.#pendingByScope.set(request.readScope, pending)
    }
    pending.set(request, request.startedAt)
  }

  finish(request) {
    if (!request?.readScope) return
    const pending = this.#pendingByScope.get(request.readScope)
    pending?.delete(request)
    let minPendingAt = Infinity
    if (pending) {
      for (const startedAt of pending.values()) minPendingAt = Math.min(minPendingAt, startedAt)
    }
    if (pending && pending.size === 0) this.#pendingByScope.delete(request.readScope)

    const keys = this.#missKeysByScope.get(request.readScope)
    if (!keys) return
    for (const key of keys) {
      const missAt = this.#misses.get(key)
      if (missAt < minPendingAt) {
        this.#misses.delete(key)
        keys.delete(key)
      }
    }
    if (keys.size === 0) this.#missKeysByScope.delete(request.readScope)
  }

  remember(request, accountId, usage, quota, now = Date.now()) {
    if (!request.readScope || !accountId) return
    const key = JSON.stringify([request.readScope, accountId])
    const previous = this.#reads.get(key, now).value
    if (previous && previous.startedAt > request.startedAt) return
    // Millisecond timestamps cannot order simultaneous requests; a miss wins ties in either completion order.
    const missedAt = this.#misses.get(key)
    if (missedAt !== undefined && missedAt >= request.startedAt) return
    const read = Number(usage?.cache_read_input_tokens ?? usage?.cache_read_tokens ?? 0)
    const uncached =
      Number(usage?.input_tokens) + Number(usage?.cache_creation_input_tokens ?? usage?.cache_creation_tokens ?? 0)
    const count = (request.body.messages?.length || 0) - 1
    // Expire from dispatch using the shortest Anthropic cache lifetime.
    const ttl = request.startedAt + 5 * 60_000 - now
    if (ttl <= 0) {
      this.#reads.delete(key)
      return
    }
    if (
      count < 1 ||
      !Number.isFinite(uncached) ||
      uncached < 0 ||
      !Number.isFinite(read) ||
      read < largeColdThresholdOf(quota)
    ) {
      // Keep a miss only while an older or same-time request in this scope can still complete with a hit.
      this.#reads.delete(key)
      const pending = this.#pendingByScope.get(request.readScope)
      const hasOlderPending =
        pending &&
        [...pending].some(([candidate, startedAt]) => candidate !== request && startedAt <= request.startedAt)
      if (hasOlderPending) {
        this.#misses.set(key, request.startedAt)
        let keys = this.#missKeysByScope.get(request.readScope)
        if (!keys) {
          keys = new Set()
          this.#missKeysByScope.set(request.readScope, keys)
        }
        keys.add(key)
      } else {
        this.#misses.delete(key)
        const keys = this.#missKeysByScope.get(request.readScope)
        keys?.delete(key)
        if (keys?.size === 0) this.#missKeysByScope.delete(request.readScope)
      }
      return
    }
    // Count the previous final message (often a tool result) again on the next
    // request. It can lose its cache marker or change as the caller appends.
    this.#reads.set(
      key,
      { startedAt: request.startedAt, count, digest: quotaPrefixDigest(request.body, count), uncached },
      ttl,
      now,
    )
  }

  uncachedTokens(request, accountId, now) {
    const read = this.#reads.get(JSON.stringify([request.readScope, accountId]), now).value
    const body = request.body
    if (!read || !Array.isArray(body?.messages) || body.messages.length < read.count) return null
    if (quotaPrefixDigest(body, read.count) !== read.digest) return null
    return read.uncached + estimateValue(body.messages.slice(read.count))
  }
}

export function estimateRequestRisk(
  body,
  {
    accountId = null,
    sessionId = null,
    now = Date.now(),
    threshold = DEFAULT_LARGE_COLD_UNCACHED_TOKENS,
    quotaRequest = null,
  } = {},
) {
  const parts = cachedPromptParts(body, quotaRequest)
  const cache = cacheColdForAccount({
    accountId,
    sessionId,
    body,
    now,
    preserveMessageCache: quotaRequest?.preserveMessageCache,
    ctx: quotaRequest?.bodyCtx || null,
  })
  let uncached = cache.cold ? parts.prompt : parts.lastUser
  if (
    cache.reason === 'first_turn' &&
    uncached >= threshold &&
    quotaRequest?.readScope &&
    quotaRequest.verifiedReads instanceof VerifiedQuotaReads
  ) {
    const remaining = quotaRequest.verifiedReads.uncachedTokens(quotaRequest, accountId, now)
    if (remaining !== null && remaining < threshold) {
      uncached = remaining
      cache.cold = false
      cache.reason = 'verified_cache_read'
    }
  }
  return {
    estimatedPromptTokens: parts.prompt,
    maxTokens: parts.maxOut,
    uncachedTokens: uncached,
    cold: cache.cold,
    coldReason: cache.reason,
    largeCold: cache.cold && uncached >= threshold,
    model: body?.model || null,
  }
}

export function resolveRequestRisk(opts = {}, accountId, quota = {}) {
  if (opts?.requestRisk && typeof opts.requestRisk === 'object') return opts.requestRisk
  const req = opts?.quotaRequest
  if (!req?.body) return null
  return estimateRequestRisk(req.body, {
    accountId,
    sessionId: req.sessionId,
    now: req.now,
    threshold: largeColdThresholdOf(quota),
    quotaRequest: req,
  })
}

export function isRequestTooLargeInBand({ quotaConfig = {}, risk = null, stale = 0 } = {}) {
  if (!guardLargeColdEnabled(quotaConfig) || !risk) return false
  const threshold = largeColdThresholdOf(quotaConfig)
  const uncached = Number(risk.uncachedTokens) || 0
  const large = risk.largeCold === true || uncached >= threshold
  if (!large) return false
  const coldLarge = risk.largeCold === true || (risk.cold !== false && uncached >= threshold)
  const staleLarge = Number(stale) > 0 && large
  return coldLarge || staleLarge
}
