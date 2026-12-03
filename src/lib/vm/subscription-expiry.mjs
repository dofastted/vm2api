const EXPIRY_ERROR = '订阅到期时间必须是 YYYY-MM-DD 或有效的 ISO 时间戳'
const MIN_EXPIRY_MS = Date.UTC(2000, 0, 1, 0, 0, 0, 0)
const MAX_EXPIRY_MS = Date.UTC(2100, 11, 31, 23, 59, 59, 999)
const CALENDAR_DATE_RE = /^(\d{4})-(\d{2})-(\d{2})$/
const ISO_DATE_PREFIX_RE = /^(\d{4})-(\d{2})-(\d{2})[T ]/

function validCalendarDate(yearStr, monthStr, dayStr) {
  const y = Number(yearStr)
  const m = Number(monthStr)
  const d = Number(dayStr)
  if (!Number.isInteger(y) || !Number.isInteger(m) || !Number.isInteger(d)) return null
  if (y < 2000 || y > 2100 || m < 1 || m > 12 || d < 1 || d > 31) return null
  const dt = new Date(Date.UTC(y, m - 1, d))
  if (dt.getUTCFullYear() !== y || dt.getUTCMonth() !== m - 1 || dt.getUTCDate() !== d) return null
  return `${String(y).padStart(4, '0')}-${String(m).padStart(2, '0')}-${String(d).padStart(2, '0')}`
}

/**
 * Parse and normalize a manual subscription expiry value (`YYYY-MM-DD`, ISO timestamp, epoch, or null to clear).
 */
export function parseSubscriptionExpiresAt(value) {
  if (value === null || value === '') return { ok: true, value: null }
  if (typeof value === 'string') {
    const trimmed = value.trim()
    if (!trimmed) return { ok: true, value: null }
    const dateMatch = CALENDAR_DATE_RE.exec(trimmed)
    if (dateMatch) {
      const normalized = validCalendarDate(dateMatch[1], dateMatch[2], dateMatch[3])
      return normalized ? { ok: true, value: normalized } : { ok: false, error: EXPIRY_ERROR }
    }
    const isoPrefix = ISO_DATE_PREFIX_RE.exec(trimmed)
    if (!isoPrefix || !validCalendarDate(isoPrefix[1], isoPrefix[2], isoPrefix[3])) {
      return { ok: false, error: EXPIRY_ERROR }
    }
    const ms = Date.parse(trimmed)
    if (!Number.isFinite(ms) || ms < MIN_EXPIRY_MS || ms > MAX_EXPIRY_MS) {
      return { ok: false, error: EXPIRY_ERROR }
    }
    return { ok: true, value: new Date(ms).toISOString() }
  }
  if (typeof value === 'number' && Number.isFinite(value)) {
    const ms = value < 1e12 ? value * 1000 : value
    if (!Number.isFinite(ms) || ms < MIN_EXPIRY_MS || ms > MAX_EXPIRY_MS) {
      return { ok: false, error: EXPIRY_ERROR }
    }
    return { ok: true, value: new Date(ms).toISOString() }
  }
  return { ok: false, error: EXPIRY_ERROR }
}

/**
 * Normalize an account identifier (`account_uuid`, `chatgpt_account_id`, or `email`)
 * used to detect account replacement on a slot.
 */
export function normalizeSubscriptionAccountKey(value) {
  if (typeof value !== 'string') return null
  const trimmed = value.trim()
  if (!trimmed || trimmed.length > 254) return null
  return trimmed.includes('@') ? trimmed.toLowerCase() : trimmed
}

/**
 * Resolve the effective subscription expiry and its source (`manual` | `oauth` | null).
 * Manual overrides are bound to `manualAccount` when present so replacing/wiping an
 * account on the slot prevents stale dates from carrying over.
 */
export function resolveEffectiveSubscriptionExpiry({
  manualAt = null,
  manualAccount = null,
  currentAccount = null,
  oauthAt = null,
} = {}) {
  const cleanManual = typeof manualAt === 'string' && manualAt.trim() ? manualAt.trim() : null
  const savedKey = normalizeSubscriptionAccountKey(manualAccount)
  const liveKey = normalizeSubscriptionAccountKey(currentAccount)
  const manualApplies = Boolean(cleanManual && (!savedKey || liveKey === savedKey))
  if (manualApplies) {
    return {
      subscription_expires_at: cleanManual,
      subscription_expires_source: 'manual',
    }
  }
  const cleanOauth = typeof oauthAt === 'string' && oauthAt.trim() ? oauthAt.trim() : null
  if (cleanOauth) {
    return {
      subscription_expires_at: cleanOauth,
      subscription_expires_source: 'oauth',
    }
  }
  return {
    subscription_expires_at: null,
    subscription_expires_source: null,
  }
}
