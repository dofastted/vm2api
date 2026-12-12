/**
 * Failed panel logins, counted per client IP and per username over a sliding window.
 *
 * The edge in front of the public panel host already throttles requests per IP; this is the
 * in-process backstop for direct callers and for password guessing spread over many IPs.
 * Over the limit a login is refused with 429 before the password is hashed, so guessing also
 * stops costing synchronous scrypt time on the gateway's event loop. Only failures count, and a
 * success clears that username and IP, so a legitimate user who mistypes is not locked out.
 */

const DEFAULT_WINDOW_MS = 10 * 60_000
const DEFAULT_MAX_PER_IP = 20
const DEFAULT_MAX_PER_USER = 30
const MAX_TRACKED = 20_000

/** Client IP for throttling: the hop the edge appended (last X-Forwarded-For entry), else the socket. */
export function loginClientIp(req) {
  const xf = String(req?.headers?.['x-forwarded-for'] || '')
    .split(',')
    .map((s) => s.trim())
    .filter(Boolean)
  const raw = xf.length ? xf[xf.length - 1] : req?.socket?.remoteAddress || ''
  return String(raw)
    .replace(/^::ffff:/, '')
    .slice(0, 64)
}

function envInt(raw, fallback) {
  const n = Number(raw)
  return Number.isInteger(n) && n > 0 ? n : fallback
}

export function createPanelLoginLimiter({
  windowMs = DEFAULT_WINDOW_MS,
  maxPerIp = DEFAULT_MAX_PER_IP,
  maxPerUser = DEFAULT_MAX_PER_USER,
  now = () => Date.now(),
  env = process.env,
} = {}) {
  const win = envInt(env?.VM2API_PANEL_LOGIN_WINDOW_MS, windowMs)
  const ipCap = envInt(env?.VM2API_PANEL_LOGIN_MAX_PER_IP, maxPerIp)
  const userCap = envInt(env?.VM2API_PANEL_LOGIN_MAX_PER_USER, maxPerUser)
  const fails = new Map() // key -> number[] (failure timestamps)

  const recent = (key, t) => {
    const list = fails.get(key)
    if (!list) return 0
    while (list.length && list[0] <= t - win) list.shift()
    if (!list.length) fails.delete(key)
    return list.length
  }
  const userKey = (u) =>
    `u:${String(u || '')
      .trim()
      .toLowerCase()}`
  const ipKey = (ip) => `i:${ip}`

  return {
    /** null when allowed, else { retryAfterSec }. */
    check(ip, username) {
      const t = now()
      const overIp = ip && recent(ipKey(ip), t) >= ipCap
      const overUser = username && recent(userKey(username), t) >= userCap
      if (!overIp && !overUser) return null
      const keys = [overIp && ipKey(ip), overUser && userKey(username)].filter(Boolean)
      const oldest = Math.min(...keys.map((k) => fails.get(k)?.[0] ?? t))
      return { retryAfterSec: Math.max(1, Math.ceil((oldest + win - t) / 1000)) }
    },
    fail(ip, username) {
      const t = now()
      if (fails.size >= MAX_TRACKED) {
        for (const k of fails.keys()) {
          recent(k, t)
          if (fails.size < MAX_TRACKED) break
        }
        if (fails.size >= MAX_TRACKED) fails.delete(fails.keys().next().value)
      }
      for (const k of [ip && ipKey(ip), username && userKey(username)].filter(Boolean)) {
        const list = fails.get(k) || []
        list.push(t)
        fails.set(k, list)
      }
    },
    succeed(ip, username) {
      if (ip) fails.delete(ipKey(ip))
      if (username) fails.delete(userKey(username))
    },
  }
}
