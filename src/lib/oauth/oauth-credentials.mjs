/**
 * OAuth credential normalization + metadata persistence.
 *
 * The control plane owns refresh. Local-egress slots receive an access-only
 * credentials.json projection; the reusable grant stays in a host-only file.
 * Slot kernel/CLI read AT; vm.json / SQLite keep metadata only.
 *
 * persistOauthToVm writes presence flags + expiry/identity, then strips
 * access_token / refresh_token / session_key from the VM record.
 */

import fs from 'node:fs'
import path from 'node:path'
import { randomUUID } from 'node:crypto'
import { atomicWriteJson } from '../vm/vm-file.mjs'
import { applyClearUnschedulable, applyUnschedulable, migrateScheduleRecord } from '../pool/schedule-state.mjs'
import {
  credentialModeFromOauth,
  isApiKeyMode,
  isAnySetupTokenMode,
  isOfficialSetupTokenMode,
  isSetupTokenMode,
} from './credential-mode.mjs'
import { resolveAuthScheme } from './auth-scheme.mjs'
import { flattenOauthIdentity, normalizeSubscriptionType } from './oauth-identity.mjs'
import { getCacheRuntime } from '../cache/index.mjs'
import { validTimezone } from '../core/timezone.mjs'
import { isCodexVm } from '../vm/vm-kind.mjs'
import { isHexDeviceId } from '../identity/workstation-fingerprint.mjs'
import { ensureVmSlotMachineProfile, toPublicSlotMachineProfile } from '../identity/slot-machine-profile.mjs'
import { activeCragManifestForSlot, supportsSlotMachineProfileKernel } from '../vm/slot-engine.mjs'
import { isLocalEgressProxy } from '../vm/egress.mjs'
import {
  applyAutoStopPending,
  clearAutoStop,
  clearPendingAutoStop,
  deathLifecycleStatusOf,
  isTerminalAccountDeathReason,
  normalizeDeadSlotReapConfig,
  normalizeDeathReason,
  sanitizeAutoStop,
} from '../vm/dead-slot-reaper.mjs'

const HARD_DOWN_VM_STATUSES = new Set(['stopped', 'dead', 'error', 'disabled'])

const credentialRefreshTail = new Map()
const credentialRefreshInFlight = new Map()
const credentialRefreshNegativeCache = new Map()
const OAUTH_DISTRIBUTED_LOCK_TTL_MS = 30_000
const OAUTH_DISTRIBUTED_LOCK_WAIT_MS = 25_000
const OAUTH_DISTRIBUTED_LOCK_RETRY_MS = 50
const DEFAULT_REFRESH_NEGATIVE_CACHE_MS = 10_000
const REFRESH_NEGATIVE_CACHE_MAX_ENTRIES = 1024

const OAUTH_REFRESH_LOCK_BUSY_CODE = 'oauth_refresh_lock_busy'

function makeRefreshLockBusyError(key) {
  const err = new Error(`OAuth refresh lock busy for ${key}`)
  err.code = OAUTH_REFRESH_LOCK_BUSY_CODE
  err.retryable = true
  return err
}

function makeRefreshAbortError(signal) {
  const reason = signal?.reason
  if (reason instanceof Error) {
    if (!reason.name || reason.name === 'Error') reason.name = 'AbortError'
    if (!reason.code) reason.code = 'ABORT_ERR'
    return reason
  }
  const err = new Error(typeof reason === 'string' && reason ? reason : 'OAuth credential refresh aborted')
  err.name = 'AbortError'
  err.code = 'ABORT_ERR'
  return err
}

function raceWithAbortSignal(promise, signal) {
  if (!signal) return promise
  if (signal.aborted) {
    promise.catch(() => {})
    return Promise.reject(makeRefreshAbortError(signal))
  }
  return new Promise((resolve, reject) => {
    const onAbort = () => {
      reject(makeRefreshAbortError(signal))
    }
    signal.addEventListener('abort', onAbort, { once: true })
    promise.then(
      (value) => {
        signal.removeEventListener('abort', onAbort)
        resolve(value)
      },
      (err) => {
        signal.removeEventListener('abort', onAbort)
        reject(err)
      },
    )
  })
}

export function clearCredentialRefreshNegativeCache(key = null) {
  if (key == null) {
    credentialRefreshNegativeCache.clear()
    return
  }
  const suffix = `:${String(key)}`
  credentialRefreshNegativeCache.delete(String(key))
  for (const k of credentialRefreshNegativeCache.keys()) {
    if (k.endsWith(suffix)) credentialRefreshNegativeCache.delete(k)
  }
}

function pruneNegativeRefreshCache(now = Date.now()) {
  if (credentialRefreshNegativeCache.size < REFRESH_NEGATIVE_CACHE_MAX_ENTRIES) return
  for (const [k, entry] of credentialRefreshNegativeCache.entries()) {
    if (!entry || entry.expiresAt <= now) credentialRefreshNegativeCache.delete(k)
  }
  while (credentialRefreshNegativeCache.size >= REFRESH_NEGATIVE_CACHE_MAX_ENTRIES) {
    credentialRefreshNegativeCache.delete(credentialRefreshNegativeCache.keys().next().value)
  }
}

function runSerializedCredentialLock(localKey, key, fn, opts = {}) {
  const signal = opts?.signal || null
  if (signal?.aborted) {
    return Promise.reject(makeRefreshAbortError(signal))
  }
  const cacheRuntime = opts?.cacheClient ? null : getCacheRuntime()
  const cacheClient = opts?.cacheClient || cacheRuntime?.stateClient || cacheRuntime?.client || null
  const prev = credentialRefreshTail.get(localKey) || Promise.resolve()
  let release
  const gate = new Promise((resolve) => {
    release = resolve
  })
  const tail = prev.catch(() => {}).then(() => gate)
  credentialRefreshTail.set(localKey, tail)
  const useDistributed =
    opts?.distributed === true || (opts?.distributed !== false && String(key || '').startsWith('codex:'))
  const ttlMs = Math.max(1_000, Number(opts?.ttlMs) || OAUTH_DISTRIBUTED_LOCK_TTL_MS)
  const waitMs = Math.max(0, Number(opts?.waitMs ?? OAUTH_DISTRIBUTED_LOCK_WAIT_MS))
  const retryDelayMs = Math.max(10, Number(opts?.retryDelayMs) || OAUTH_DISTRIBUTED_LOCK_RETRY_MS)

  const execution = prev
    .catch(() => {})
    .then(async () => {
      if (signal?.aborted) {
        release()
        if (credentialRefreshTail.get(localKey) === tail) credentialRefreshTail.delete(localKey)
        throw makeRefreshAbortError(signal)
      }
      let distributedLock = null
      let renewTimer = null
      const lockName = `oauth_refresh:${key}`
      try {
        const lockRedisReady = Boolean(cacheClient?.hasLockRedis ?? cacheClient?.hasRedis)
        if (useDistributed && lockRedisReady && typeof cacheClient.acquireDistributedLock === 'function') {
          let res = null
          try {
            res = await cacheClient.acquireDistributedLock(lockName, { ttlMs, waitMs, retryDelayMs })
          } catch {
            res = null // Redis transport error -> fail-open to local execution
          }
          if (res?.acquired && res.token && res.backend === 'redis') {
            distributedLock = res
            if (ttlMs >= 2_000 && typeof cacheClient.renewDistributedLock === 'function') {
              renewTimer = setInterval(
                () => {
                  cacheClient.renewDistributedLock(lockName, distributedLock, ttlMs).catch(() => {})
                },
                Math.floor(ttlMs / 2),
              )
              renewTimer.unref?.()
            }
          } else if (res && res.acquired === false && res.backend === 'redis') {
            // Redis is healthy and confirmed a peer instance still holds the lock:
            // never execute fn() concurrently or we risk revoking single-use refresh tokens.
            throw makeRefreshLockBusyError(key)
          }
        }
        return await fn()
      } finally {
        if (renewTimer) clearInterval(renewTimer)
        if (distributedLock && typeof cacheClient?.releaseDistributedLock === 'function') {
          try {
            await cacheClient.releaseDistributedLock(lockName, distributedLock)
          } catch {}
        }
        release()
        if (credentialRefreshTail.get(localKey) === tail) credentialRefreshTail.delete(localKey)
      }
    })

  if (!signal) return execution
  execution.catch(() => {})
  return raceWithAbortSignal(execution, signal)
}

/**
 * Per-key refresh serialization (SSOT shared across Claude & Codex).
 * Always serializes locally first, then (for Codex keys or `opts.distributed === true`)
 * acquires a Redis distributed lock (`lock:oauth_refresh:<key>`) when Redis is ready so
 * multi-instance deployments never double-spend single-use OpenAI refresh tokens.
 * - Fail-open when Redis is unavailable or errors (`!hasRedis` / `backend === 'failopen'`).
 * - Fail-closed (`oauth_refresh_lock_busy`) when Redis is healthy and confirms a peer instance
 *   still owns the lock past `waitMs`, preventing concurrent single-use refresh token replay.
 * - When `opts.singleflight === true`, concurrent callers for the same key share the single
 *   in-flight refresh Promise (with bounded short failure negative caching) and each caller's
 *   `opts.signal` cancels only its own wait while the shared background refresh finishes cleanly.
 */
export function withCredentialRefreshLock(key, fn, opts = {}) {
  const localKey = opts?.cacheClient?.instanceId ? `${opts.cacheClient.instanceId}:${key}` : String(key)
  if (opts?.singleflight !== true) {
    return runSerializedCredentialLock(localKey, key, fn, opts)
  }

  const signal = opts?.signal || null
  if (signal?.aborted) {
    return Promise.reject(makeRefreshAbortError(signal))
  }

  const inFlight = credentialRefreshInFlight.get(localKey)
  if (inFlight) {
    return raceWithAbortSignal(inFlight, signal)
  }

  const negativeCacheMs = Math.max(0, Number(opts?.negativeCacheMs ?? DEFAULT_REFRESH_NEGATIVE_CACHE_MS) || 0)
  const bypassNegativeCache = opts?.bypassNegativeCache === true
  if (!bypassNegativeCache && negativeCacheMs > 0) {
    const cached = credentialRefreshNegativeCache.get(localKey)
    if (cached) {
      const stillFresh = cached.expiresAt > Date.now()
      const stampValid =
        stillFresh &&
        (typeof opts?.isNegativeCacheValid !== 'function' || opts.isNegativeCacheValid(cached.stamp) === true)
      if (stampValid) {
        if (cached.hasError) return Promise.reject(cached.error)
        return Promise.resolve(
          cached.result && typeof cached.result === 'object'
            ? { ...cached.result, negative_cached: true }
            : cached.result,
        )
      }
      credentialRefreshNegativeCache.delete(localKey)
    }
  }

  const shared = runSerializedCredentialLock(localKey, key, fn, {
    ...opts,
    signal: undefined,
    singleflight: false,
  }).then(
    (result) => {
      if (result && result.ok === false && negativeCacheMs > 0 && !bypassNegativeCache) {
        const now = Date.now()
        pruneNegativeRefreshCache(now)
        credentialRefreshNegativeCache.set(localKey, {
          hasError: false,
          result,
          expiresAt: now + negativeCacheMs,
          stamp: typeof opts?.negativeCacheStamp === 'function' ? opts.negativeCacheStamp() : null,
        })
      } else if (result?.ok) {
        credentialRefreshNegativeCache.delete(localKey)
      }
      return result
    },
    (err) => {
      if (negativeCacheMs > 0 && !bypassNegativeCache) {
        const now = Date.now()
        pruneNegativeRefreshCache(now)
        credentialRefreshNegativeCache.set(localKey, {
          hasError: true,
          error: err,
          expiresAt: now + negativeCacheMs,
          stamp: typeof opts?.negativeCacheStamp === 'function' ? opts.negativeCacheStamp() : null,
        })
      }
      throw err
    },
  )
  // Keep unhandled rejections suppressed if all waiting callers abort or fn() throws.
  credentialRefreshInFlight.set(localKey, shared)
  shared
    .finally(() => {
      if (credentialRefreshInFlight.get(localKey) === shared) {
        credentialRefreshInFlight.delete(localKey)
      }
    })
    .catch(() => {})

  return raceWithAbortSignal(shared, signal)
}

export const REFRESH_SKEW_MS = 5 * 60 * 1000

/**
 * Scheduled refresh lead. The official CLI inside the slot refreshes on its own
 * once a grant is within 5 minutes of expiry (same as REFRESH_SKEW_MS) and takes
 * a different lock than the host. Refreshing 15 minutes ahead (monitor ticks
 * every 5) means the CLI never sees an expiring grant, so only one party ever
 * spends a refresh token.
 */
export const PROACTIVE_REFRESH_SKEW_MS = 15 * 60 * 1000

const SENSITIVE_CREDENTIAL_KEYS = [
  'access_token',
  'refresh_token',
  'session_key',
  'accessToken',
  'refreshToken',
  'sessionKey',
  'id_token',
  'idToken',
  'api_key',
  'apiKey',
]

export function expiresAtToMs(expiresAt) {
  const n = Number(expiresAt) || 0
  if (!n) return 0
  return n < 10_000_000_000 ? n * 1000 : n
}

export function needsRefresh(expiresAt, now = Date.now(), skewMs = REFRESH_SKEW_MS) {
  const ms = expiresAtToMs(expiresAt)
  if (!ms) return true
  return ms - now <= skewMs
}

export function normalizeOauth(cred = {}) {
  const access = cred.access_token || cred.accessToken || ''
  const refresh = cred.refresh_token || cred.refreshToken || ''
  let exp = cred.expires_at || cred.expiresAt || 0
  if (exp && exp > 10_000_000_000) exp = Math.floor(exp / 1000)
  if (!exp && cred.expires_in) exp = Math.floor(Date.now() / 1000) + Number(cred.expires_in)
  const scopes = Array.isArray(cred.scopes) ? cred.scopes.filter(Boolean) : []
  const identity = flattenOauthIdentity(cred)
  return {
    access_token: access,
    refresh_token: refresh,
    expires_at: exp || null,
    email: identity.email,
    account_uuid: identity.account_uuid,
    org_uuid: identity.org_uuid,
    subscription_type: identity.subscription_type,
    rate_limit_tier: identity.rate_limit_tier,
    scope: cred.scope || (scopes.length ? scopes.join(' ') : null),
    source: cred.source || null,
    session_key: cred.session_key || cred.sessionKey || null,
    _token_version: cred._token_version || cred.token_version || cred.kinGeneration || cred.kin_generation || null,
  }
}

export function hasAccessPresence(claude = {}) {
  return !!(
    claude.has_access ||
    claude.has_api_key ||
    claude.access_token ||
    claude.accessToken ||
    claude.api_key ||
    claude.apiKey
  )
}

export function hasRefreshPresence(claude = {}) {
  return !!(claude.has_refresh || claude.refresh_token || claude.refreshToken)
}

export function hasCredentialPresence(claude = {}) {
  return hasAccessPresence(claude) || hasRefreshPresence(claude)
}

export function stripCredentialSecrets(claude = {}) {
  const out = { ...claude }
  for (const key of SENSITIVE_CREDENTIAL_KEYS) delete out[key]
  return out
}

/** Slot-readable access credential projection. Official CLI name is `.credentials.json`. */
export function slotWorkerCredentialPath(homeDir) {
  if (!homeDir) return null
  return path.join(homeDir, '.claude', 'credentials.json')
}

/** Host-only credential used to mediate refresh for a local-egress slot. */
export function panelWorkerCredentialPath(homeDir) {
  if (!homeDir) return null
  return path.join(path.dirname(path.resolve(homeDir)), 'panel-credentials.json')
}

function slotVmPathFromHomeDir(homeDir) {
  if (!homeDir) return null
  const resolvedHome = path.resolve(homeDir)
  if (path.basename(resolvedHome) !== 'cli-home') return null
  const slotDir = path.dirname(resolvedHome)
  const vmsDir = path.dirname(slotDir)
  if (path.basename(vmsDir) !== 'vms') return null
  return path.join(vmsDir, `${path.basename(slotDir)}.json`)
}

function credentialVmForHome(homeDir, options = {}) {
  if (options?.vm && typeof options.vm === 'object') return options.vm
  const vmPath = slotVmPathFromHomeDir(homeDir)
  if (!vmPath) return null
  try {
    return JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  } catch {
    return null
  }
}

function credentialDocumentHasRefresh(doc) {
  if (!doc || typeof doc !== 'object') return false
  if (Array.isArray(doc)) return doc.some(credentialDocumentHasRefresh)
  for (const [key, value] of Object.entries(doc)) {
    if ((key === 'refreshToken' || key === 'refresh_token') && String(value || '').trim()) return true
    if (credentialDocumentHasRefresh(value)) return true
  }
  return false
}

function projectCredentialDocument(doc) {
  const projected = JSON.parse(JSON.stringify(doc))
  const scrub = (target) => {
    if (!target || typeof target !== 'object') return
    if (Array.isArray(target)) {
      for (const item of target) scrub(item)
      return
    }
    for (const key of ['refreshToken', 'refresh_token', 'hasRefresh', 'has_refresh']) delete target[key]
    for (const value of Object.values(target)) scrub(value)
  }
  scrub(projected)
  return projected
}

const SLOT_CREDENTIAL_EMAIL_KEYS = ['email', 'emailAddress', 'email_address']

function deleteSlotCredentialEmailKeys(target) {
  if (!target || typeof target !== 'object' || Array.isArray(target)) return false
  let removed = false
  for (const key of SLOT_CREDENTIAL_EMAIL_KEYS) {
    if (Object.prototype.hasOwnProperty.call(target, key)) {
      delete target[key]
      removed = true
    }
  }
  return removed
}

/** Strip email attributes from an Anthropic slot credentials.json document so the VM never sees them. */
function stripSlotCredentialEmail(doc) {
  if (!doc || typeof doc !== 'object' || Array.isArray(doc)) return { changed: false, doc }
  let changed = deleteSlotCredentialEmailKeys(doc)
  if (deleteSlotCredentialEmailKeys(doc.claudeAiOauth)) changed = true
  if (deleteSlotCredentialEmailKeys(doc.anthropicApiKey)) changed = true
  return { changed, doc }
}

/** Strip email attributes from raw credentials.json bytes; clean or non-JSON input returns the original buffer. */
export function stripSlotCredentialEmailBytes(raw) {
  const buf = Buffer.isBuffer(raw) ? raw : Buffer.from(String(raw ?? ''), 'utf8')
  let parsed
  try {
    parsed = JSON.parse(buf.toString('utf8'))
  } catch {
    return { changed: false, data: buf }
  }
  const { changed, doc } = stripSlotCredentialEmail(parsed)
  if (!changed) return { changed: false, data: buf }
  return { changed: true, data: Buffer.from(`${JSON.stringify(doc, null, 2)}\n`, 'utf8') }
}

function lstatOrNull(target) {
  try {
    return fs.lstatSync(target)
  } catch (error) {
    if (error?.code === 'ENOENT' || error?.code === 'ENOTDIR') return null
    throw error
  }
}

function unsafeCredentialPathError(message) {
  const err = new Error(message)
  err.code = 'unsafe_credential_path'
  return err
}

/**
 * Reject host-side symlink traversal on container-writable slot paths
 * (`cli-home`, `.claude`, `credentials.json`, and its lock/attempt sidecars).
 * `.credentials.json` is intentionally excluded because it is the official
 * relative symlink alias pointing at `credentials.json`.
 */
export function assertSafeSlotCredentialPaths(homeDir) {
  if (!homeDir) return { ok: false, reason: 'home_missing' }
  const homeStat = lstatOrNull(homeDir)
  if (homeStat && (homeStat.isSymbolicLink() || !homeStat.isDirectory())) {
    throw unsafeCredentialPathError('slot cli-home must be a real directory')
  }
  const claudeDir = path.join(homeDir, '.claude')
  const claudeStat = lstatOrNull(claudeDir)
  if (claudeStat) {
    if (claudeStat.isSymbolicLink() || !claudeStat.isDirectory()) {
      throw unsafeCredentialPathError('slot .claude must be a real directory')
    }
    for (const name of ['credentials.json', 'credentials.json.lock', 'credentials.json.refresh-attempt']) {
      const entryStat = lstatOrNull(path.join(claudeDir, name))
      if (entryStat && (entryStat.isSymbolicLink() || !entryStat.isFile())) {
        throw unsafeCredentialPathError(`slot ${name} must be a regular file`)
      }
    }
  }
  return { ok: true, claudeDir, file: path.join(claudeDir, 'credentials.json') }
}

/** Reject symlink replacement of the host-only credential and its worker sidecars. */
export function assertSafePanelCredentialPaths(homeDir) {
  const slot = assertSafeSlotCredentialPaths(homeDir)
  const slotDir = path.dirname(path.resolve(homeDir))
  const slotStat = lstatOrNull(slotDir)
  if (slotStat && (slotStat.isSymbolicLink() || !slotStat.isDirectory())) {
    throw unsafeCredentialPathError('slot directory must be a real directory')
  }
  const file = panelWorkerCredentialPath(homeDir)
  for (const target of [file, `${file}.lock`, `${file}.refresh-attempt`]) {
    const st = lstatOrNull(target)
    if (st && (st.isSymbolicLink() || !st.isFile())) {
      throw unsafeCredentialPathError(`host ${path.basename(target)} must be a regular file`)
    }
  }
  return { ...slot, panelFile: file }
}

/** Credential path for panel-local OAuth commands; never falls back around an unsafe host file. */
export function panelOauthCredentialPath(homeDir) {
  if (!homeDir) return null
  const { file, panelFile } = assertSafePanelCredentialPaths(homeDir)
  return lstatOrNull(panelFile)?.isFile() ? panelFile : file
}

/** Remove legacy email fields from host authority and slot projection without rewriting clean files. */
export function stripWorkerCredentialEmail(homeDir, { uid, gid } = {}) {
  const slotFile = slotWorkerCredentialPath(homeDir)
  if (!slotFile) return { changed: false }
  let files
  try {
    const authority = panelOauthCredentialPath(homeDir)
    files = authority && authority !== slotFile ? [authority, slotFile] : [slotFile]
  } catch {
    return { changed: false }
  }
  const changed = []
  for (const file of files) {
    const st = lstatOrNull(file)
    if (!st?.isFile()) continue
    const cleaned = stripSlotCredentialEmailBytes(fs.readFileSync(file))
    if (!cleaned.changed) continue
    const prevMode = st.mode & 0o777
    try {
      fs.chmodSync(file, 0o600)
    } catch {}
    atomicWriteJson(file, cleaned.data.toString('utf8'), { mode: 0o600 })
    if (file === slotFile) {
      if (uid != null && gid != null) {
        try {
          fs.chownSync(file, uid, gid)
        } catch {}
      } else {
        chownSlotCredentialFile(homeDir, file)
      }
    }
    try {
      fs.chmodSync(file, file === slotFile ? prevMode || 0o444 : 0o600)
    } catch {}
    changed.push(file)
  }
  return changed.length ? { changed: true, path: changed.at(-1), paths: changed } : { changed: false }
}

function regularOauthGrant(file) {
  let st
  try {
    st = fs.lstatSync(file)
  } catch {
    return null
  }
  if (!st.isFile()) return null
  try {
    const doc = JSON.parse(fs.readFileSync(file, 'utf8'))
    const oauth = doc?.claudeAiOauth && typeof doc.claudeAiOauth === 'object' ? doc.claudeAiOauth : doc
    if (!oauth || typeof oauth !== 'object') return null
    return {
      refresh: String(oauth.refreshToken || oauth.refresh_token || '').trim(),
      expires: Number(oauth.expiresAt || oauth.expires_at || 0) || 0,
      account: String(oauth.accountUuid || oauth.account_uuid || '').trim(),
      mtimeMs: Number(st.mtimeMs) || 0,
    }
  } catch {
    return null
  }
}

/** A different refresh token in the official file wins only when it is the later grant. */
function officialGrantWins(official, worker) {
  if (!official?.refresh) return false
  if (!worker?.refresh) return true
  if (official.refresh === worker.refresh) return false
  // Another account's grant is a leftover login, never a rotation of this slot's grant.
  if (official.account && worker.account && official.account !== worker.account) return false
  if (official.expires !== worker.expires) {
    if (!worker.expires) return true
    if (!official.expires) return false
    return official.expires > worker.expires
  }
  return official.mtimeMs > worker.mtimeMs
}

/**
 * Official CLI reads ~/.claude/.credentials.json. One store: symlink
 * that name onto host-owned credentials.json so the two names cannot
 * hold two refresh tokens. A regular `.credentials.json` with a later
 * grant is copied onto the worker file first. Deleting it and refreshing
 * the older RT is what revokes the new grant.
 */
/**
 * `adoptOfficial: 'rotation'` adopts only over an existing worker grant: it keeps a
 * refresh the CLI made while the alias was a regular file, but a loose native
 * login never seeds an empty slot.
 */
export function ensureOfficialCredentialLink(homeDir, { uid, gid, create = false, adoptOfficial = true } = {}) {
  const claudeDir = path.join(homeDir || '', '.claude')
  const workerFile = path.join(claudeDir, 'credentials.json')
  const officialFile = path.join(claudeDir, '.credentials.json')
  if (!homeDir) return { wrote: false, error: 'home missing' }
  try {
    assertSafeSlotCredentialPaths(homeDir)
  } catch (error) {
    return { wrote: false, linked: false, error: error?.code || 'unsafe_credential_path' }
  }
  const workerGrant = regularOauthGrant(workerFile)
  const adopt =
    !!adoptOfficial &&
    (adoptOfficial !== 'rotation' || !!workerGrant?.refresh) &&
    officialGrantWins(regularOauthGrant(officialFile), workerGrant)
  if (!fs.existsSync(workerFile)) {
    if (!adopt && !create) return { wrote: false, error: 'worker credentials.json missing' }
    fs.mkdirSync(claudeDir, { recursive: true, mode: 0o700 })
    if (adopt) {
      const adopted = stripSlotCredentialEmailBytes(fs.readFileSync(officialFile))
      fs.writeFileSync(workerFile, adopted.data, { mode: 0o600 })
    } else fs.writeFileSync(workerFile, '{}\n', { mode: 0o600 })
    fs.chmodSync(workerFile, 0o600)
    if (uid != null && gid != null) {
      try {
        fs.chownSync(workerFile, uid, gid)
      } catch {}
    }
  } else if (adopt) {
    const adopted = stripSlotCredentialEmailBytes(fs.readFileSync(officialFile))
    try {
      fs.chmodSync(workerFile, 0o600)
    } catch {}
    fs.writeFileSync(workerFile, adopted.data, { mode: 0o600 })
    fs.chmodSync(workerFile, 0o600)
    if (uid != null && gid != null) {
      try {
        fs.chownSync(workerFile, uid, gid)
      } catch {}
    }
  } else {
    stripWorkerCredentialEmail(homeDir, { uid, gid })
  }
  fs.mkdirSync(claudeDir, { recursive: true })
  try {
    const st = fs.lstatSync(officialFile)
    if (st.isSymbolicLink()) {
      // An absolute host path can resolve here but dangle inside a container or KVM guest.
      if (fs.readlinkSync(officialFile) === 'credentials.json') {
        return { wrote: true, path: officialFile, linked: true, adopted: adopt }
      }
    }
  } catch (error) {
    if (error.code !== 'ENOENT') return { wrote: false, error: String(error.message || error).slice(0, 200) }
  }
  const tempLink = `${officialFile}.${randomUUID()}.tmp`
  try {
    fs.symlinkSync('credentials.json', tempLink)
    if (uid != null && gid != null) {
      try {
        fs.lchownSync(tempLink, uid, gid)
      } catch {}
    }
    fs.renameSync(tempLink, officialFile)
  } catch (e) {
    try {
      fs.unlinkSync(tempLink)
    } catch {}
    return { wrote: false, error: String(e.message || e).slice(0, 200) }
  }
  return { wrote: true, path: officialFile, linked: true, adopted: adopt }
}

/** Read the host authority when present, otherwise the legacy slot credential. */
export function readWorkerCredentialFile(homeDir) {
  try {
    const vm = credentialVmForHome(homeDir)
    if (isLocalEgressProxy(vm?.proxy)) isolateLocalEgressCredential(homeDir, vm)
    const file = panelOauthCredentialPath(homeDir)
    if (!file) return null
    if (!fs.existsSync(file)) return null
    const doc = JSON.parse(fs.readFileSync(file, 'utf8'))
    const api = doc?.anthropicApiKey && typeof doc.anthropicApiKey === 'object' ? doc.anthropicApiKey : null
    const apiKey = api?.apiKey || api?.api_key || ''
    if (apiKey || isApiKeyMode(doc?.type)) {
      return {
        type: 'apikey',
        mode: 'apikey',
        access_token: apiKey,
        api_key: apiKey,
        ...(api?.baseUrl || api?.base_url ? { base_url: api.baseUrl || api.base_url } : {}),
        refresh_token: '',
        expires_at: null,
        email: api?.email || null,
        account_uuid: api?.accountUuid || api?.account_uuid || null,
        org_uuid: api?.orgUuid || api?.org_uuid || null,
        scope: null,
        source: 'go-slot-worker',
        auth_scheme: resolveAuthScheme({
          mode: 'apikey',
          auth_scheme: doc.authScheme || doc.auth_scheme || api?.authScheme || api?.auth_scheme,
        }),
        _token_version: doc.kinGeneration || doc.kin_generation || null,
      }
    }
    const oauth = doc?.claudeAiOauth && typeof doc.claudeAiOauth === 'object' ? doc.claudeAiOauth : doc
    if (!oauth || typeof oauth !== 'object') return null
    const scope = Array.isArray(oauth.scopes) ? oauth.scopes.join(' ') : oauth.scope || null
    const mode = credentialModeFromOauth({
      type: doc.type || oauth.type,
      mode: doc.mode || oauth.mode,
      scope,
      scopes: oauth.scopes,
      access_token: oauth.accessToken || oauth.access_token,
      refresh_token: oauth.refreshToken || oauth.refresh_token,
      source: oauth.source,
      flavor: oauth.flavor,
    })

    return {
      type: mode,
      mode,
      access_token: oauth.accessToken || oauth.access_token || '',
      refresh_token: oauth.refreshToken || oauth.refresh_token || '',
      expires_at: oauth.expiresAt || oauth.expires_at || null,
      email: oauth.email || oauth.emailAddress || oauth.email_address || null,
      account_uuid: oauth.accountUuid || oauth.account_uuid || null,
      org_uuid: oauth.orgUuid || oauth.org_uuid || null,
      scope,
      subscription_type: oauth.subscriptionType || oauth.subscription_type || null,
      rate_limit_tier: oauth.rateLimitTier || oauth.rate_limit_tier || null,
      source: 'go-slot-worker',
      auth_scheme: resolveAuthScheme({
        mode,
        auth_scheme: doc.authScheme || doc.auth_scheme || oauth.authScheme || oauth.auth_scheme,
      }),
      _token_version: oauth.kinGeneration || oauth.kin_generation || null,
      ...(doc.machineProfile || doc.machine_profile
        ? { machine_profile: toPublicSlotMachineProfile(doc.machineProfile || doc.machine_profile) }
        : {}),
    }
  } catch {
    return null
  }
}
const SLOT_CLAUDE_FILES = ['credentials.json', 'credentials.json.lock', '.credentials.json']

function slotIndexFromText(value) {
  const s = String(value || '')
  const m = s.match(/^vm-(\d+)$/i) || s.match(/^0*(\d+)$/)
  return m ? Number(m[1]) : null
}

/** Container --user. Non-numeric ids share index 1, matching socksUidFor. */
export function slotRuntimeOwner(vm) {
  const n = slotIndexFromText(vm?.id) || slotIndexFromText(vm?.name) || 1
  const base = Number(process.env.KIN_VM_UID_BASE || 10000)
  const gid = Number(process.env.KIN_VM_GID || 987)
  return {
    uid: (Number.isFinite(base) ? base : 10000) + n,
    gid: Number.isFinite(gid) ? gid : 987,
  }
}

/** Root can hand the file to the slot user. Non-root keeps the control-plane group. */
export function runtimeFileOwner(vm) {
  const slot = slotRuntimeOwner(vm)
  if (typeof process.getuid === 'function' && process.getuid() === 0) return slot
  return { uid: vm?.id ? slot.uid : -1, gid: process.getgid() }
}

/** Best-effort. Non-root tests cannot chown; the write must still publish. */
export function chownSlotRuntimeFile(filePath, vm) {
  if (!filePath || !vm?.id) return false
  const { uid, gid } = runtimeFileOwner(vm)
  try {
    const st = fs.statSync(filePath)
    if (st.uid === uid && st.gid === gid) return false
    fs.chownSync(filePath, uid, gid)
    return true
  } catch {
    return false
  }
}

/**
 * Temp + rename drops the previous inode. chown the temp first so the
 * published file is already readable by the slot. Root uses the slot
 * uid:gid; non-root keeps the control-plane gid for --group-add.
 */
export function replaceSlotOwnedFile(filePath, body, vm) {
  const tempPath = `${filePath}.${process.pid}.${Date.now()}.tmp`
  const { uid, gid } = runtimeFileOwner(vm)
  try {
    fs.writeFileSync(tempPath, body, { mode: 0o600 })
    try {
      fs.chownSync(tempPath, uid, gid)
    } catch {}
    fs.renameSync(tempPath, filePath)
  } catch (error) {
    try {
      fs.rmSync(tempPath, { force: true })
    } catch {}
    throw error
  }
}

export function slotUidGidFromHomeDir(homeDir) {
  const id = String(homeDir || '')
    .replace(/\\/g, '/')
    .match(/\/([^/]+)\/cli-home\/?$/i)?.[1]
  if (!id) return null
  return slotRuntimeOwner({ id })
}

export function ensureSlotClaudeOwnership(homeDir, uid = null, gid = null) {
  if (!homeDir) return
  assertSafeSlotCredentialPaths(homeDir)
  let u = uid
  let g = gid
  if (u == null || g == null) {
    const parsed = slotUidGidFromHomeDir(homeDir)
    if (!parsed) return
    u = parsed.uid
    g = parsed.gid
  }
  const user = Number(u)
  const group = Number(g)
  if (!Number.isFinite(user) || !Number.isFinite(group)) return
  const claudeDir = path.join(homeDir, '.claude')
  fs.mkdirSync(claudeDir, { recursive: true, mode: 0o700 })
  for (const p of [homeDir, claudeDir, ...SLOT_CLAUDE_FILES.map((name) => path.join(claudeDir, name))]) {
    try {
      const st = lstatOrNull(p)
      if (!st) continue
      if (st.isSymbolicLink()) fs.lchownSync(p, user, group)
      else fs.chownSync(p, user, group)
    } catch {}
  }
}
function chownSlotCredentialFile(homeDir, file) {
  ensureSlotClaudeOwnership(homeDir)
  if (!file) return
  const parsed = slotUidGidFromHomeDir(homeDir)
  if (!parsed) return
  try {
    fs.chownSync(file, parsed.uid, parsed.gid)
  } catch {}
}

function panelCredentialExists(homeDir) {
  const { panelFile } = assertSafePanelCredentialPaths(homeDir)
  return lstatOrNull(panelFile)?.isFile() === true
}

function shouldUsePanelCredential(homeDir, options = {}) {
  if (panelCredentialExists(homeDir)) return true
  return isLocalEgressProxy(credentialVmForHome(homeDir, options)?.proxy)
}

function writeSlotCredentialDocument(homeDir, doc) {
  const file = slotWorkerCredentialPath(homeDir)
  fs.mkdirSync(path.dirname(file), { recursive: true, mode: 0o700 })
  ensureSlotClaudeOwnership(homeDir)
  try {
    if (fs.existsSync(file)) fs.chmodSync(file, 0o600)
  } catch {}
  atomicWriteJson(file, doc, { mode: 0o600 })
  chownSlotCredentialFile(homeDir, file)
  sealSlotCredentialFile(file)
  ensureOfficialCredentialLink(homeDir, { adoptOfficial: false })
  clearCredentialRefreshNegativeCache(String(homeDir))
  return file
}

function writeWorkerCredentialDocuments(homeDir, doc, options = {}) {
  assertSafePanelCredentialPaths(homeDir)
  const split = shouldUsePanelCredential(homeDir, options)
  if (split) {
    const panelFile = panelWorkerCredentialPath(homeDir)
    fs.mkdirSync(path.dirname(panelFile), { recursive: true, mode: 0o700 })
    atomicWriteJson(panelFile, doc, { mode: 0o600 })
    try {
      fs.chmodSync(panelFile, 0o600)
    } catch {}
  }
  return writeSlotCredentialDocument(homeDir, split ? projectCredentialDocument(doc) : doc)
}

/** Re-project a refreshed host credential without exposing its refresh token to the slot. */
export function projectPanelCredentialToSlot(homeDir) {
  const { panelFile } = assertSafePanelCredentialPaths(homeDir)
  const st = lstatOrNull(panelFile)
  if (!st?.isFile()) return { projected: false, reason: 'panel_credential_missing' }
  let doc
  try {
    doc = JSON.parse(fs.readFileSync(panelFile, 'utf8'))
  } catch {
    const error = new Error('host panel credential is unreadable')
    error.code = 'credential_invalid'
    throw error
  }
  stripSlotCredentialEmail(doc)
  stripWorkerCredentialEmail(homeDir)
  const file = writeSlotCredentialDocument(homeDir, projectCredentialDocument(doc))
  return { projected: true, path: file, panelPath: panelFile }
}

/**
 * One-time migration for an existing local-egress slot. The newest regular grant
 * becomes host-only, while both slot-readable credential names point at an
 * access-only projection.
 */
export function isolateLocalEgressCredential(homeDir, vm = null) {
  const targetVm = vm || credentialVmForHome(homeDir)
  if (!isLocalEgressProxy(targetVm?.proxy)) return { isolated: false, reason: 'not_local_egress' }
  const { file, panelFile } = assertSafePanelCredentialPaths(homeDir)
  if (lstatOrNull(panelFile)?.isFile()) {
    const projected = projectPanelCredentialToSlot(homeDir)
    return { isolated: true, migrated: false, ...projected }
  }

  const officialFile = path.join(path.dirname(file), '.credentials.json')
  const workerGrant = regularOauthGrant(file)
  const officialStat = lstatOrNull(officialFile)
  const officialGrant = officialStat?.isFile() ? regularOauthGrant(officialFile) : null
  const source = officialGrantWins(officialGrant, workerGrant) ? officialFile : workerGrant ? file : null
  if (!source) return { isolated: false, reason: 'credential_missing' }

  const cleaned = stripSlotCredentialEmailBytes(fs.readFileSync(source))
  let doc
  try {
    doc = JSON.parse(cleaned.data.toString('utf8'))
  } catch {
    const error = new Error('local-egress credential is unreadable')
    error.code = 'credential_invalid'
    throw error
  }
  if (!credentialDocumentHasRefresh(doc)) {
    ensureOfficialCredentialLink(homeDir, { adoptOfficial: false })
    return { isolated: false, reason: 'refresh_missing' }
  }
  atomicWriteJson(panelFile, doc, { mode: 0o600 })
  try {
    fs.chmodSync(panelFile, 0o600)
  } catch {}
  const projected = projectPanelCredentialToSlot(homeDir)
  return { isolated: true, migrated: true, ...projected }
}

function sealSlotCredentialFile(file) {
  if (!file) return
  // Slot processes must never rewrite panel credentials.json.
  try {
    fs.chmodSync(file, 0o444)
  } catch {}
}

/**
 * Restore panel SSOT invariants after an in-place panel refresh: strip any email,
 * project host-only refresh credentials to an access-only slot file, keep 0444
 * ownership, and relink `.credentials.json` without adopting slot writes.
 */
export function sealWorkerCredentialFile(homeDir) {
  const file = slotWorkerCredentialPath(homeDir)
  if (!file) return { sealed: false, reason: 'missing' }
  assertSafePanelCredentialPaths(homeDir)
  if (panelCredentialExists(homeDir)) {
    const projected = projectPanelCredentialToSlot(homeDir)
    return { sealed: projected.projected, path: projected.path, panelPath: projected.panelPath }
  }
  const st = lstatOrNull(file)
  if (!st || !st.isFile()) return { sealed: false, reason: 'missing' }
  stripWorkerCredentialEmail(homeDir)
  chownSlotCredentialFile(homeDir, file)
  sealSlotCredentialFile(file)
  ensureOfficialCredentialLink(homeDir, { ...slotUidGidFromHomeDir(homeDir), adoptOfficial: false })
  return { sealed: true, path: file }
}

function resolveCredentialPublicMachineProfile(homeDir, cred = {}, options = {}) {
  if (options?.includeMachineProfile === false) return null
  const explicit =
    options?.machineProfile ||
    options?.machine_profile ||
    options?.vm?.machine_profile ||
    options?.vm?.machineProfile ||
    cred?.machineProfile ||
    cred?.machine_profile
  if (explicit && typeof explicit === 'object') {
    return toPublicSlotMachineProfile(explicit)
  }
  const identity = flattenOauthIdentity(cred)
  const nextUuid = String(identity.account_uuid || cred?.account_uuid || cred?.accountUuid || '').trim()
  let slotVmDoc = null
  let slotManifest = null
  if (homeDir) {
    try {
      const slotDir = path.dirname(path.resolve(homeDir))
      const vmsDir = path.dirname(slotDir)
      if (path.basename(homeDir) === 'cli-home' && path.basename(vmsDir) === 'vms') {
        const projectRoot = path.dirname(vmsDir)
        const vmPath = path.join(vmsDir, `${path.basename(slotDir)}.json`)
        if (fs.existsSync(vmPath)) {
          slotVmDoc = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
          slotManifest = activeCragManifestForSlot(projectRoot, slotVmDoc, homeDir)
        }
      }
    } catch {}
  }
  const slotExplicitlyUnsupported =
    slotManifest != null &&
    !supportsSlotMachineProfileKernel({
      manifest: slotManifest,
      capabilities: options?.capabilities || slotVmDoc?.workerStatus?.capabilities || null,
      version: options?.cragVersion || null,
    })
  const file = slotWorkerCredentialPath(homeDir)
  if (file && !slotExplicitlyUnsupported) {
    try {
      const prevDoc = JSON.parse(fs.readFileSync(file, 'utf8'))
      const prevUuid = String(prevDoc?.claudeAiOauth?.accountUuid || prevDoc?.claudeAiOauth?.account_uuid || '').trim()
      const prevMp = prevDoc?.machineProfile || prevDoc?.machine_profile
      if (prevMp && typeof prevMp === 'object' && (!nextUuid || !prevUuid || prevUuid === nextUuid)) {
        return toPublicSlotMachineProfile(prevMp)
      }
    } catch {}
  }
  if (slotVmDoc?.machine_profile) {
    const vmUuid = String(slotVmDoc?.claude?.account_uuid || slotVmDoc?.account_uuid || '').trim()
    if (
      (!nextUuid || !vmUuid || vmUuid === nextUuid) &&
      supportsSlotMachineProfileKernel({
        manifest: slotManifest,
        capabilities: options?.capabilities || slotVmDoc?.workerStatus?.capabilities || null,
        version: options?.cragVersion || null,
      })
    ) {
      return toPublicSlotMachineProfile(slotVmDoc.machine_profile)
    }
  }
  return null
}

/**
 * Dual-write Claude CLI onboarding + 64-hex `userID` / `machineID` into both
 * `cli-home/.claude.json` and `cli-home/.claude/.claude.json` without exposing email.
 */
export function syncSlotClaudeProfileJson(
  homeDir,
  vm = null,
  { workDir = '/run/kin/work', containerHome = '/home/kincli', wipeAccountState = false } = {},
) {
  if (!homeDir) return { wrote: false }
  assertSafeSlotCredentialPaths(homeDir)
  const configDir = path.join(homeDir, '.claude')
  const privileged = typeof process.getuid === 'function' && process.getuid() === 0
  const owner = runtimeFileOwner(vm)
  const created = fs.mkdirSync(homeDir, { recursive: true, mode: 0o700 })
  const homeStat = lstatOrNull(homeDir)
  if (!homeStat || homeStat.isSymbolicLink() || !homeStat.isDirectory()) return { wrote: false }
  if (created && privileged) {
    try {
      fs.chownSync(homeDir, owner.uid, owner.gid)
    } catch {}
  }
  fs.mkdirSync(configDir, { recursive: true, mode: 0o700 })
  if (privileged) {
    try {
      fs.chownSync(configDir, owner.uid, owner.gid)
    } catch {}
  }
  const mp = vm?.machine_profile && typeof vm.machine_profile === 'object' ? vm.machine_profile : null
  const deviceId = isHexDeviceId(mp?.device_id)
    ? mp.device_id
    : isHexDeviceId(vm?.fingerprint?.device_id) && mp
      ? vm.fingerprint.device_id
      : ''
  const machineId = isHexDeviceId(mp?.machine_id) ? mp.machine_id : deviceId
  const accountUuid = String(vm?.claude?.account_uuid || vm?.account_uuid || '').trim()
  const orgUuid = String(vm?.claude?.org_uuid || vm?.org_uuid || '').trim()

  let wroteAny = false
  for (const file of [path.join(configDir, '.claude.json'), path.join(homeDir, '.claude.json')]) {
    let doc = {}
    let mode = 0o600
    let uid = privileged ? owner.uid : null
    let gid = privileged ? owner.gid : null
    let existed = false
    try {
      const st = lstatOrNull(file)
      if (st) {
        if (st.isSymbolicLink() || !st.isFile()) continue
        existed = true
        mode = st.mode & 0o777
        uid = st.uid
        gid = st.gid
        const parsed = JSON.parse(fs.readFileSync(file, 'utf8'))
        if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) continue
        doc = wipeAccountState ? {} : parsed
      }
    } catch {
      continue
    }

    let changed = !existed || wipeAccountState
    if (doc.hasCompletedOnboarding !== true) {
      doc.hasCompletedOnboarding = true
      changed = true
    }
    if (typeof doc.theme !== 'string' || !doc.theme) {
      doc.theme = 'dark'
      changed = true
    }
    if (deviceId && doc.userID !== deviceId) {
      doc.userID = deviceId
      changed = true
    }
    if (machineId && doc.machineID !== machineId) {
      doc.machineID = machineId
      changed = true
    }
    if (accountUuid) {
      const prevAcct = doc.oauthAccount && typeof doc.oauthAccount === 'object' ? doc.oauthAccount : {}
      const nextAcct = {
        accountUuid,
        ...(orgUuid ? { organizationUuid: orgUuid } : {}),
      }
      if (
        prevAcct.accountUuid !== nextAcct.accountUuid ||
        (nextAcct.organizationUuid || '') !== (prevAcct.organizationUuid || '') ||
        Object.hasOwn(prevAcct, 'emailAddress') ||
        Object.hasOwn(prevAcct, 'email')
      ) {
        doc.oauthAccount = nextAcct
        changed = true
      }
    } else if (wipeAccountState && Object.hasOwn(doc, 'oauthAccount')) {
      delete doc.oauthAccount
      changed = true
    }
    if (deleteSlotCredentialEmailKeys(doc)) changed = true

    if (!doc.projects || typeof doc.projects !== 'object' || Array.isArray(doc.projects)) {
      doc.projects = {}
      changed = true
    }
    for (const folder of [workDir, containerHome].filter(Boolean)) {
      const current = doc.projects[folder]
      const project = current && typeof current === 'object' && !Array.isArray(current) ? current : {}
      if (project.hasTrustDialogAccepted === true) continue
      project.hasTrustDialogAccepted = true
      doc.projects[folder] = project
      changed = true
    }
    if (!changed) continue
    const tmp = `${file}.${process.pid}.${Date.now()}.tmp`
    fs.writeFileSync(tmp, `${JSON.stringify(doc)}\n`, { mode })
    if (uid != null) {
      try {
        fs.chownSync(tmp, uid, gid)
      } catch {}
    }
    fs.renameSync(tmp, file)
    wroteAny = true
  }
  return { wrote: wroteAny, userID: deviceId || null, machineID: machineId || null }
}

/**
 * Wipe per-account session, continuation, and telemetry caches inside `vms/<id>`
 * on account swap, credential clear, or full slot reset.
 */
export function wipeSlotSessionAndTelemetryState(slotDir) {
  if (!slotDir) return { removed: [] }
  const slotStat = lstatOrNull(slotDir)
  if (!slotStat || slotStat.isSymbolicLink() || !slotStat.isDirectory()) return { removed: [] }
  const targets = [
    ['run', 'work', '.crag-sessions'],
    ['cli-home', '.claude', 'crag-v3-continuations'],
    ['run', 'telemetry-upload.log'],
    ['cli-home', '.claude', 'telemetry'],
  ]
  const removed = []
  for (const segments of targets) {
    let current = slotDir
    let safe = true
    for (let i = 0; i < segments.length - 1; i++) {
      current = path.join(current, segments[i])
      const st = lstatOrNull(current)
      if (!st) {
        safe = false
        break
      }
      if (st.isSymbolicLink() || !st.isDirectory()) {
        safe = false
        break
      }
    }
    if (!safe) continue
    const leaf = path.join(current, segments[segments.length - 1])
    const leafStat = lstatOrNull(leaf)
    if (!leafStat) continue
    try {
      fs.rmSync(leaf, { recursive: true, force: true })
      removed.push(segments.join('/'))
    } catch {}
  }
  return { removed }
}

/** Write the panel authority and its slot-readable projection. */

export function writeWorkerCredentialFile(homeDir, cred, options = {}) {
  const file = slotWorkerCredentialPath(homeDir)
  if (!file) return null
  assertSafePanelCredentialPaths(homeDir)
  const mode = credentialModeFromOauth(cred)
  const authScheme = resolveAuthScheme({ mode, auth_scheme: cred.auth_scheme || cred.authScheme })
  const publicProfile = resolveCredentialPublicMachineProfile(homeDir, cred, options)
  if (mode === 'apikey') {
    const apiKey = String(cred.api_key || cred.apiKey || cred.access_token || cred.accessToken || '').trim()
    if (!apiKey) return null
    return writeWorkerCredentialDocuments(
      homeDir,
      {
        type: 'apikey',
        authScheme,
        anthropicApiKey: {
          apiKey,
          baseUrl: cred.base_url || cred.baseUrl || 'https://api.anthropic.com',
        },
        ...(publicProfile ? { machineProfile: publicProfile } : {}),
      },
      options,
    )
  }
  const n = normalizeOauth(cred)
  if (!n.access_token && !n.refresh_token) return null
  let scopes = Array.isArray(cred.scopes)
    ? cred.scopes.filter(Boolean)
    : String(n.scope || cred.scope || '')
        .split(/\s+/)
        .filter(Boolean)
  if (isOfficialSetupTokenMode(mode)) {
    scopes = ['user:inference']
  } else if (isSetupTokenMode(mode)) {
    scopes = scopes.map((s) => (s === 'inference' ? 'user:inference' : s))
    if (!scopes.includes('user:inference')) scopes = ['user:inference']
  }
  const expiresAtMs = expiresAtToMs(n.expires_at) || null
  let previousType = null
  if (options.inheritSubscriptionType !== false) {
    try {
      const prev = JSON.parse(fs.readFileSync(panelOauthCredentialPath(homeDir), 'utf8'))
      const prevUuid = String(prev?.claudeAiOauth?.accountUuid || prev?.claudeAiOauth?.account_uuid || '')
        .trim()
        .toLowerCase()
      const nextUuid = String(n.account_uuid || '')
        .trim()
        .toLowerCase()
      const prevOrg = String(prev?.claudeAiOauth?.orgUuid || prev?.claudeAiOauth?.org_uuid || '')
        .trim()
        .toLowerCase()
      const nextOrg = String(n.org_uuid || '')
        .trim()
        .toLowerCase()
      const sameUuid = !prevUuid || !nextUuid || prevUuid === nextUuid
      const sameOrg = !prevOrg || !nextOrg || prevOrg === nextOrg
      if (sameUuid && sameOrg) {
        previousType = normalizeSubscriptionType(prev?.claudeAiOauth?.subscriptionType)
      }
    } catch {}
  }
  const subscriptionType =
    normalizeSubscriptionType(cred.subscription_type || cred.subscriptionType) ||
    normalizeSubscriptionType(cred.account_tier) ||
    previousType
  const oauth = {
    accessToken: n.access_token || '',
  }
  if (n.refresh_token && !isOfficialSetupTokenMode(mode)) oauth.refreshToken = n.refresh_token
  if (expiresAtMs) oauth.expiresAt = expiresAtMs
  // Email stays on the control plane (vm.json / DB); never expose it inside the VM.
  if (n.account_uuid) oauth.accountUuid = n.account_uuid
  if (n.org_uuid) oauth.orgUuid = n.org_uuid
  if (scopes.length) oauth.scopes = scopes
  if (isAnySetupTokenMode(mode)) oauth.type = mode

  if (subscriptionType) oauth.subscriptionType = subscriptionType
  if (n.rate_limit_tier) oauth.rateLimitTier = n.rate_limit_tier
  const generation = Number(n._token_version || cred.kinGeneration || cred.kin_generation) || Date.now()
  oauth.kinGeneration = generation
  const doc = {
    type: mode,
    authScheme,
    kinGeneration: generation,
    claudeAiOauth: oauth,
    ...(publicProfile ? { machineProfile: publicProfile } : {}),
  }
  stripSlotCredentialEmail(doc)
  return writeWorkerCredentialDocuments(homeDir, doc, options)
}

/**
 * Old slot files predate subscriptionType. Fill from the identified plan,
 * otherwise pro. Only authoritative profile/usage can downgrade an old Max.
 */
export function ensureSlotSubscriptionType(homeDir, accountTier = null, { source = null } = {}) {
  const file = panelOauthCredentialPath(homeDir)
  if (!file || !fs.existsSync(file)) return { wrote: false, reason: 'missing' }
  let doc
  try {
    doc = JSON.parse(fs.readFileSync(file, 'utf8'))
  } catch {
    return { wrote: false, reason: 'unreadable' }
  }
  const oauth = doc?.claudeAiOauth
  if (!oauth || typeof oauth !== 'object') return { wrote: false, reason: 'no_oauth' }
  const present = normalizeSubscriptionType(oauth.subscriptionType)
  const identified = normalizeSubscriptionType(accountTier)
  // Startup summaries used to lose the identified tier and write pro. A pro
  // hint may itself be a default; only an explicit source can downgrade a plan.
  const authoritative = source === 'profile' || source === 'usage'
  if (
    present &&
    !(present === 'pro' && identified === 'max') &&
    !(authoritative && identified && present !== identified)
  ) {
    if (file === slotWorkerCredentialPath(homeDir)) chownSlotCredentialFile(homeDir, file)
    return { wrote: false, reason: 'present' }
  }

  const tier = identified || 'pro'
  oauth.subscriptionType = tier
  stripSlotCredentialEmail(doc)
  try {
    fs.chmodSync(file, 0o600)
  } catch {}
  atomicWriteJson(file, doc, { mode: 0o600 })
  if (file === slotWorkerCredentialPath(homeDir)) chownSlotCredentialFile(homeDir, file)
  else projectPanelCredentialToSlot(homeDir)
  return { wrote: true, subscriptionType: tier }
}

export function persistSlotAuthScheme(projectRoot, vmId, rawScheme) {
  const vmPath = path.join(projectRoot, 'vms', `${vmId}.json`)
  if (!vmPath || !fs.existsSync(vmPath)) return null
  const vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  vm.id = vm.id || vmId
  const scheme = resolveAuthScheme({
    mode: credentialModeFromOauth({ type: vm.claude?.mode, mode: vm.claude?.mode }),
    auth_scheme: rawScheme,
  })
  vm.claude = vm.claude || {}
  vm.claude.auth_scheme = scheme
  vm.updated_at = new Date().toISOString()
  atomicWriteJson(vmPath, vm, { mode: 0o600 })
  const homeDir = path.join(projectRoot, 'vms', vmId, 'cli-home')
  const cred = readWorkerCredentialFile(homeDir)
  if (cred) {
    try {
      writeWorkerCredentialFile(homeDir, { ...cred, auth_scheme: scheme })
    } catch {}
  }
  return vm
}

/** Metadata only — never tokens. Identity/scheduler must use this location. */
export function readSlotCredentialIdentity(homeDir) {
  const cred = readWorkerCredentialFile(homeDir)
  if (!cred) return null
  return {
    account_uuid: cred.account_uuid || null,
    org_uuid: cred.org_uuid || null,
    email: cred.email || null,
    has_access: !!cred.access_token,
    has_refresh: !!cred.refresh_token,
    expires_at: cred.expires_at || null,
    generation: cred._token_version || null,
    source: 'slot-credentials.json',
  }
}

/**
 * After the Go worker rotates tokens, mirror metadata (not secrets) into vm.json.
 */
export function mirrorWorkerCredentialsToVm(vmPath, homeDir, opts = {}) {
  const cred = readWorkerCredentialFile(homeDir)
  if (!cred?.access_token && !cred?.refresh_token) return null
  return persistOauthToVm(vmPath, cred, opts)
}

/**
 * An operator credential import clears 不可调度. A background refresh or
 * worker mirror only lifts a bare no-ticket park: any other verdict
 * waits for an operator action, so a misread grant death cannot silently
 * come back.
 */
export function restoreScheduleAfterLiveCredential(vm, { operatorImport = false } = {}) {
  if (!vm || !hasCredentialPresence(vm.claude)) return vm
  migrateScheduleRecord(vm)
  if (!vm.unschedulable) return vm
  applyClearUnschedulable(vm, { by: operatorImport ? 'credential_import' : 'credential_present' })
  if (vm.unschedulable) return vm
  const status = String(vm.status || '').toLowerCase()
  if (status === 'stopped' || status === 'paused' || status === 'disabled') vm.status = 'running'
  return vm
}

export function persistOauthToVm(
  vmPath,
  cred,
  {
    acceptLiveGrant = false,
    operatorImport = false,
    forceReseed = false,
    lifecycleTracker = null,
    actor = null,
    machineProfileOptions = null,
  } = {},
) {
  if (!vmPath || !fs.existsSync(vmPath)) return null
  const vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  const prev = vm.claude || {}
  const prevRevoked = /oauth_revoked|token has been revoked|token_revoked|invalidated oauth token/i.test(
    String(prev.refresh_error || prev.temp_unschedulable_reason || vm.schedule_disabled_reason || ''),
  )
  const prevExp = expiresAtToMs(prev.expires_at)
  const n = normalizeOauth(cred)
  const nextExp = expiresAtToMs(n.expires_at)
  const rotated =
    !!(nextExp && prevExp && nextExp > prevExp + 2000) ||
    !!(n._token_version && prev._token_version && Number(n._token_version) > Number(prev._token_version))
  const mode = credentialModeFromOauth({ ...cred, mode: cred?.mode || cred?.type || prev.mode })
  vm.claude = stripCredentialSecrets({ ...prev })
  if (
    operatorImport ||
    (n.account_uuid && prev.account_uuid && n.account_uuid !== prev.account_uuid) ||
    (n.org_uuid && prev.org_uuid && n.org_uuid !== prev.org_uuid)
  ) {
    delete vm.claude.subscription_type
    delete vm.claude.rate_limit_tier
    delete vm.claude.subscription_profile
  }
  if (n.subscription_type) vm.claude.subscription_type = n.subscription_type
  if (n.rate_limit_tier) vm.claude.rate_limit_tier = n.rate_limit_tier
  if (n.access_token || cred.has_access || cred.has_api_key || cred.api_key) vm.claude.has_access = true
  if (n.refresh_token || cred.has_refresh) vm.claude.has_refresh = true
  if (n.expires_at) vm.claude.expires_at = n.expires_at
  if (n.email) vm.claude.email = n.email
  if (n.account_uuid) vm.claude.account_uuid = n.account_uuid
  if (n.org_uuid) vm.claude.org_uuid = n.org_uuid
  if (isOfficialSetupTokenMode(mode)) {
    vm.claude.scope = 'user:inference'
  } else if (n.scope) {
    vm.claude.scope = isSetupTokenMode(mode) && n.scope === 'inference' ? 'user:inference' : n.scope
  } else if (isSetupTokenMode(mode)) {
    vm.claude.scope = 'user:inference'
  }
  if (n.source) vm.claude.source = n.source
  vm.claude.mode = mode
  if (operatorImport) vm.claude.oauth_registration = cred.oauth_registration === 'console' ? 'console' : 'oauth'
  if (mode !== 'apikey' && vm.claude.account_tier !== 'max') {
    vm.claude.account_tier = 'pro'
    vm.claude.account_tier_source = vm.claude.account_tier_source || 'default'
  }
  vm.claude.auth_scheme = resolveAuthScheme({
    mode,
    auth_scheme: cred.auth_scheme || cred.authScheme || prev.auth_scheme,
  })
  if (mode === 'apikey') {
    vm.claude.has_api_key = true
    vm.claude.has_refresh = false
    delete vm.claude.expires_at
    delete vm.claude.scope
  } else if (isOfficialSetupTokenMode(mode) || (isSetupTokenMode(mode) && !n.refresh_token)) {
    delete vm.claude.has_api_key
    vm.claude.has_refresh = false
  } else {
    delete vm.claude.has_api_key
  }
  if (!isCodexVm(vm) && (vm.claude.account_uuid || vm.claude.email || vm.machine_profile)) {
    const { profile } = ensureVmSlotMachineProfile(
      vm,
      {
        accountUuid: vm.claude.account_uuid || null,
        email: vm.claude.email || null,
        orgUuid: vm.claude.org_uuid || null,
        timezoneHint: validTimezone(vm.proxy?.geo?.timezone) || validTimezone(vm.timezone) || undefined,
      },
      {
        ...(machineProfileOptions && typeof machineProfileOptions === 'object' ? machineProfileOptions : {}),
        forceReseed,
      },
    )
    if (!vm.timezone && profile?.timezone) vm.timezone = profile.timezone
    if (!vm.locale && profile?.locale) vm.locale = profile.locale
  }
  if (prevRevoked && !rotated && !acceptLiveGrant) {
    vm.claude.refresh_error = prev.refresh_error || 'oauth_revoked'
    vm.updated_at = new Date().toISOString()
    atomicWriteJson(vmPath, vm, { mode: 0o600 })
    return vm
  }
  vm.claude.refresh_error = null
  vm.claude.refreshed_at = new Date().toISOString()
  vm.claude._token_version = n._token_version || Date.now()
  const prevAutoStop = sanitizeAutoStop(vm.auto_stop)
  clearClaudeAuthCooldown(vm)
  restoreScheduleAfterLiveCredential(vm, { operatorImport })
  if (operatorImport) clearAutoStop(vm)
  else clearPendingAutoStop(vm)
  vm.updated_at = new Date().toISOString()
  atomicWriteJson(vmPath, vm, { mode: 0o600 })
  if (prevAutoStop?.state === 'pending' && vm.auto_stop?.state !== 'pending') {
    const tracker = lifecycleTracker || activeLifecycleTracker
    const slotId = vm.id || path.basename(vmPath, '.json')
    const provider = isCodexVm(vm) || vm?.platform === 'openai' || vm?.family === 'openai' ? 'openai' : 'anthropic'
    const cancelReason = operatorImport ? 'credential_import' : 'refresh_recovered'
    try {
      tracker?.recordEvent?.({
        slotId,
        provider,
        slotCode: vm.slot_code || null,
        email: vm.claude?.email || vm.email || null,
        ownerUserId: vm.owner_user_id || null,
        eventType: 'auto_close_cancelled',
        reason: cancelReason,
        detail: prevAutoStop.reason,
        actor: actor || (operatorImport ? 'operator' : 'system'),
        meta: {
          death_reason: prevAutoStop.reason,
          detected_at: prevAutoStop.detected_at,
          previous_due_at: prevAutoStop.due_at,
        },
        idempotencyKey: `auto_close_cancelled:${slotId}:${prevAutoStop.detected_at}:${cancelReason}`,
      })
    } catch {}
  }
  return vm
}

export function isQuotaParkReason(reason) {
  return /^quota_\d+[mhd]|account_quota_exhausted|^rate_limited$/i.test(String(reason || ''))
}

function parseTempParkUntilMs(raw) {
  if (raw == null || raw === '') return 0
  const n = Number(raw)
  if (Number.isFinite(n) && n > 0) return Math.floor(n)
  if (typeof raw === 'string') {
    const parsed = Date.parse(raw)
    if (Number.isFinite(parsed) && parsed > 0) return Math.floor(parsed)
  }
  return 0
}

/**
 * SSOT reader for temporary unschedulable / cooldown park fields on a VM record or summary.
 * Prefers an active future deadline over an expired/stale mirror so legacy skewed records
 * never mask a live park.
 */
export function readVmTempPark(vm, { now = Date.now() } = {}) {
  if (!vm || typeof vm !== 'object') return { until: null, reason: null, active: false }
  const claudeUntil = parseTempParkUntilMs(vm.claude?.temp_unschedulable_until)
  const topUntil = parseTempParkUntilMs(vm.temp_unschedulable_until)
  const claudeReason = String(vm.claude?.temp_unschedulable_reason || '').trim() || null
  const topReason = String(vm.temp_unschedulable_reason || '').trim() || null

  let until = 0
  let reason = null
  if (claudeUntil > now && topUntil > now) {
    if (claudeUntil >= topUntil) {
      until = claudeUntil
      reason = claudeReason || topReason
    } else {
      until = topUntil
      reason = topReason || claudeReason
    }
  } else if (claudeUntil > now) {
    until = claudeUntil
    reason = claudeReason || topReason
  } else if (topUntil > now) {
    until = topUntil
    reason = topReason || claudeReason
  } else {
    until = claudeUntil || topUntil
    reason = claudeReason || topReason
  }
  return {
    until: until > 0 ? until : null,
    reason,
    active: until > now,
  }
}

/**
 * SSOT writer for temporary unschedulable / cooldown park fields.
 * Always keeps `vm.claude.temp_unschedulable_*` and top-level `vm.temp_unschedulable_*`
 * identical, and deletes both `until` fields whenever `until <= now`.
 */
export function setVmTempPark(vm, { until = null, reason = null, now = Date.now() } = {}) {
  if (!vm || typeof vm !== 'object') return vm
  vm.claude = { ...(vm.claude || {}) }
  const untilMs = parseTempParkUntilMs(until)
  if (untilMs > now) {
    vm.claude.temp_unschedulable_until = untilMs
    vm.temp_unschedulable_until = untilMs
  } else {
    delete vm.claude.temp_unschedulable_until
    delete vm.temp_unschedulable_until
  }
  const why = reason != null ? String(reason).trim() : ''
  if (why) {
    vm.claude.temp_unschedulable_reason = why
    vm.temp_unschedulable_reason = why
  } else {
    delete vm.claude.temp_unschedulable_reason
    delete vm.temp_unschedulable_reason
  }
  return vm
}

/** SSOT clearer for temporary unschedulable / cooldown park fields across both mirrors. */
export function clearVmTempPark(vm, { clearGeneration = false } = {}) {
  if (!vm || typeof vm !== 'object') return vm
  if (vm.claude && typeof vm.claude === 'object') {
    vm.claude = { ...vm.claude }
    delete vm.claude.temp_unschedulable_until
    delete vm.claude.temp_unschedulable_reason
    if (clearGeneration) delete vm.claude.oauth_401_generation
  }
  delete vm.temp_unschedulable_until
  delete vm.temp_unschedulable_reason
  return vm
}

function findPreservedQuotaPark(vm, { now = Date.now() } = {}) {
  if (!vm || typeof vm !== 'object') return null
  const topUntil = parseTempParkUntilMs(vm.temp_unschedulable_until)
  const claudeUntil = parseTempParkUntilMs(vm.claude?.temp_unschedulable_until)
  const topReason = String(vm.temp_unschedulable_reason || '').trim() || null
  const claudeReason = String(vm.claude?.temp_unschedulable_reason || '').trim() || null

  const topIsQuota = isQuotaParkReason(topReason) && (topUntil > now || topUntil === 0)
  const claudeIsQuota = isQuotaParkReason(claudeReason) && (claudeUntil > now || claudeUntil === 0)
  if (topIsQuota && claudeIsQuota) {
    return topUntil >= claudeUntil
      ? { until: topUntil || null, reason: topReason }
      : { until: claudeUntil || null, reason: claudeReason }
  }
  if (topIsQuota) return { until: topUntil || null, reason: topReason }
  if (claudeIsQuota) return { until: claudeUntil || null, reason: claudeReason }
  return null
}

function clearClaudeAuthCooldown(vm, { now = Date.now() } = {}) {
  if (!vm || typeof vm !== 'object') return vm
  const preservedQuota = findPreservedQuotaPark(vm, { now })
  if (preservedQuota) {
    setVmTempPark(vm, { until: preservedQuota.until, reason: preservedQuota.reason, now })
    if (vm.claude && typeof vm.claude === 'object') {
      vm.claude = { ...vm.claude }
      delete vm.claude.oauth_401_generation
    }
    return vm
  }
  return clearVmTempPark(vm, { clearGeneration: true })
}

/** Quota / 429 / account cooldown: same temp_unschedulable_* store as auth park. */
export function markVmRestriction(vmPath, { until, reason } = {}) {
  if (!vmPath || !fs.existsSync(vmPath)) return null
  const vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  setVmTempPark(vm, { until, reason: reason || 'restricted' })
  vm.updated_at = new Date().toISOString()
  atomicWriteJson(vmPath, vm, { mode: 0o600 })
  return vm
}

/** Drop quota/429 restriction only. Auth parks stay. */
export function clearVmQuotaRestriction(vmPath) {
  if (!vmPath || !fs.existsSync(vmPath)) return null
  const vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  const park = readVmTempPark(vm)
  if (!isQuotaParkReason(park.reason)) return vm
  clearVmTempPark(vm)
  vm.updated_at = new Date().toISOString()
  atomicWriteJson(vmPath, vm, { mode: 0o600 })
  return vm
}

function isRecoverableCooldownReason(reason) {
  const text = String(reason || '')
  if (!text) return true
  if (
    /oauth_revoked|oauth_invalid_grant|invalid_grant|token has been revoked|token_revoked|invalidated oauth token|credential_refresh_failed/i.test(
      text,
    )
  ) {
    return false
  }
  return true
}

/** Operator recovery: drop quota, RPM, and provider cooldown. Dead grants stay parked. */
export function clearRecoverableVmCooldown(vmPath) {
  if (!vmPath || !fs.existsSync(vmPath)) return null
  const vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  const park = readVmTempPark(vm)
  if (!isRecoverableCooldownReason(park.reason)) return vm
  clearVmTempPark(vm)
  if (vm.codex?.extra?.codex_limited_until) {
    vm.codex = { ...vm.codex, extra: { ...vm.codex.extra } }
    delete vm.codex.extra.codex_limited_until
  }
  vm.updated_at = new Date().toISOString()
  atomicWriteJson(vmPath, vm, { mode: 0o600 })
  return vm
}

/** First messages 401: park the slot without burning the grant. */
export function markVmAuthCooldown(
  vmPath,
  { until, reason = 'authentication_failed_after_refresh', generation = null } = {},
) {
  if (!vmPath || !fs.existsSync(vmPath)) return null
  const vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  vm.claude = stripCredentialSecrets({ ...(vm.claude || {}) })
  setVmTempPark(vm, { until, reason: reason || 'authentication_failed_after_refresh' })
  if (generation != null && generation !== '') vm.claude.oauth_401_generation = generation
  vm.updated_at = new Date().toISOString()
  atomicWriteJson(vmPath, vm, { mode: 0o600 })
  return vm
}

/** Ensure / import / later success: drop the 401 park so the next 401 is first-hit again. */
export function clearVmAuthCooldown(vmPath) {
  if (!vmPath || !fs.existsSync(vmPath)) return null
  const vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  const park = readVmTempPark(vm)
  const hasSkewedAuthPark =
    (vm.claude?.temp_unschedulable_reason && !isQuotaParkReason(vm.claude.temp_unschedulable_reason)) ||
    (vm.temp_unschedulable_reason && !isQuotaParkReason(vm.temp_unschedulable_reason)) ||
    Boolean(vm.claude?.oauth_401_generation)
  if (isQuotaParkReason(park.reason) && !hasSkewedAuthPark) return vm
  const had =
    park.until ||
    park.reason ||
    vm.claude?.temp_unschedulable_until ||
    vm.claude?.temp_unschedulable_reason ||
    vm.temp_unschedulable_until ||
    vm.temp_unschedulable_reason ||
    vm.claude?.oauth_401_generation
  if (!had) return vm
  if (vm.claude && typeof vm.claude === 'object') vm.claude = stripCredentialSecrets({ ...vm.claude })
  clearClaudeAuthCooldown(vm)
  vm.updated_at = new Date().toISOString()
  atomicWriteJson(vmPath, vm, { mode: 0o600 })
  return vm
}

// The control plane lost track of the worker or slot projection failed after rotation.
const WORKER_TRANSPORT_CODES =
  /^(worker_output_invalid|worker_exec_failed|worker_timeout|worker_output_limit|credential_pull_failed|credential_sync_failed)$/i

/** Lost answers are retryable only when the worker's attempt journal guards the refresh token. */
const unguardedTransportFailure = (result) =>
  result?.attempt_guard === false &&
  WORKER_TRANSPORT_CODES.test(String(result?.error?.code || result?.error_code || ''))

export function classifyCredentialRefresh(result) {
  if (result?.ok) return result.refreshed ? 'refreshed' : 'already_fresh'
  const code = String(result?.error?.code || result?.error_code || '')
  // The worker sent this token once without a usable answer; only re-authorization resolves it.
  if (code === 'refresh_outcome_unknown') return 'failed'
  if (unguardedTransportFailure(result)) return 'failed'
  const message = String(result?.error?.message || result?.message || result?.error || '')
  const status = Number(result?.status) || 0
  const blob = `${code} ${message}`.toLowerCase()
  if (
    /invalid_grant|invalid_refresh_token|refresh_token_missing|refresh token not found|token has been revoked|token_revoked|invalidated oauth token|oauth_revoked|oauth_no_refresh/.test(
      blob,
    )
  ) {
    return 'fatal'
  }
  if (
    status === 429 ||
    status >= 500 ||
    WORKER_TRANSPORT_CODES.test(code) ||
    /timeout|transport|network|temporar|worker_unavailable|worker_timeout|worker_socket/.test(blob)
  ) {
    return 'retryable'
  }
  return 'failed'
}

export function refreshErrorCodeOf(result) {
  // A worker without the attempt journal cannot be retried safely after a lost answer.
  if (unguardedTransportFailure(result)) return 'worker_upgrade_required'
  const code = String(result?.error?.code || result?.error_code || '').trim()
  const message = String(result?.error?.message || result?.message || '')
  const blob = `${code} ${message}`
  if (/invalid_grant/i.test(blob)) return 'invalid_grant'
  if (/invalid_refresh_token/i.test(blob)) return 'invalid_refresh_token'
  if (/refresh_token_missing|refresh token not found/i.test(blob)) return 'refresh_token_missing'
  // Normalize OpenAI's revocation wording ("token_revoked" / "invalidated oauth token")
  // onto the shared oauth_revoked code so every downstream reader keeps working.
  if (/token has been revoked|token_revoked|invalidated oauth token|oauth_revoked/i.test(blob)) return 'oauth_revoked'
  return code || 'credential_refresh_failed'
}

/**
 * A slot was parked as `worker_upgrade_required` because its node's worker could not guard refresh retries.
 * Once that worker is replaced, drop exactly that code so the normal guarded refresh can run again.
 */
export function clearUpgradeRequired(vmPath) {
  if (!vmPath || !fs.existsSync(vmPath)) return false
  const vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  if (vm?.claude?.refresh_error !== 'worker_upgrade_required') return false
  vm.claude = stripCredentialSecrets({ ...vm.claude })
  vm.claude.refresh_error = null
  vm.updated_at = new Date().toISOString()
  atomicWriteJson(vmPath, vm, { mode: 0o600 })
  return true
}

let activeLifecycleTracker = null
let activeDeadSlotReapConfigGetter = null

export function setOauthLifecycleTracker(tracker, opts = null) {
  activeLifecycleTracker = tracker || null
  if (opts && typeof opts === 'object' && Object.hasOwn(opts, 'getDeadSlotReapConfig')) {
    activeDeadSlotReapConfigGetter = opts.getDeadSlotReapConfig || null
  }
}

export function setOauthDeadSlotReapConfigGetter(getter) {
  activeDeadSlotReapConfigGetter = typeof getter === 'function' ? getter : null
}

/** Persist a fatal/failed refresh onto vm.json. Dead tickets leave the pool even if 调度 was manually on. */
export function markVmRefreshError(
  vmPath,
  result,
  { lifecycleTracker = null, deadSlotReapConfig = null, actor = 'system' } = {},
) {
  if (!vmPath || !fs.existsSync(vmPath)) return null
  const vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  vm.claude = stripCredentialSecrets({ ...(vm.claude || {}) })
  vm.claude.refresh_error = refreshErrorCodeOf(result)
  const isFatal = classifyCredentialRefresh(result) === 'fatal'
  const provider = isCodexVm(vm) || vm?.platform === 'openai' || vm?.family === 'openai' ? 'openai' : 'anthropic'
  const detailMsg =
    String(result?.error?.message || result?.message || result?.error || vm.claude.refresh_error || '')
      .trim()
      .slice(0, 300) || null
  let normalizedReason = null
  let newlyArmed = false
  let armedStop = null
  if (isFatal) {
    migrateScheduleRecord(vm)
    const code = vm.claude.refresh_error
    const rawReason = code === 'oauth_revoked' ? 'oauth_revoked' : 'oauth_invalid_grant'
    normalizedReason = normalizeDeathReason(provider, rawReason) || rawReason
    applyUnschedulable(vm, rawReason, { refresh_error: code, ...(detailMsg ? { message: detailMsg } : {}) })
    if (String(vm.status || '').toLowerCase() === 'running') vm.status = 'paused'
    const reapCfg = normalizeDeadSlotReapConfig(deadSlotReapConfig ?? activeDeadSlotReapConfigGetter?.() ?? {})
    const isHardDown = HARD_DOWN_VM_STATUSES.has(String(vm.status || '').toLowerCase())
    if (reapCfg.enabled && !isHardDown && isTerminalAccountDeathReason(provider, normalizedReason)) {
      const existingStop = sanitizeAutoStop(vm.auto_stop)
      const nextStop = applyAutoStopPending(existingStop, {
        reason: normalizedReason,
        detail: detailMsg,
        delaySec: reapCfg.delay_sec,
        unschedulableAt: vm.unschedulable?.at || null,
      })
      const unchanged =
        nextStop.state !== 'pending' ||
        (existingStop?.state === 'pending' &&
          existingStop.detected_at === nextStop.detected_at &&
          existingStop.due_at === nextStop.due_at)
      if (!unchanged) {
        vm.auto_stop = nextStop
        newlyArmed = true
        armedStop = nextStop
      }
    }
  }

  vm.updated_at = new Date().toISOString()
  atomicWriteJson(vmPath, vm, { mode: 0o600 })
  if (isFatal) {
    const tracker = lifecycleTracker || activeLifecycleTracker
    const slotId = vm.id || path.basename(vmPath, '.json')
    if (tracker && slotId) {
      const endStatus = deathLifecycleStatusOf(provider, normalizedReason) || 'revoked'
      try {
        tracker.onCredentialEnded?.({
          slotId,
          provider,
          status: endStatus,
          reason: normalizedReason || vm.claude.refresh_error || 'oauth_revoked',
          endDetail: detailMsg,
          actor: actor || 'system',
        })
      } catch {}
      if (newlyArmed && armedStop) {
        try {
          tracker.recordEvent?.({
            slotId,
            provider,
            slotCode: vm.slot_code || null,
            email: vm.claude?.email || vm.email || null,
            ownerUserId: vm.owner_user_id || null,
            eventType: 'auto_close_scheduled',
            reason: normalizedReason,
            detail: detailMsg,
            actor: actor || 'system',
            meta: {
              detected_at: armedStop.detected_at,
              due_at: armedStop.due_at,
              delay_sec: armedStop.delay_sec,
            },
            idempotencyKey: `auto_close_scheduled:${slotId}:${armedStop.detected_at}:${normalizedReason}`,
          })
        } catch {}
      }
    }
  }
  return vm
}
