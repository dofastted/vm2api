import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { getCacheRuntime, snapshotCacheMetrics } from '../cache/index.mjs'
import { getPgPool } from '../db/database.mjs'
import { atomicWriteJson } from '../vm/vm-file.mjs'
import { isInsecurePanelAdminPassword } from './panel-credentials.mjs'

export function hashKey(key) {
  return crypto.createHash('sha256').update(String(key)).digest('hex')
}

export function timingSafeEqualStr(a, b) {
  const ba = Buffer.from(String(a))
  const bb = Buffer.from(String(b))
  if (ba.length !== bb.length) return false
  return crypto.timingSafeEqual(ba, bb)
}

const REDACTED_SECRET = '***REDACTED***'
const SENSITIVE_KEY_PHRASE =
  /(^|_)(?:authorization|proxy_authorization|password|passwd|passphrase|secret|cookie|set_cookie|credentials?|private_key|api_key|access_token|refresh_token|id_token|auth_token|bearer_token|session_token|session_key|client_secret|oauth_client_secret)(_|$)/

const PEM_PRIVATE_KEY_RE =
  /-----BEGIN(?: [A-Z0-9]+)* PRIVATE KEY-----[\s\S]*?(?:-----END(?: [A-Z0-9]+)* PRIVATE KEY-----|$)/gi
const CREDENTIALED_URL_RE = /\b([a-z][a-z0-9+.-]*:\/\/)[^/@\s]+@/gi
const SECRET_QUERY_RE =
  /([?&](?:api[_-]?key|key|access[_-]?token|refresh[_-]?token|id[_-]?token|token|password|passwd|secret|credential)=)[^&#"'\\\s]+/gi
const SECRET_ASSIGNMENT_RE =
  /((?:^|[,{;\s])["']?(?:authorization|password|passwd|passphrase|secret|credentials?|private[_-]?key|api[_-]?key|access[_-]?token|refresh[_-]?token|id[_-]?token|auth[_-]?token|session[_-]?(?:token|key)|client[_-]?secret|[a-z][a-z0-9_-]{0,127}token|token)["']?\s*[:=]\s*)("(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|[^,;&}\s]+)/gi
const KNOWN_SECRET_RE =
  /\b(?:sk-[A-Za-z0-9_-]{8,}|(?:rk|pk)_live_[A-Za-z0-9]{16,}|[a-z]{2,4}_sk_[A-Za-z0-9_-]{20,}|gh[pousr]_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{36,}|glpat-[A-Za-z0-9_-]{20,}|AIza[0-9A-Za-z_-]{24,}|xox[abposr]-[0-9A-Za-z-]{10,}|(?:AKIA|ASIA)[0-9A-Z]{16}|(?:hf|gsk)_[A-Za-z0-9]{24,}|xai-[A-Za-z0-9_-]{24,}|npm_[A-Za-z0-9]{30,}|ya29\.[A-Za-z0-9_-]{20,}|1\/\/[0-9A-Za-z_-]{16,}|eyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,})\b/gi

function normalizeSensitiveKey(key) {
  return String(key)
    .replace(/([a-z0-9])([A-Z])/g, '$1_$2')
    .replace(/[^a-z0-9]+/gi, '_')
    .replace(/^_+|_+$/g, '')
    .toLowerCase()
}

/** True when a structured field name denotes credential or authentication material. */
export function isSensitiveKey(key) {
  const normalized = normalizeSensitiveKey(key)
  if (!normalized) return false
  const compact = normalized.replaceAll('_', '')
  if (
    ['apikey', 'privatekey', 'clientsecret', 'accesstoken', 'refreshtoken', 'idtoken', 'authtoken'].includes(
      compact,
    )
  ) {
    return true
  }
  return normalized === 'token' || normalized.endsWith('_token') || SENSITIVE_KEY_PHRASE.test(normalized)
}

/** Mask secrets embedded in otherwise legitimate free-form text. */
export function redactSecretText(value) {
  return String(value)
    .replace(PEM_PRIVATE_KEY_RE, REDACTED_SECRET)
    .replace(CREDENTIALED_URL_RE, `$1${REDACTED_SECRET}@`)
    .replace(/\bBearer[ \t]+[A-Za-z0-9._~+/=-]+/gi, `Bearer ${REDACTED_SECRET}`)
    .replace(SECRET_QUERY_RE, `$1${REDACTED_SECRET}`)
    .replace(SECRET_ASSIGNMENT_RE, (_match, prefix, secret) => {
      const quote =
        secret[0] === '"' || secret[0] === "'" ? secret[0] : prefix.trimEnd().endsWith(':') ? '"' : ''
      return `${prefix}${quote}${REDACTED_SECRET}${quote}`
    })
    .replace(KNOWN_SECRET_RE, REDACTED_SECRET)
}

/** Serialize a value after recursively masking sensitive fields and credential-shaped text. */
export function redactSecrets(obj) {
  return JSON.stringify(obj, (key, value) => {
    if (key && isSensitiveKey(key)) return REDACTED_SECRET
    return typeof value === 'string' ? redactSecretText(value) : value
  })
}

function isGoogleGeminiApiPath(rawUrl) {
  if (typeof rawUrl !== 'string') return false
  const pathname = rawUrl.split('?', 1)[0]
  return (
    pathname === '/v1beta/models' ||
    pathname.startsWith('/v1beta/models/') ||
    pathname === '/v1/models' ||
    pathname.startsWith('/v1/models/')
  )
}

export function extractApiKey(req) {
  const auth = req.headers.authorization || ''
  if (typeof auth === 'string' && auth.toLowerCase().startsWith('bearer ')) {
    const t = auth.slice(7).trim()
    // panel session tokens are not API keys
    if (t.startsWith('kin-panel-')) return ''
    return t
  }
  if (req.headers['x-api-key']) return String(req.headers['x-api-key']).trim()
  if (req.headers['x-goog-api-key']) {
    const t = String(req.headers['x-goog-api-key']).trim()
    if (t.startsWith('kin-panel-')) return ''
    return t
  }
  if (isGoogleGeminiApiPath(req.url)) {
    try {
      const q = new URL(req.url, 'http://127.0.0.1').searchParams.get('key')
      const t = typeof q === 'string' ? q.trim() : ''
      if (t && !t.startsWith('kin-panel-')) return t
    } catch {}
  }
  return ''
}

const MAX_RATE_LIMIT_BUCKETS = 10_000

/** Simple token bucket per key; non-positive capacity or refill disables throttling. */
export function createRateLimiter({ capacity = 60, refillPerSec = 1, maxKeys = MAX_RATE_LIMIT_BUCKETS } = {}) {
  if (!(capacity > 0) || !(refillPerSec > 0)) return () => true
  const cap = Number.isInteger(maxKeys) && maxKeys > 0 ? maxKeys : MAX_RATE_LIMIT_BUCKETS
  const buckets = new Map()
  const sweep = (now) => {
    for (const [k, entry] of buckets) {
      const refilled = entry.tokens + ((now - entry.updated) / 1000) * refillPerSec
      if (refilled >= capacity) buckets.delete(k)
    }
    while (buckets.size >= cap) {
      const oldest = buckets.keys().next().value
      if (oldest === undefined) break
      buckets.delete(oldest)
    }
  }
  return function allow(key) {
    const now = Date.now()
    let b = buckets.get(key)
    if (!b) {
      if (buckets.size >= cap) sweep(now)
      b = { tokens: capacity, updated: now }
      buckets.set(key, b)
    }
    const elapsed = (now - b.updated) / 1000
    b.tokens = Math.min(capacity, b.tokens + elapsed * refillPerSec)
    b.updated = now
    if (b.tokens < 1) return false
    b.tokens -= 1
    return true
  }
}

/** Panel admin credentials (env override) */
export function getPanelAdmin() {
  return {
    username: process.env.VM2API_ADMIN_USER || process.env.KIN_ADMIN_USER || 'admin',
    password: process.env.VM2API_ADMIN_PASSWORD || process.env.KIN_ADMIN_PASSWORD || '',
  }
}

const SESSION_TTL_MS = 7 * 24 * 3600 * 1000
const MAX_PANEL_SESSIONS = 10_000
const SESSION_RELOAD_COOLDOWN_MS = 1_000
const SESSION_RENEW_SAVE_DEBOUNCE_MS = 1_000
const SESSION_NEG_CACHE_TTL_MS = 3_000
const SESSION_PG_PRUNE_INTERVAL_MS = 10 * 60_000
const SESSION_PG_PRUNE_BATCH = 500
const SESSION_REDIS_KEY_PREFIX = 'session:panel:'
const USER_SESSIONS_REDIS_PREFIX = 'panel:user_sess:'
const EXIT_FLUSHERS_SYM = Symbol.for('vm2api.panelSessionExitFlushers')

// Classic Redis 2.6+ Lua (no Redis 7+ PEXPIRE GT): atomically write session + index member and
// extend user set TTL only when unset (-1) or shorter than the new session TTL.
const LUA_SET_PANEL_SESSION = `
redis.call('SET', KEYS[1], ARGV[1], 'PX', tonumber(ARGV[2]))
redis.call('SADD', KEYS[2], ARGV[3])
local cur = redis.call('PTTL', KEYS[2])
local want = tonumber(ARGV[2])
if cur < want then
  redis.call('PEXPIRE', KEYS[2], want)
end
return 1
`

// Classic Redis 2.6+ atomic GET+DEL (avoids GETDEL on older Redis).
const LUA_GET_DEL_PANEL_SESSION = `
local v = redis.call('GET', KEYS[1])
redis.call('DEL', KEYS[1])
return v
`

const panelSessions = new Map() // sha256(token) -> { user, role, exp, buyer, user_id? }
const legacyFileSessions = new Map() // dual-read snapshot of panel-sessions.json (replaced on change)
const promotedLegacyHashes = new Map() // sha256(token) -> { pg: boolean, redis: boolean }
const negSessionCache = new Map() // sha256(token) -> { exp: number, fileSig: string | null }
const pendingSyncOps = new Set() // tracked write-through promises from sync create/revoke helpers
let _authenticateUser = null
let _lookupRole = null
let _sessionGetCacheRuntime = null
let _sessionGetPgPool = null
let _sessionStoreModeOverride = null
let lastLoadedFile = ''
let lastLoadedSig = null // null | 'missing' | `${ino}:${size}:${mtimeNs}:${ctimeNs}`
let lastMissReloadAt = 0
let legacyLoadedFile = ''
let legacyLoadedSig = null
let legacyLastMissReloadAt = 0
let lastRenewSaveAt = 0
let pendingRenewTimer = null
let pendingRenewSave = false
let pendingRenewFile = ''
let asyncSaveInFlight = null
let saveGeneration = 0
let lastPgPruneAt = 0
let pgPruneInFlight = null
let lastRemoteWarnAt = 0

/** Optional DB-backed panel users. Env admin remains a fallback. */
export function attachPanelAuth({ authenticate, lookupRole } = {}) {
  _authenticateUser = typeof authenticate === 'function' ? authenticate : null
  _lookupRole = typeof lookupRole === 'function' ? lookupRole : null
}

/** Resolve panel session store switch: `VM2API_SESSION_STORE=file|redis` (default `redis`). */
export function resolvePanelSessionStoreMode(env = process.env) {
  const raw = String(env?.VM2API_SESSION_STORE || '')
    .trim()
    .toLowerCase()
  return raw === 'file' ? 'file' : 'redis'
}

/** Optional DI hook for cache runtime / PG pool providers (wired by server.mjs or tests). */
export function configurePanelSessionStore({ getCacheRuntime: getRt, getPgPool: getPool, mode } = {}) {
  _sessionGetCacheRuntime = typeof getRt === 'function' ? getRt : null
  _sessionGetPgPool = typeof getPool === 'function' ? getPool : null
  _sessionStoreModeOverride = mode === 'file' || mode === 'redis' ? mode : null
  negSessionCache.clear()
}

function warnRemoteSession(op, err) {
  if (err?.code === '42P01') return
  const now = Date.now()
  if (now - lastRemoteWarnAt < 30_000) return
  lastRemoteWarnAt = now
  console.warn(`kin-security: panel session ${op} degraded: ${err?.message || err}`)
}

function sessionRedisKey(tokenHash) {
  return `${SESSION_REDIS_KEY_PREFIX}${tokenHash}`
}

function userSessionsRedisKey(username) {
  const encoded = String(username || '')
    .replaceAll('%', '%25')
    .replaceAll(':', '%3A')
  return `${USER_SESSIONS_REDIS_PREFIX}${encoded}`
}

function resolveSessionBackends(opts = {}) {
  const mode =
    opts.mode === 'file' || opts.mode === 'redis'
      ? opts.mode
      : _sessionStoreModeOverride || resolvePanelSessionStoreMode(opts.env)
  if (mode === 'file') {
    return { mode: 'file', stateClient: null, hasRedis: false, pgPool: null, hasPg: false, useRemote: false }
  }
  let cacheRuntime = null
  if (opts.cacheRuntime !== undefined) {
    cacheRuntime = opts.cacheRuntime
  } else if (_sessionGetCacheRuntime) {
    cacheRuntime = _sessionGetCacheRuntime()
  } else if (snapshotCacheMetrics() !== null) {
    cacheRuntime = getCacheRuntime()
  }
  const stateClient =
    opts.stateClient !== undefined ? opts.stateClient : (cacheRuntime?.stateClient ?? cacheRuntime?.client ?? null)
  const pgPool = opts.pgPool !== undefined ? opts.pgPool : _sessionGetPgPool ? _sessionGetPgPool() : getPgPool()
  const hasRedis = Boolean(stateClient && stateClient.hasRedis)
  const hasPg = Boolean(pgPool && typeof pgPool.query === 'function')
  return { mode: 'redis', stateClient, hasRedis, pgPool, hasPg, useRemote: hasRedis || hasPg }
}

function boundMapInsert(map, key, value, maxSize = MAX_PANEL_SESSIONS) {
  if (map.has(key)) map.delete(key)
  while (map.size >= maxSize) {
    const oldest = map.keys().next().value
    if (oldest === undefined) break
    map.delete(oldest)
  }
  map.set(key, value)
}

function trackPendingSyncOp(promise) {
  const tracked = Promise.resolve(promise).catch(() => {})
  pendingSyncOps.add(tracked)
  tracked.finally(() => {
    pendingSyncOps.delete(tracked)
  })
  return tracked
}

async function awaitPendingSyncOps() {
  while (pendingSyncOps.size > 0) {
    await Promise.allSettled([...pendingSyncOps])
  }
}

function parseCreateArgs(ttlMs, extra, opts) {
  if (ttlMs && typeof ttlMs === 'object') {
    const obj = ttlMs
    const runtimeOpts = extra && typeof extra === 'object' ? { ...obj, ...extra } : obj
    const resolvedTtl = Number.isFinite(Number(obj.ttlMs)) && Number(obj.ttlMs) > 0 ? Number(obj.ttlMs) : SESSION_TTL_MS
    return { ttlMs: resolvedTtl, extra: obj, opts: runtimeOpts }
  }
  const resolvedTtl = Number.isFinite(Number(ttlMs)) && Number(ttlMs) > 0 ? Number(ttlMs) : SESSION_TTL_MS
  const safeExtra = extra && typeof extra === 'object' ? extra : {}
  const runtimeOpts = opts && typeof opts === 'object' ? opts : safeExtra
  return { ttlMs: resolvedTtl, extra: safeExtra, opts: runtimeOpts }
}

function resolveSessionRole(entry) {
  if (!entry.role && _lookupRole) {
    entry.role = _lookupRole(entry.user) || null
  }
  if (!entry.role) {
    const admin = getPanelAdmin()
    entry.role = admin.username && entry.user === admin.username ? 'admin' : 'user'
  }
  return entry
}

function extractUserId(extra) {
  const explicit = extra?.userId ?? extra?.user_id
  if (explicit != null && String(explicit) !== '') return String(explicit)
  if (extra?.buyer && typeof extra.buyer === 'object' && extra.buyer.id != null && String(extra.buyer.id) !== '') {
    return String(extra.buyer.id)
  }
  return null
}

function normalizeSessionEntry(raw) {
  if (!raw || typeof raw !== 'object') return null
  const user = typeof raw.user === 'string' ? raw.user : typeof raw.username === 'string' ? raw.username : ''
  const exp = Number(raw.exp)
  if (!user || !Number.isFinite(exp)) return null
  const entry = {
    user,
    role: raw.role || null,
    buyer: raw.buyer,
    exp,
  }
  const uid = raw.user_id ?? raw.userId
  if (uid != null && String(uid) !== '') entry.user_id = String(uid)
  return entry
}

function serializeSessionForRedis(entry) {
  const payload = { user: entry.user, role: entry.role, exp: entry.exp }
  if (entry.user_id != null) payload.user_id = entry.user_id
  if (entry.buyer !== undefined) payload.buyer = entry.buyer
  return JSON.stringify(payload)
}

function parseBuyerJson(raw) {
  if (raw == null || raw === '') return undefined
  try {
    return JSON.parse(raw)
  } catch {
    return undefined
  }
}

function panelSessionKey(token) {
  return crypto
    .createHash('sha256')
    .update(String(token || ''))
    .digest('hex')
}

function sessionFile() {
  const dir = process.env.KIN_DATA_DIR || path.join(process.cwd(), 'data')
  return path.join(dir, 'panel-sessions.json')
}

function statSessionFile(file) {
  try {
    const st = fs.statSync(file, { bigint: true })
    return `${st.ino}:${st.size}:${st.mtimeNs}:${st.ctimeNs}`
  } catch (err) {
    if (err?.code === 'ENOENT') return 'missing'
    return null
  }
}

function registerExitFlusher(fn) {
  let set = globalThis[EXIT_FLUSHERS_SYM]
  if (!set) {
    set = new Set()
    globalThis[EXIT_FLUSHERS_SYM] = set
    process.once('exit', () => {
      for (const flush of [...set]) {
        try {
          flush()
        } catch {}
      }
      set.clear()
    })
  }
  set.add(fn)
}

function unregisterExitFlusher(fn) {
  globalThis[EXIT_FLUSHERS_SYM]?.delete(fn)
}

function exitFlushPendingSessions() {
  if (!pendingRenewSave && !pendingRenewTimer && !asyncSaveInFlight) return
  if (pendingRenewFile && pendingRenewFile !== sessionFile()) return
  saveSessions()
}

function clearPendingRenewTimer() {
  if (pendingRenewTimer) {
    clearTimeout(pendingRenewTimer)
    pendingRenewTimer = null
  }
}

function tightenSessionFile(file) {
  try {
    const mode = fs.statSync(file).mode & 0o777
    if (mode !== 0o600) fs.chmodSync(file, 0o600)
  } catch (err) {
    if (err?.code === 'ENOENT') return
    console.warn(`kin-security: failed to tighten panel sessions: ${err.message}`)
  }
}

function loadSessions({ force = false, statSig } = {}) {
  try {
    const f = sessionFile()
    const sig = statSig !== undefined ? statSig : statSessionFile(f)
    if (sig === 'missing') {
      lastLoadedFile = f
      lastLoadedSig = 'missing'
      return false
    }
    if (!force && f === lastLoadedFile && sig != null && sig === lastLoadedSig) {
      return false
    }
    tightenSessionFile(f)
    const raw = JSON.parse(fs.readFileSync(f, 'utf8'))
    const now = Date.now()
    for (const [storedKey, s] of Object.entries(raw || {})) {
      if (s && s.exp > now) {
        const key = storedKey.startsWith('kin-panel-') ? panelSessionKey(storedKey) : storedKey
        const entry = { user: s.user, role: s.role || null, exp: s.exp, buyer: s.buyer }
        if (s.user_id != null && String(s.user_id) !== '') entry.user_id = String(s.user_id)
        panelSessions.set(key, entry)
      }
    }
    lastLoadedFile = f
    lastLoadedSig = statSessionFile(f) ?? sig
    return true
  } catch (err) {
    console.warn(`kin-security: failed to load panel sessions: ${err.message}`)
    return false
  }
}

function prunePanelSessions(now = Date.now()) {
  for (const [token, s] of panelSessions.entries()) {
    if (!s || s.exp <= now) panelSessions.delete(token)
  }
  while (panelSessions.size > MAX_PANEL_SESSIONS) {
    const oldest = panelSessions.keys().next().value
    if (oldest === undefined) break
    panelSessions.delete(oldest)
  }
}

function snapshotActiveSessions(now = Date.now()) {
  prunePanelSessions(now)
  const obj = {}
  for (const [token, s] of panelSessions.entries()) {
    if (s.exp > now) obj[token] = s
  }
  return obj
}

function saveSessions() {
  saveGeneration += 1
  pendingRenewSave = false
  pendingRenewFile = ''
  clearPendingRenewTimer()
  unregisterExitFlusher(exitFlushPendingSessions)
  try {
    const f = sessionFile()
    fs.mkdirSync(path.dirname(f), { recursive: true })
    const obj = snapshotActiveSessions(Date.now())
    atomicWriteJson(f, obj, { mode: 0o600 })
    lastLoadedFile = f
    lastLoadedSig = statSessionFile(f)
  } catch (err) {
    console.warn(`kin-security: failed to persist panel sessions: ${err.message}`)
  }
}

async function flushRenewSaveAsync() {
  if (asyncSaveInFlight) return asyncSaveInFlight
  if (!pendingRenewSave) return
  const f = sessionFile()
  if (pendingRenewFile && pendingRenewFile !== f) {
    pendingRenewSave = false
    pendingRenewFile = ''
    unregisterExitFlusher(exitFlushPendingSessions)
    return
  }
  pendingRenewSave = false
  const gen = saveGeneration
  const dir = path.dirname(f)
  const tmp = `${f}.${process.pid}.${crypto.randomBytes(6).toString('hex')}.tmp`
  const payload = JSON.stringify(snapshotActiveSessions(Date.now()), null, 2) + '\n'
  const run = (async () => {
    try {
      await fs.promises.mkdir(dir, { recursive: true })
      await fs.promises.writeFile(tmp, payload, { mode: 0o600 })
      if (saveGeneration !== gen || f !== sessionFile()) {
        await fs.promises.rm(tmp, { force: true }).catch(() => {})
        return
      }
      fs.renameSync(tmp, f)
      lastRenewSaveAt = Date.now()
      lastLoadedFile = f
      lastLoadedSig = statSessionFile(f)
    } catch (err) {
      await fs.promises.rm(tmp, { force: true }).catch(() => {})
      console.warn(`kin-security: failed to persist panel sessions: ${err.message}`)
    }
  })()
  asyncSaveInFlight = run.finally(() => {
    if (asyncSaveInFlight === run) asyncSaveInFlight = null
    if (pendingRenewSave) {
      if (!pendingRenewTimer) {
        pendingRenewTimer = setTimeout(() => {
          pendingRenewTimer = null
          void flushRenewSaveAsync()
        }, SESSION_RENEW_SAVE_DEBOUNCE_MS)
        pendingRenewTimer.unref?.()
      }
    } else if (!pendingRenewTimer) {
      pendingRenewFile = ''
      unregisterExitFlusher(exitFlushPendingSessions)
    }
  })
  return asyncSaveInFlight
}

function scheduleRenewSave(now = Date.now()) {
  if (!pendingRenewSave && !asyncSaveInFlight && now - lastRenewSaveAt >= SESSION_RENEW_SAVE_DEBOUNCE_MS) {
    saveSessions()
    lastRenewSaveAt = now
    return
  }
  saveGeneration += 1
  pendingRenewSave = true
  pendingRenewFile = sessionFile()
  registerExitFlusher(exitFlushPendingSessions)
  if (pendingRenewTimer) return
  const waitMs = Math.max(20, SESSION_RENEW_SAVE_DEBOUNCE_MS - (now - lastRenewSaveAt))
  pendingRenewTimer = setTimeout(() => {
    pendingRenewTimer = null
    void flushRenewSaveAsync()
  }, waitMs)
  pendingRenewTimer.unref?.()
}

function loadLegacyFileSessions({ force = false, statSig, now = Date.now() } = {}) {
  try {
    const f = sessionFile()
    const sig = statSig !== undefined ? statSig : statSessionFile(f)
    if (sig === 'missing') {
      legacyFileSessions.clear()
      legacyLoadedFile = f
      legacyLoadedSig = 'missing'
      return false
    }
    if (!force && f === legacyLoadedFile && sig != null && sig === legacyLoadedSig) {
      return false
    }
    tightenSessionFile(f)
    const raw = JSON.parse(fs.readFileSync(f, 'utf8'))
    // Replace snapshot completely so revocations written by another process cannot resurrect.
    legacyFileSessions.clear()
    for (const [storedKey, s] of Object.entries(raw || {})) {
      if (s && s.exp > now) {
        const key = storedKey.startsWith('kin-panel-') ? panelSessionKey(storedKey) : storedKey
        const entry = normalizeSessionEntry(s)
        if (entry) legacyFileSessions.set(key, entry)
      }
    }
    legacyLoadedFile = f
    legacyLoadedSig = statSessionFile(f) ?? sig
    return true
  } catch (err) {
    console.warn(`kin-security: failed to load legacy panel sessions: ${err.message}`)
    return false
  }
}

function lookupLegacyFileSession(tokenHash, now = Date.now()) {
  const f = sessionFile()
  if (f !== legacyLoadedFile) {
    legacyLoadedSig = null
    legacyLastMissReloadAt = 0
  }
  const sig = statSessionFile(f)
  if (sig === 'missing') {
    legacyFileSessions.clear()
    legacyLoadedFile = f
    legacyLoadedSig = 'missing'
    return { entry: null, fileSig: 'missing' }
  }
  if (sig != null && sig !== legacyLoadedSig) {
    // Always reload when the file changed if we currently hold a cached hit (prevents serving revoked entries);
    // throttle consecutive fruitless miss reloads using the #3188 1s cooldown.
    const hadCached = legacyFileSessions.has(tokenHash)
    if (hadCached || legacyLoadedSig === null || now - legacyLastMissReloadAt >= SESSION_RELOAD_COOLDOWN_MS) {
      loadLegacyFileSessions({ force: true, statSig: sig, now })
      if (!legacyFileSessions.has(tokenHash)) legacyLastMissReloadAt = now
    }
  }
  const entry = legacyFileSessions.get(tokenHash) || null
  if (!entry) return { entry: null, fileSig: legacyLoadedSig ?? sig }
  if (now > entry.exp) {
    legacyFileSessions.delete(tokenHash)
    return { entry: null, fileSig: legacyLoadedSig ?? sig }
  }
  return { entry: { ...entry }, fileSig: legacyLoadedSig ?? sig }
}

function removeLegacyFileSessions(predicate) {
  const f = sessionFile()
  const sig = statSessionFile(f)
  if (sig === 'missing') {
    legacyFileSessions.clear()
    legacyLoadedFile = f
    legacyLoadedSig = 'missing'
    return []
  }
  try {
    const raw = JSON.parse(fs.readFileSync(f, 'utf8'))
    if (!raw || typeof raw !== 'object') return []
    const now = Date.now()
    const next = {}
    const removedHashes = []
    let changed = false
    for (const [storedKey, s] of Object.entries(raw)) {
      const key = storedKey.startsWith('kin-panel-') ? panelSessionKey(storedKey) : storedKey
      if (!s || s.exp <= now) {
        changed = true
        continue
      }
      if (predicate(key, s)) {
        removedHashes.push(key)
        changed = true
        continue
      }
      next[storedKey] = s
    }
    if (changed && removedHashes.length > 0) {
      atomicWriteJson(f, next, { mode: 0o600 })
      const updatedSig = statSessionFile(f)
      legacyFileSessions.clear()
      for (const [storedKey, s] of Object.entries(next)) {
        const key = storedKey.startsWith('kin-panel-') ? panelSessionKey(storedKey) : storedKey
        const entry = normalizeSessionEntry(s)
        if (entry) legacyFileSessions.set(key, entry)
      }
      legacyLoadedFile = f
      legacyLoadedSig = updatedSig
      lastLoadedFile = f
      lastLoadedSig = updatedSig
    }
    return removedHashes
  } catch (err) {
    if (err?.code !== 'ENOENT') {
      console.warn(`kin-security: failed to update legacy panel sessions: ${err.message}`)
    }
    return []
  }
}

async function writeSessionToRedis(stateClient, tokenHash, entry, now = Date.now()) {
  if (!stateClient || !stateClient.hasRedis) return false
  const ttlMs = Math.max(1, Math.floor(entry.exp - now))
  const sKey = sessionRedisKey(tokenHash)
  const uKey = userSessionsRedisKey(entry.user)
  const payload = serializeSessionForRedis(entry)
  try {
    if (typeof stateClient.evalLua === 'function') {
      const res = await stateClient.evalLua(LUA_SET_PANEL_SESSION, [sKey, uKey], [payload, String(ttlMs), tokenHash])
      return res != null
    }
    if (typeof stateClient.execPipeline === 'function') {
      const res = await stateClient.execPipeline((pipe, rKey) => {
        pipe.set(rKey(sKey), payload, 'PX', ttlMs)
        pipe.sadd(rKey(uKey), tokenHash)
        pipe.pexpire(rKey(uKey), ttlMs)
      })
      return Array.isArray(res) && res.length > 0 && !res[0]?.[0]
    }
    if (typeof stateClient.setRaw === 'function') {
      return Boolean(await stateClient.setRaw(sKey, payload, ttlMs))
    }
  } catch (err) {
    warnRemoteSession('redis write', err)
  }
  return false
}

async function readSessionFromRedis(stateClient, tokenHash) {
  if (!stateClient || !stateClient.hasRedis) return { ok: false, entry: null }
  const sKey = sessionRedisKey(tokenHash)
  try {
    let raw = null
    if (typeof stateClient.execPipeline === 'function') {
      const res = await stateClient.execPipeline((pipe, rKey) => {
        pipe.get(rKey(sKey))
      })
      if (!Array.isArray(res) || res.length === 0 || res[0]?.[0]) {
        return { ok: false, entry: null }
      }
      raw = res[0]?.[1] ?? null
    } else if (typeof stateClient.getRaw === 'function') {
      raw = await stateClient.getRaw(sKey)
      if (!stateClient.hasRedis && raw == null) return { ok: false, entry: null }
    } else {
      return { ok: false, entry: null }
    }
    if (raw == null) return { ok: true, entry: null }
    try {
      const parsed = normalizeSessionEntry(JSON.parse(raw))
      if (!parsed) {
        await stateClient.delRaw?.(sKey).catch(() => {})
        return { ok: true, entry: null }
      }
      return { ok: true, entry: parsed }
    } catch {
      await stateClient.delRaw?.(sKey).catch(() => {})
      return { ok: true, entry: null }
    }
  } catch (err) {
    warnRemoteSession('redis read', err)
    return { ok: false, entry: null }
  }
}

async function deleteSessionFromRedis(stateClient, tokenHash, knownUser = null) {
  if (!stateClient || !stateClient.hasRedis) return { ok: false, deleted: false, user: knownUser }
  const sKey = sessionRedisKey(tokenHash)
  let user = knownUser
  let deleted = false
  try {
    if (!user && typeof stateClient.evalLua === 'function') {
      const prev = await stateClient.evalLua(LUA_GET_DEL_PANEL_SESSION, [sKey], [])
      if (typeof prev === 'string') {
        deleted = true
        try {
          user = JSON.parse(prev)?.user || null
        } catch {}
      }
    } else if (typeof stateClient.execPipeline === 'function') {
      const res = await stateClient.execPipeline((pipe, rKey) => {
        if (!user) pipe.get(rKey(sKey))
        pipe.del(rKey(sKey))
        if (user) pipe.srem(rKey(userSessionsRedisKey(user)), tokenHash)
      })
      if (!Array.isArray(res)) return { ok: false, deleted: false, user }
      if (!user) {
        const prev = res[0]?.[1]
        if (typeof prev === 'string') {
          try {
            user = JSON.parse(prev)?.user || null
          } catch {}
        }
        deleted = Number(res[1]?.[1]) > 0
      } else {
        deleted = Number(res[0]?.[1]) > 0
        return { ok: true, deleted, user }
      }
    } else if (typeof stateClient.delRaw === 'function') {
      deleted = (await stateClient.delRaw(sKey)) > 0
    }
    if (user && typeof stateClient.execPipeline === 'function') {
      await stateClient.execPipeline((pipe, rKey) => {
        pipe.srem(rKey(userSessionsRedisKey(user)), tokenHash)
      })
    }
    return { ok: true, deleted, user }
  } catch (err) {
    warnRemoteSession('redis delete', err)
    return { ok: false, deleted, user }
  }
}

async function revokeUserSessionsFromRedis(stateClient, username, exceptHash, extraHashes = []) {
  const revoked = new Set()
  if (!stateClient || !stateClient.hasRedis) return { ok: false, revoked }
  const uKey = userSessionsRedisKey(username)
  try {
    const candidates = new Set(extraHashes)
    if (typeof stateClient.execPipeline === 'function') {
      const smem = await stateClient.execPipeline((pipe, rKey) => {
        pipe.smembers(rKey(uKey))
      })
      if (!Array.isArray(smem) || smem[0]?.[0]) return { ok: false, revoked }
      const members = Array.isArray(smem[0]?.[1]) ? smem[0][1] : []
      for (const h of members) {
        if (h) candidates.add(String(h))
      }
    }
    if (exceptHash) candidates.delete(exceptHash)
    const toRemove = [...candidates]
    const CHUNK = 500
    if (typeof stateClient.execPipeline === 'function') {
      for (let i = 0; i < toRemove.length; i += CHUNK) {
        const slice = toRemove.slice(i, i + CHUNK)
        const res = await stateClient.execPipeline((pipe, rKey) => {
          for (const h of slice) pipe.del(rKey(sessionRedisKey(h)))
          if (exceptHash) pipe.srem(rKey(uKey), ...slice)
        })
        if (Array.isArray(res)) {
          for (let j = 0; j < slice.length; j += 1) {
            if (!res[j]?.[0] && Number(res[j]?.[1]) > 0) revoked.add(slice[j])
          }
        }
      }
      if (!exceptHash) {
        await stateClient.execPipeline((pipe, rKey) => {
          pipe.del(rKey(uKey))
        })
      }
    } else if (typeof stateClient.delRaw === 'function' && toRemove.length > 0) {
      await stateClient.delRaw(toRemove.map((h) => sessionRedisKey(h)))
      if (!exceptHash) await stateClient.delRaw(uKey)
      for (const h of toRemove) revoked.add(h)
    }
    return { ok: true, revoked }
  } catch (err) {
    warnRemoteSession('redis revoke-user', err)
    return { ok: false, revoked }
  }
}

async function upsertSessionPg(pgPool, tokenHash, entry) {
  if (!pgPool || typeof pgPool.query !== 'function') return false
  try {
    const role = entry.role || 'user'
    const userId = entry.user_id != null ? String(entry.user_id) : null
    const buyerJson = entry.buyer !== undefined ? JSON.stringify(entry.buyer) : null
    await pgPool.query(
      `INSERT INTO panel_sessions (token_hash, username, role, user_id, buyer_json, expires_at, created_at, updated_at)
       VALUES ($1, $2, $3, $4, $5, to_timestamp($6::double precision / 1000.0), NOW(), NOW())
       ON CONFLICT (token_hash) DO UPDATE SET
         username = EXCLUDED.username,
         role = EXCLUDED.role,
         user_id = EXCLUDED.user_id,
         buyer_json = EXCLUDED.buyer_json,
         expires_at = EXCLUDED.expires_at,
         updated_at = NOW()`,
      [tokenHash, entry.user, role, userId, buyerJson, entry.exp],
    )
    return true
  } catch (err) {
    warnRemoteSession('pg upsert', err)
    return false
  }
}

async function readSessionFromPg(pgPool, tokenHash, now = Date.now()) {
  if (!pgPool || typeof pgPool.query !== 'function') return { ok: false, entry: null, expired: false, user: null }
  try {
    const res = await pgPool.query(
      `SELECT username, role, user_id, buyer_json,
              ROUND(EXTRACT(EPOCH FROM expires_at) * 1000)::BIGINT AS exp_ms
       FROM panel_sessions
       WHERE token_hash = $1`,
      [tokenHash],
    )
    const row = res?.rows?.[0]
    if (!row) return { ok: true, entry: null, expired: false, user: null }
    const exp = Number(row.exp_ms)
    if (!Number.isFinite(exp) || now > exp) {
      return { ok: true, entry: null, expired: true, user: row.username || null }
    }
    const entry = {
      user: row.username,
      role: row.role || null,
      buyer: parseBuyerJson(row.buyer_json),
      exp,
    }
    if (row.user_id != null && String(row.user_id) !== '') entry.user_id = String(row.user_id)
    return { ok: true, entry, expired: false, user: row.username }
  } catch (err) {
    warnRemoteSession('pg read', err)
    return { ok: false, entry: null, expired: false, user: null }
  }
}

async function deleteSessionFromPg(pgPool, tokenHash) {
  if (!pgPool || typeof pgPool.query !== 'function') return { ok: false, deleted: false, user: null }
  try {
    const res = await pgPool.query('DELETE FROM panel_sessions WHERE token_hash = $1 RETURNING username', [tokenHash])
    const row = res?.rows?.[0]
    return { ok: true, deleted: Boolean(row), user: row?.username || null }
  } catch (err) {
    warnRemoteSession('pg delete', err)
    return { ok: false, deleted: false, user: null }
  }
}

async function deleteUserSessionsFromPg(pgPool, username, exceptHash) {
  if (!pgPool || typeof pgPool.query !== 'function') return { ok: false, hashes: [] }
  try {
    const res = exceptHash
      ? await pgPool.query('DELETE FROM panel_sessions WHERE username = $1 AND token_hash <> $2 RETURNING token_hash', [
          username,
          exceptHash,
        ])
      : await pgPool.query('DELETE FROM panel_sessions WHERE username = $1 RETURNING token_hash', [username])
    return { ok: true, hashes: (res?.rows || []).map((r) => r.token_hash).filter(Boolean) }
  } catch (err) {
    warnRemoteSession('pg revoke-user', err)
    return { ok: false, hashes: [] }
  }
}

/** Bounded, throttled pruning of expired rows in PG `panel_sessions` (no background timer). */
export async function pruneExpiredPanelSessionsAsync({
  pgPool: explicitPool,
  limit = SESSION_PG_PRUNE_BATCH,
  now = Date.now(),
  force = false,
} = {}) {
  const pool = explicitPool !== undefined ? explicitPool : _sessionGetPgPool ? _sessionGetPgPool() : getPgPool()
  if (!pool || typeof pool.query !== 'function') return 0
  if (!force && now - lastPgPruneAt < SESSION_PG_PRUNE_INTERVAL_MS) return 0
  if (pgPruneInFlight) return pgPruneInFlight
  const batch = Math.max(1, Math.min(5_000, Math.floor(Number(limit) || SESSION_PG_PRUNE_BATCH)))
  lastPgPruneAt = now
  const run = (async () => {
    try {
      const res = await pool.query(
        `DELETE FROM panel_sessions
         WHERE token_hash IN (
           SELECT token_hash FROM panel_sessions
           WHERE expires_at <= to_timestamp($1::double precision / 1000.0)
           LIMIT $2
         )`,
        [now, batch],
      )
      return Number(res?.rowCount) || 0
    } catch (err) {
      warnRemoteSession('pg prune', err)
      return 0
    }
  })()
  const tracked = run.finally(() => {
    if (pgPruneInFlight === tracked) pgPruneInFlight = null
  })
  pgPruneInFlight = tracked
  return tracked
}

function maybePrunePgSessions(pgPool, now) {
  if (!pgPool || typeof pgPool.query !== 'function') return
  if (pgPruneInFlight || now - lastPgPruneAt < SESSION_PG_PRUNE_INTERVAL_MS) return
  void pruneExpiredPanelSessionsAsync({ pgPool, now }).catch(() => {})
}

async function persistSessionRemote(backends, tokenHash, entry, now = Date.now()) {
  const [pgOk, redisOk] = await Promise.all([
    backends.hasPg ? upsertSessionPg(backends.pgPool, tokenHash, entry) : Promise.resolve(false),
    backends.hasRedis ? writeSessionToRedis(backends.stateClient, tokenHash, entry, now) : Promise.resolve(false),
  ])
  return { pgOk, redisOk }
}

async function revokeSessionRemote(backends, tokenHash, knownUser = null) {
  const pgRes = backends.hasPg
    ? await deleteSessionFromPg(backends.pgPool, tokenHash)
    : { ok: false, deleted: false, user: null }
  const user = knownUser || pgRes.user || null
  const redisRes = backends.hasRedis
    ? await deleteSessionFromRedis(backends.stateClient, tokenHash, user)
    : { ok: false, deleted: false, user }
  return Boolean(pgRes.deleted || redisRes.deleted)
}

async function revokeUserSessionsRemote(backends, username, exceptHash) {
  const pgRes = backends.hasPg
    ? await deleteUserSessionsFromPg(backends.pgPool, username, exceptHash)
    : { ok: false, hashes: [] }
  const redisRes = backends.hasRedis
    ? await revokeUserSessionsFromRedis(backends.stateClient, username, exceptHash, pgRes.hashes)
    : { ok: false, revoked: new Set() }
  const all = new Set(pgRes.hashes)
  for (const h of redisRes.revoked) all.add(h)
  return all
}

export function flushPanelSessions() {
  if (pendingRenewSave || pendingRenewTimer || asyncSaveInFlight) {
    saveSessions()
    lastRenewSaveAt = Date.now()
    return true
  }
  return false
}

/** Graceful shutdown helper: awaits queued remote session writes and flushes pending file renewals. */
export async function flushPanelSessionsAsync() {
  await awaitPendingSyncOps()
  if (pgPruneInFlight) {
    await pgPruneInFlight.catch(() => {})
  }
  return flushPanelSessions()
}

loadSessions()

function buildNewSession(username, ttlMs, extra, now) {
  const token = 'kin-panel-' + crypto.randomBytes(24).toString('hex')
  const hash = panelSessionKey(token)
  const role = extra.role || (_lookupRole && _lookupRole(username)) || 'admin'
  const userId = extractUserId(extra)
  const entry = {
    user: username,
    role,
    buyer: extra.buyer,
    exp: now + ttlMs,
    ...(userId != null ? { user_id: userId } : {}),
  }
  return { token, hash, entry }
}

export function createPanelSession(username, ttlMs = SESSION_TTL_MS, extra = {}) {
  const parsed = parseCreateArgs(ttlMs, extra)
  const now = Date.now()
  const { token, hash, entry } = buildNewSession(username, parsed.ttlMs, parsed.extra, now)
  negSessionCache.delete(hash)
  panelSessions.set(hash, entry)
  const backends = resolveSessionBackends()
  if (backends.useRemote) {
    trackPendingSyncOp(
      persistSessionRemote(backends, hash, entry, now).then(({ pgOk, redisOk }) => {
        if (!pgOk && !redisOk) saveSessions()
      }),
    )
    maybePrunePgSessions(backends.pgPool, now)
  } else {
    saveSessions()
  }
  return token
}

/**
 * Create a panel session in `redis-state` (`session:panel:<sha256>` + `panel:user_sess:<user>`)
 * with durable write-through to PG `panel_sessions`. Falls back to `panel-sessions.json` when
 * `VM2API_SESSION_STORE=file` or neither Redis nor PG is configured.
 */
export async function createPanelSessionAsync(username, ttlMs = SESSION_TTL_MS, extra = {}, opts) {
  const parsed = parseCreateArgs(ttlMs, extra, opts)
  const backends = resolveSessionBackends(parsed.opts)
  const now = Number.isFinite(parsed.opts?.now) ? parsed.opts.now : Date.now()
  const { token, hash, entry } = buildNewSession(username, parsed.ttlMs, parsed.extra, now)
  negSessionCache.delete(hash)
  if (!backends.useRemote) {
    panelSessions.set(hash, entry)
    saveSessions()
    return token
  }
  const { pgOk, redisOk } = await persistSessionRemote(backends, hash, entry, now)
  if (!pgOk && !redisOk) {
    panelSessions.set(hash, entry)
    saveSessions()
  }
  maybePrunePgSessions(backends.pgPool, now)
  return token
}

export function verifyPanelSession(token) {
  if (!token || !token.startsWith('kin-panel-')) return null
  const key = panelSessionKey(token)
  let s = panelSessions.get(key)
  if (!s) {
    // reload from disk only when the file stat signature changed (multi-process / restart),
    // with a 1s cooldown after fruitless reloads to prevent DoS via forged tokens.
    const f = sessionFile()
    if (f !== lastLoadedFile) {
      lastLoadedSig = null
      lastMissReloadAt = 0
    }
    const sig = statSessionFile(f)
    if (sig === 'missing') {
      lastLoadedFile = f
      lastLoadedSig = 'missing'
    } else if (sig != null && sig !== lastLoadedSig) {
      const now = Date.now()
      if (now - lastMissReloadAt >= SESSION_RELOAD_COOLDOWN_MS) {
        loadSessions({ force: true, statSig: sig })
        s = panelSessions.get(key)
        if (!s) lastMissReloadAt = now
      }
    }
  }
  if (!s) return null
  if (Date.now() > s.exp) {
    panelSessions.delete(key)
    saveSessions()
    return null
  }
  resolveSessionRole(s)
  const now = Date.now()
  const remaining = s.exp - now
  if (remaining > 0 && remaining < SESSION_TTL_MS / 2) {
    s.exp = now + SESSION_TTL_MS
    scheduleRenewSave(now)
  }
  return s
}

/**
 * Verify a panel session asynchronously:
 * - `file` mode (or no Redis/PG runtime): delegates to `verifyPanelSession()`.
 * - `redis` mode: `redis-state` (`session:panel:<sha256>`) -> PG `panel_sessions` (re-hydrating Redis)
 *   -> dual-read fallback to legacy `panel-sessions.json` (stat-guarded, lazily promoted once).
 * Never serves from a stale in-memory L1 copy so cross-instance revoke/kick is immediate.
 */
export async function verifyPanelSessionAsync(token, opts = {}) {
  if (!token || typeof token !== 'string' || !token.startsWith('kin-panel-')) return null
  if (pendingSyncOps.size > 0) await awaitPendingSyncOps()
  const backends = resolveSessionBackends(opts)
  if (!backends.useRemote) {
    return verifyPanelSession(token)
  }

  const now = Number.isFinite(opts.now) ? opts.now : Date.now()
  const hash = panelSessionKey(token)
  let source = null // 'redis' | 'pg' | 'legacy'
  let entry = null
  let redisCheckedOk = false
  let pgCheckedOk = false

  if (backends.hasRedis) {
    const r = await readSessionFromRedis(backends.stateClient, hash)
    redisCheckedOk = r.ok
    if (r.entry) {
      if (now > r.entry.exp) {
        await revokeSessionRemote(backends, hash, r.entry.user)
        return null
      }
      entry = r.entry
      source = 'redis'
    }
  }

  const currentFileSig = entry ? null : statSessionFile(sessionFile())
  if (!entry) {
    const neg = negSessionCache.get(hash)
    if (neg && now < neg.exp && neg.fileSig === currentFileSig) {
      return null
    }
    if (neg && now >= neg.exp) negSessionCache.delete(hash)
  }

  if (!entry && backends.hasPg) {
    const p = await readSessionFromPg(backends.pgPool, hash, now)
    pgCheckedOk = p.ok
    if (p.expired) {
      await revokeSessionRemote(backends, hash, p.user)
      return null
    }
    if (p.entry) {
      entry = p.entry
      source = 'pg'
    }
  }

  if (!entry) {
    const promoted = promotedLegacyHashes.get(hash)
    const authoritativeMiss =
      promoted && ((promoted.pg && pgCheckedOk) || (!backends.hasPg && promoted.redis && redisCheckedOk))
    if (!authoritativeMiss) {
      const legacy = lookupLegacyFileSession(hash, now)
      if (legacy.entry) {
        entry = legacy.entry
        source = 'legacy'
      } else if ((!backends.hasRedis || redisCheckedOk) && (!backends.hasPg || pgCheckedOk)) {
        boundMapInsert(negSessionCache, hash, { exp: now + SESSION_NEG_CACHE_TTL_MS, fileSig: legacy.fileSig })
      }
    } else if ((!backends.hasRedis || redisCheckedOk) && (!backends.hasPg || pgCheckedOk)) {
      boundMapInsert(negSessionCache, hash, { exp: now + SESSION_NEG_CACHE_TTL_MS, fileSig: currentFileSig })
    }
  }

  if (!entry) return null

  negSessionCache.delete(hash)
  resolveSessionRole(entry)

  const remaining = entry.exp - now
  const renewed = remaining > 0 && remaining < SESSION_TTL_MS / 2
  if (renewed) {
    entry.exp = now + SESSION_TTL_MS
  }

  if (source === 'legacy') {
    const { pgOk, redisOk } = await persistSessionRemote(backends, hash, entry, now)
    if (pgOk || redisOk) {
      boundMapInsert(promotedLegacyHashes, hash, { pg: pgOk, redis: redisOk })
    }
  } else if (source === 'pg') {
    if (renewed) {
      await persistSessionRemote(backends, hash, entry, now)
    } else if (backends.hasRedis) {
      await writeSessionToRedis(backends.stateClient, hash, entry, now)
    }
  } else if (renewed) {
    await persistSessionRemote(backends, hash, entry, now)
  }

  maybePrunePgSessions(backends.pgPool, now)
  return entry
}

export function revokePanelSession(token) {
  if (!token) return
  const hash = panelSessionKey(token)
  const existing = panelSessions.get(hash)
  panelSessions.delete(hash)
  legacyFileSessions.delete(hash)
  promotedLegacyHashes.delete(hash)
  negSessionCache.delete(hash)
  const backends = resolveSessionBackends()
  if (backends.useRemote) {
    removeLegacyFileSessions((key) => key === hash)
    trackPendingSyncOp(revokeSessionRemote(backends, hash, existing?.user || null))
  } else {
    saveSessions()
  }
}

/** Revoke a single panel session across `redis-state`, PG `panel_sessions`, and legacy file. */
export async function revokePanelSessionAsync(token, opts = {}) {
  if (!token) return false
  const hash = panelSessionKey(token)
  const existing = panelSessions.get(hash) || legacyFileSessions.get(hash)
  panelSessions.delete(hash)
  legacyFileSessions.delete(hash)
  promotedLegacyHashes.delete(hash)
  negSessionCache.delete(hash)
  const backends = resolveSessionBackends(opts)
  if (!backends.useRemote) {
    saveSessions()
    return Boolean(existing)
  }
  const removedLegacy = removeLegacyFileSessions((key) => key === hash)
  const removedRemote = await revokeSessionRemote(backends, hash, existing?.user || null)
  return Boolean(removedRemote || removedLegacy.length > 0 || existing)
}

export function revokePanelSessionsForUser(username, { exceptToken } = {}) {
  const name = String(username || '')
  if (!name) return 0
  const exceptKey = exceptToken ? panelSessionKey(exceptToken) : null
  const revoked = new Set()
  for (const [key, s] of panelSessions.entries()) {
    if (s.user !== name) continue
    if (exceptKey && key === exceptKey) continue
    panelSessions.delete(key)
    promotedLegacyHashes.delete(key)
    negSessionCache.delete(key)
    revoked.add(key)
  }
  const backends = resolveSessionBackends()
  if (backends.useRemote) {
    for (const h of removeLegacyFileSessions((key, s) => s.user === name && (!exceptKey || key !== exceptKey))) {
      revoked.add(h)
      promotedLegacyHashes.delete(h)
      negSessionCache.delete(h)
    }
    trackPendingSyncOp(revokeUserSessionsRemote(backends, name, exceptKey))
  } else if (revoked.size > 0) {
    saveSessions()
  }
  return revoked.size
}

/**
 * Revoke all panel sessions for `username` (optionally preserving `exceptToken`) across
 * `redis-state` (`panel:user_sess:<username>` + `session:panel:*`), PG `panel_sessions`,
 * and legacy `panel-sessions.json` (preventing dual-read resurrection).
 */
export async function revokeUserSessionsAsync(username, opts = {}) {
  const name = String(username || '')
  if (!name) return 0
  const exceptKey = opts.exceptToken ? panelSessionKey(opts.exceptToken) : null
  const backends = resolveSessionBackends(opts)
  const revoked = new Set()
  for (const [key, s] of panelSessions.entries()) {
    if (s.user !== name) continue
    if (exceptKey && key === exceptKey) continue
    panelSessions.delete(key)
    promotedLegacyHashes.delete(key)
    negSessionCache.delete(key)
    revoked.add(key)
  }
  if (!backends.useRemote) {
    if (revoked.size > 0) saveSessions()
    return revoked.size
  }
  const removedLegacy = removeLegacyFileSessions((key, s) => s.user === name && (!exceptKey || key !== exceptKey))
  for (const h of removedLegacy) {
    revoked.add(h)
    promotedLegacyHashes.delete(h)
    negSessionCache.delete(h)
  }
  const removedRemote = await revokeUserSessionsRemote(backends, name, exceptKey)
  for (const h of removedRemote) {
    revoked.add(h)
    legacyFileSessions.delete(h)
    promotedLegacyHashes.delete(h)
    negSessionCache.delete(h)
  }
  return revoked.size
}

export const revokePanelSessionsForUserAsync = revokeUserSessionsAsync

/**
 * Fail-closed validation of a verified panel session against the current panel user record.
 * Rejects deleted or disabled DB users (and stale sessions after username delete+recreate)
 * instead of allowing `panelUserId = null`. Permits `rec == null` only for a live configured
 * env-admin session that was not bound to a deleted DB user id.
 */
export function resolveActivePanelSessionSubject(session, rec, configuredAdmin = getPanelAdmin()) {
  if (!session || !session.user) return null
  const boundId = session.user_id ?? (session.buyer && typeof session.buyer === 'object' ? session.buyer.id : null)
  const hasBoundId = boundId != null && String(boundId) !== ''
  if (rec) {
    if (rec.enabled === false || rec.enabled === 0) return null
    if (hasBoundId && rec.id != null && String(boundId) !== String(rec.id)) return null
    return {
      user: session.user,
      role: rec.role || session.role || 'user',
      userId: rec.id ?? null,
      vmCreateQuota: rec.vm_create_quota ?? 0,
      isEnvAdmin: false,
    }
  }
  const isEnvAdmin = Boolean(
    configuredAdmin?.password &&
      configuredAdmin?.username &&
      session.user === configuredAdmin.username &&
      (!session.role || session.role === 'admin') &&
      !hasBoundId,
  )
  if (!isEnvAdmin) return null
  return {
    user: session.user,
    role: 'admin',
    userId: null,
    vmCreateQuota: 0,
    isEnvAdmin: true,
  }
}

/**
 * @returns {{ username: string, role: string, id?: string } | null}
 */
export function verifyPanelLogin(username, password) {
  // Reject repository-published credentials before either the DB or env authenticator can accept them.
  if (isInsecurePanelAdminPassword(password)) return null
  if (_authenticateUser) {
    const rec = _authenticateUser(username, password)
    if (rec) return { username: rec.username, role: rec.role || 'user', id: rec.id }
    // Existing DB user (including disabled) must not fall through to env password.
    if (_lookupRole && _lookupRole(username)) return null
  }
  const admin = getPanelAdmin()
  if (!admin.password || isInsecurePanelAdminPassword(admin.password)) return null
  if (!timingSafeEqualStr(String(username || ''), admin.username)) return null
  if (!timingSafeEqualStr(String(password || ''), admin.password)) return null
  return { username: admin.username, role: 'admin', id: null, source: 'env' }
}

function decodeCookieValue(raw) {
  try {
    return decodeURIComponent(raw)
  } catch {
    return raw
  }
}

function parseCookie(header) {
  const out = {}
  if (!header) return out
  for (const part of String(header).split(';')) {
    const i = part.indexOf('=')
    if (i < 0) continue
    const k = part.slice(0, i).trim()
    const v = part.slice(i + 1).trim()
    if (k) out[k] = decodeCookieValue(v)
  }
  return out
}

/** Extract panel session token: Bearer → x-panel-token → Cookie */
export function extractPanelToken(req) {
  const auth = req.headers.authorization || ''
  if (typeof auth === 'string' && auth.toLowerCase().startsWith('bearer ')) {
    const t = auth.slice(7).trim()
    if (t.startsWith('kin-panel-')) return t
  }
  if (req.headers['x-panel-token']) {
    const t = String(req.headers['x-panel-token']).trim()
    if (t) return t
  }
  const cookies = parseCookie(req.headers.cookie)
  if (cookies.kin_panel_token) return cookies.kin_panel_token
  if (cookies.kin_console_token) return cookies.kin_console_token
  return ''
}

/** Cookie Secure follows the request (or PUBLIC_SCHEME). Default HTTP, not HTTPS. */
export function panelCookieSecure(req, env = process.env) {
  const scheme = String(env.PUBLIC_SCHEME || '')
    .trim()
    .toLowerCase()
  if (scheme === 'https') return true
  if (scheme === 'http') return false
  const xf = String(req?.headers?.['x-forwarded-proto'] || '')
    .split(',')[0]
    .trim()
    .toLowerCase()
  if (xf === 'https') return true
  if (xf === 'http') return false
  if (req?.socket?.encrypted) return true
  return false
}

/** Build Set-Cookie for panel session (7d) */
export function panelSessionCookie(token, { secure = true, maxAgeSec = 7 * 24 * 3600 } = {}) {
  const parts = [
    `kin_panel_token=${encodeURIComponent(token)}`,
    'Path=/',
    `Max-Age=${maxAgeSec}`,
    'HttpOnly',
    'SameSite=Lax',
  ]
  if (secure) parts.push('Secure')
  return parts.join('; ')
}

export function clearPanelSessionCookie({ secure = true } = {}) {
  const parts = ['kin_panel_token=', 'Path=/', 'Max-Age=0', 'HttpOnly', 'SameSite=Lax']
  if (secure) parts.push('Secure')
  return parts.join('; ')
}
