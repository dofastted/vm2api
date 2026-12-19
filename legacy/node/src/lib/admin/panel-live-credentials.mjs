/**
 * Live credential view for the panel.
 * Go worker is the refresh owner; vm.json / SQLite runtime can lag for hours
 * on idle slots. Dashboard/list/detail read the slot file + /internal/health
 * and never send tokens to the console.
 */
import { expiresAtToMs, mirrorWorkerCredentialsToVm, readSlotCredentialIdentity } from '../oauth/oauth-credentials.mjs'
import { rustKernelHealth } from '../transport/rust-kernel-client.mjs'
import { vmJsonPath } from '../vm/execution-context.mjs'
import { slotExec } from '../vm/slot-runtime.mjs'
import { CREDENTIAL_REFRESH_FAIL } from '../pool/availability.mjs'

export const LIVE_CREDENTIAL_SKEW_MS = 5 * 60 * 1000
// Longer than the panel's 5 s poll, so consecutive list builds share one probe round.
export const LIVE_CREDENTIAL_CACHE_MS = 6000
const MIRROR_NEWER_MS = 2000
const MAX_PER_VM_CACHE_ENTRIES = 2048

/** Per-VM live credential cache keyed by `${projectRoot}\0${vmId}` so single-VM or tenant queries never poison admin caches. */
const perVmCache = new Map() // key -> { at: number, live: object | null }
const perVmInflight = new Map() // key -> { invalidated: boolean, promise: Promise<object | null> }
let perVmCacheEpoch = 0

function vmCacheKey(projectRoot, vmId) {
  return `${String(projectRoot || '')}\0${String(vmId)}`
}

function storePerVmCache(key, live, at = Date.now()) {
  if (perVmCache.has(key)) {
    perVmCache.delete(key)
  } else if (perVmCache.size >= MAX_PER_VM_CACHE_ENTRIES) {
    const oldest = perVmCache.keys().next().value
    if (oldest !== undefined) perVmCache.delete(oldest)
  }
  perVmCache.set(key, { at, live })
}

export function invalidateLiveCredentialCache(vmId = null, projectRoot = null) {
  if (vmId == null) {
    perVmCacheEpoch += 1
    perVmCache.clear()
    for (const token of perVmInflight.values()) token.invalidated = true
    perVmInflight.clear()
    return
  }
  if (projectRoot != null) {
    const key = vmCacheKey(projectRoot, vmId)
    perVmCache.delete(key)
    const token = perVmInflight.get(key)
    if (token) {
      token.invalidated = true
      perVmInflight.delete(key)
    }
    return
  }
  const suffix = `\0${String(vmId)}`
  for (const key of [...perVmCache.keys()]) {
    if (key.endsWith(suffix)) perVmCache.delete(key)
  }
  for (const key of [...perVmInflight.keys()]) {
    if (key.endsWith(suffix)) {
      const token = perVmInflight.get(key)
      if (token) token.invalidated = true
      perVmInflight.delete(key)
    }
  }
}

function mapPool(items, concurrency, fn) {
  const out = new Array(items.length)
  let cursor = 0
  const n = Math.max(1, Math.min(Number(concurrency) || 1, items.length || 1))
  async function worker() {
    while (cursor < items.length) {
      const index = cursor++
      out[index] = await fn(items[index], index)
    }
  }
  return Promise.all(Array.from({ length: Math.min(n, items.length || 1) }, () => worker())).then(() => out)
}

function healthUsable(health) {
  return !!(
    health &&
    !health.transportError &&
    health.code !== 'worker_unavailable' &&
    (health.credential || health.ok === true)
  )
}

export function publicLiveCredential(health = null, fileIdentity = null, now = Date.now()) {
  const cred = healthUsable(health) ? health.credential || {} : {}
  const fileMs = expiresAtToMs(fileIdentity?.expires_at)
  const healthMs = expiresAtToMs(cred.expires_at)
  const expMs = Math.max(fileMs, healthMs)
  const hasAccess = !!(cred.has_access || fileIdentity?.has_access)
  const hasRefresh = !!(cred.has_refresh || fileIdentity?.has_refresh)
  const ttlSeconds = expMs
    ? Math.round((expMs - now) / 1000)
    : Number.isFinite(Number(cred.ttl_seconds))
      ? Number(cred.ttl_seconds)
      : null
  const needsRefresh = expMs ? expMs - now <= LIVE_CREDENTIAL_SKEW_MS : !!cred.needs_refresh
  let state = 'missing'
  if (hasRefresh && !hasAccess) state = 'refreshable'
  else if (expMs && expMs <= now) state = hasRefresh ? 'expired_refreshable' : 'expired'
  else if (needsRefresh && hasAccess) state = 'refresh_window'
  else if (hasAccess) state = 'fresh'
  const liveHealth = healthUsable(health)
  let lastError = liveHealth
    ? health.last_error || (typeof health.error === 'string' ? health.error : health.error?.message) || null
    : null
  let lastErrorClass = liveHealth ? health.last_error_class || null : null
  // A successful rotation leaves the previous invalid_grant on /internal/health
  // until the next Ensure. Fresh TTL must not keep painting 无效凭证.
  if (state === 'fresh' && CREDENTIAL_REFRESH_FAIL.test(String(lastError || ''))) {
    lastError = null
    lastErrorClass = null
  }
  return {
    has_access: hasAccess,
    has_refresh: hasRefresh,
    needs_refresh: needsRefresh,
    credential_state: state,
    expires_at: expMs || null,
    ttl_seconds: ttlSeconds,
    generation: cred.generation || fileIdentity?.generation || null,
    last_error_class: lastErrorClass,
    last_error: lastError,
    source: liveHealth && healthMs >= fileMs ? 'worker-health' : fileIdentity ? 'slot-credentials' : null,
    observed_at: now,
  }
}

function shouldMirror(vm, live) {
  const vmMs = expiresAtToMs(vm?.expires_at || vm?.claude?.expires_at)
  const liveMs = expiresAtToMs(live?.expires_at)
  return !!(liveMs && liveMs > (vmMs || 0) + MIRROR_NEWER_MS && (live.has_access || live.has_refresh))
}

async function probeSingleVmCredential(projectRoot, vm, { timeoutMs, mirror }) {
  const exec = slotExec(projectRoot, vm)
  if (!exec) return null
  const file = readSlotCredentialIdentity(exec.homeDir)
  let health = null
  // A stopped slot has no kernel UDS to probe, but keeps the local credential file fallback so
  // the panel continues to show its latest credential expiry.
  if (String(vm?.status || '').toLowerCase() === 'stopped') {
    health = { ok: false, code: 'worker_unavailable', error: 'slot stopped' }
  } else {
    try {
      health = await rustKernelHealth(exec, { timeoutMs })
    } catch (error) {
      health = { ok: false, code: 'worker_unavailable', error: String(error.message || error) }
    }
  }
  const live = publicLiveCredential(health, file)
  if (!live.has_access && !live.has_refresh && !live.expires_at) return null
  if (mirror && shouldMirror(vm, live) && exec.homeDir) {
    try {
      mirrorWorkerCredentialsToVm(vmJsonPath(projectRoot, vm.id), exec.homeDir)
    } catch {}
  }
  return live
}

export async function collectLivePanelCredentials(
  projectRoot,
  vms = [],
  { concurrency = 32, timeoutMs = 1200, cacheMs = LIVE_CREDENTIAL_CACHE_MS, mirror = true } = {},
) {
  const now = Date.now()
  const list = Array.isArray(vms) ? vms.filter((vm) => vm?.id) : []
  const map = new Map()
  const stale = []

  for (const vm of list) {
    const key = vmCacheKey(projectRoot, vm.id)
    if (cacheMs > 0) {
      const hit = perVmCache.get(key)
      if (hit && now - hit.at < cacheMs) {
        if (hit.live) map.set(vm.id, hit.live)
        continue
      }
    }
    stale.push({ vm, key })
  }

  await mapPool(stale, concurrency, async ({ vm, key }) => {
    if (cacheMs > 0) {
      const existing = perVmInflight.get(key)
      if (existing) {
        const live = await existing.promise
        if (live) map.set(vm.id, live)
        return
      }
    } else {
      const prev = perVmInflight.get(key)
      if (prev) prev.invalidated = true
    }
    const startEpoch = perVmCacheEpoch
    const token = { invalidated: false, promise: null }
    const run = probeSingleVmCredential(projectRoot, vm, { timeoutMs, mirror }).then((live) => {
      if (!token.invalidated && startEpoch === perVmCacheEpoch) {
        storePerVmCache(key, live, Date.now())
      }
      return live
    })
    token.promise = run
    perVmInflight.set(key, token)
    try {
      const live = await run
      if (live) map.set(vm.id, live)
    } finally {
      if (perVmInflight.get(key) === token) perVmInflight.delete(key)
    }
  })

  return map
}
