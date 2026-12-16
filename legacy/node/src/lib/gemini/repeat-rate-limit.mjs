/**
 * Quarantine for requests Google answers with a bare `429 RESOURCE_EXHAUSTED` on every account.
 *
 * Some long-context requests are rejected this way no matter which account sends them, while other
 * traffic on the same accounts succeeds. Each replay also puts the account's whole Gemini family into
 * the worker's local cooldown, so one client retrying one request can take the entire pool down.
 * Once the identical request was rejected on two accounts it is answered locally for a while.
 */
import crypto from 'node:crypto'
import { isGeminiCooldownFastFailMessage } from './direct-client.mjs'
import { isAccountWideGeminiQuota } from './error-policy.mjs'

export const REPEAT_RATE_LIMIT = Object.freeze({
  // Distinct accounts that must reject the identical request before it is quarantined.
  minAccounts: 2,
  // Small bodies (health probes, "hi") can legitimately repeat during a real rate-limit window.
  minBodyChars: 100_000,
  blockMs: 10 * 60_000,
  // Evidence outlives the block, so the first replay after it expires is limited to one account.
  evidenceTtlMs: 60 * 60_000,
  maxEntries: 500,
})

const UPSTREAM_EXHAUSTED_RE = /RESOURCE_EXHAUSTED|Resource has been exhausted/i
// Google named the account's own quota or rate limit as the cause, so the request is not at fault.
// Anchored: the worker labels every 429, including the bare ones, `gemini_quota_exhausted`.
const ACCOUNT_LIMIT_REASON_RE = /^(?:QUOTA_EXHAUSTED|INSUFFICIENT_G1_CREDITS_BALANCE|RATE_LIMIT_EXCEEDED)$/i

/**
 * Only a 429 that Google itself returned counts. The worker's own cooldown answer
 * ("account … is in active … cooldown") never reached Google and says nothing about the request.
 * Neither does a 429 attributed to the account's own quota: another account may still serve it.
 */
export function isUpstreamResourceExhausted(failure, upstreamStatus) {
  return (
    failure?.localError !== true &&
    failure?.cooldownFastFail !== true &&
    failure?.code === 'gemini_quota_exhausted' &&
    upstreamStatus === 429 &&
    !isGeminiCooldownFastFailMessage(failure?.message) &&
    UPSTREAM_EXHAUSTED_RE.test(String(failure.message || '')) &&
    !ACCOUNT_LIMIT_REASON_RE.test(String(failure.upstreamReason || '').trim()) &&
    !isAccountWideGeminiQuota(failure)
  )
}

/** Stable key for "the same client sent the same request", or null when the body is too small to judge. */
export function repeatRateLimitKey({ apiKeyId, model, body }) {
  if (!body || typeof body !== 'object') return null
  const text = JSON.stringify(body)
  if (text.length < REPEAT_RATE_LIMIT.minBodyChars) return null
  return crypto
    .createHash('sha256')
    .update(`${apiKeyId || ''}\0${model || ''}\0`)
    .update(text)
    .digest('base64url')
}

export function createRepeatRateLimitGuard() {
  // key -> { accounts: Set<string>, blockedUntil, expiresAt }; insertion order doubles as LRU order.
  const entries = new Map()

  function live(key, now) {
    const entry = key ? entries.get(key) : null
    if (entry && entry.expiresAt <= now) {
      entries.delete(key)
      return null
    }
    return entry || null
  }

  return {
    /** Milliseconds the request must still wait, 0 when it may be dispatched. */
    blockedForMs(key, now) {
      return Math.max(0, (live(key, now)?.blockedUntil || 0) - now)
    },
    /** Records one genuine upstream 429; true when the request is now quarantined. */
    recordRejection(key, accountId, now) {
      if (!key) return false
      const entry = live(key, now) || { accounts: new Set(), blockedUntil: 0, expiresAt: 0 }
      entry.accounts.add(accountId)
      entry.expiresAt = now + REPEAT_RATE_LIMIT.evidenceTtlMs
      const blocked = entry.accounts.size >= REPEAT_RATE_LIMIT.minAccounts
      if (blocked) entry.blockedUntil = now + REPEAT_RATE_LIMIT.blockMs
      entries.delete(key)
      entries.set(key, entry)
      if (entries.size > REPEAT_RATE_LIMIT.maxEntries) entries.delete(entries.keys().next().value)
      return blocked
    },
    recordSuccess(key) {
      if (key) entries.delete(key)
    },
  }
}
