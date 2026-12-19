/**
 * Dashboard & Statistics Response Cache (L1 + L2 Redis + SWR + SnapshotCache + Leader Lock).
 *
 * Modeled on sub2api's `dashboard_cache.go`, `snapshot_cache.go`, and `leader_lock_cache.go`:
 * - SWR (`getOrSetSWR`) absorbs repeated dashboard/statistics refreshes without thundering herds.
 * - O(1) namespace invalidation covers `overview`, `stats`, `panel`, `filter-options`,
 *   `active-sessions`, and `metrics`.
 * - Built-in in-process `snapshotCache` (singleflight + SHA-256 ETag) caches high-cardinality
 *   multi-filter queries without polluting Redis memory.
 * - Distributed leader lock (`SET NX PX` + Lua owner-checked release) coordinates single-instance
 *   background aggregation, degrading seamlessly to local single-node acquisition without Redis.
 */
import crypto from 'node:crypto'
import { computeEtag, createSnapshotCache, matchesEtag, stableStringify } from './cache-client.mjs'

const PREFIX = 'dash:'
const LOCK_PREFIX = 'leader:lock:'

const NAMESPACE_ALIASES = {
  overview: ['overview', 'usage-overview'],
  stats: ['stats', 'statistics', 'statistics-leaderboard', 'stats-filtered'],
  panel: ['panel', 'panel-vms', 'panel-totals', 'ops-window'],
  'billing-stats': ['billing-stats'],
  'panel-totals': ['panel-totals'],
  'ops-window': ['ops-window'],
  'stats-filtered': ['stats-filtered'],
  'logs-summary': ['logs-summary'],
  'filter-options': ['filter-options'],
  'active-sessions': ['active-sessions'],
  metrics: ['metrics'],
}

function stableHash(params) {
  const raw = typeof params === 'string' ? params : stableStringify(params ?? {})
  return crypto.createHash('sha1').update(raw).digest('hex').slice(0, 16)
}

function stableKey(namespace, params) {
  return `${PREFIX}${namespace}:${stableHash(params)}`
}

function expandNamespacePrefixes(ns) {
  const clean = String(ns || '').trim()
  if (!clean) return []
  const targets = NAMESPACE_ALIASES[clean] || [clean]
  return targets.map((name) => `${PREFIX}${name}:`)
}

function expandSnapshotPrefixes(ns) {
  const clean = String(ns || '').trim()
  if (!clean) return []
  const targets = NAMESPACE_ALIASES[clean] || [clean]
  return targets.map((name) => `${name}:`)
}

export class DashboardCache {
  constructor(
    cacheClient,
    { stateClient = null, ttlMs = 15_000, snapshotMaxEntries = 512, snapshotTtlMs = 30_000 } = {},
  ) {
    this.cache = cacheClient
    this.stateCache = stateClient || cacheClient
    this.ttlMs = Math.max(1_000, Number(ttlMs) || 15_000)
    this.snapshotCache = createSnapshotCache({
      maxEntries: snapshotMaxEntries,
      defaultTtlMs: snapshotTtlMs,
    })
    /** Single-node fallback leader locks: name -> { token, expiresAt } */
    this._localLocks = new Map()
    /** Namespace -> time of the last `markNamespaceStale`. */
    this._staleSince = new Map()
  }

  /**
   * Soft change (e.g. a passive quota window moved): every entry of `ns` written before now is
   * served once as stale and refreshed in the background. Unlike `invalidateNamespace` it neither
   * drops the entries nor orphans loads in flight, so a feed firing many times a minute no longer
   * turns every poll into a synchronous rebuild. Local to this instance.
   */
  markNamespaceStale(ns, now = Date.now()) {
    const clean = String(ns || '').trim()
    if (clean) this._staleSince.set(clean, now)
  }

  /** Backward-compatible read-through with singleflight and ±10% jitter. */
  async getOrLoad(namespace, params, loader, { ttlMs = this.ttlMs, bypass = false } = {}) {
    if (bypass || !this.cache?.enabled) return loader()
    const key = stableKey(namespace, params)
    return this.cache.getOrLoad(key, loader, {
      ttlMs,
      jitter: true,
      prefixes: [PREFIX, `${PREFIX}${namespace}:`],
    })
  }

  /**
   * Stale-While-Revalidate read-through for dashboard/panel endpoints.
   * Serves stale value immediately within hard `ttlMs` and triggers 1 background refresh.
   */
  async getOrSetSWR(
    ns,
    keyOrParams,
    loader,
    { freshTtlMs = null, ttlMs = this.ttlMs, jitter = true, bypass = false, withMeta = false, now } = {},
  ) {
    if (!this.cache?.enabled) {
      const value = await loader()
      return withMeta ? { value, etag: computeEtag(value), cacheStatus: 'bypass' } : value
    }
    const key = stableKey(ns, keyOrParams)
    // Entries written at or before the mark are stale; compared on the envelope's own `ts`, so
    // a mark right after a write still triggers the refresh (no fresh-window floor in the way).
    let staleBefore = this._staleSince.get(ns)
    if (staleBefore !== undefined) {
      const sinceMark = (now ?? Date.now()) - staleBefore
      // Past the hard TTL no pre-mark entry is left: drop the mark.
      if (sinceMark > (Number(ttlMs) || 0)) {
        this._staleSince.delete(ns)
        staleBefore = undefined
      }
    }
    return this.cache.getOrSetSWR(key, loader, {
      freshTtlMs,
      ...(staleBefore !== undefined ? { staleBefore } : {}),
      ttlMs,
      prefixes: [PREFIX, `${PREFIX}${ns}:`],
      jitter,
      bypass,
      withMeta,
      ...(now !== undefined ? { now } : {}),
    })
  }

  /** SWR read-through returning `{ value, etag, cacheStatus }` with precomputed ETag cached in envelope. */
  async getOrSetSWRWithMeta(ns, keyOrParams, loader, opts = {}) {
    return this.getOrSetSWR(ns, keyOrParams, loader, { ...opts, withMeta: true })
  }

  /**
   * High-cardinality multi-filter in-process snapshot cache (never writes Redis).
   * Returns `{ value, etag, hit, cacheStatus, cachedAt }`.
   */
  async getOrLoadSnapshot(ns, params, loader, opts = {}) {
    const key = this.snapshotCache.buildKey(ns, params)
    return this.snapshotCache.getOrLoad(key, loader, opts)
  }

  matchesEtag(ifNoneMatch, etag) {
    return matchesEtag(ifNoneMatch, etag)
  }

  async invalidateNamespace(ns) {
    await this.invalidateNamespaces([ns])
  }

  async invalidateNamespaces(namespaces = []) {
    const list = Array.isArray(namespaces) ? namespaces : [namespaces]
    const cachePrefixes = new Set()
    for (const ns of list) {
      for (const p of expandNamespacePrefixes(ns)) cachePrefixes.add(p)
      for (const sp of expandSnapshotPrefixes(ns)) this.snapshotCache.invalidatePrefix(sp)
    }
    if (this.cache && cachePrefixes.size > 0) {
      await this.cache.invalidate({ prefixes: [...cachePrefixes] })
    }
  }

  async invalidateAll() {
    this.snapshotCache.clear()
    if (!this.cache) return
    await this.cache.invalidate({ prefixes: [PREFIX] })
  }

  _acquireLocalLock(name, ttlMs) {
    const now = Date.now()
    const existing = this._localLocks.get(name)
    if (existing && existing.expiresAt > now) {
      return { acquired: false, token: null }
    }
    const token = `${this.stateCache?.instanceId || this.cache?.instanceId || 'local'}:${crypto.randomBytes(8).toString('hex')}`
    this._localLocks.set(name, { token, expiresAt: now + ttlMs })
    return { acquired: true, token }
  }

  /**
   * Acquire a distributed leader lock (`SET NX PX`).
   * Delegates to `MultiTierCacheClient.acquireDistributedLock` (SSOT, routed to `stateCache`
   * in dual-Redis mode) when attached, degrading cleanly to single-node acquisition without Redis.
   * @returns {Promise<{ acquired: boolean, token: string | null }>}
   */
  async acquireLeaderLock(name, ttlMs = 300_000) {
    const cleanName = String(name || '').trim()
    if (!cleanName) return { acquired: false, token: null }
    const ttl = Math.max(1_000, Number(ttlMs) || 300_000)

    if (typeof this.stateCache?.acquireDistributedLock === 'function') {
      const res = await this.stateCache.acquireDistributedLock(cleanName, { ttlMs: ttl, keyPrefix: LOCK_PREFIX })
      if (res.acquired && res.token) {
        this._localLocks.set(cleanName, { token: res.token, expiresAt: Date.now() + ttl })
      }
      return { acquired: Boolean(res.acquired), token: res.token ?? null }
    }

    return this._acquireLocalLock(cleanName, ttl)
  }

  /**
   * Release a distributed leader lock only if owned by `token` (atomic Lua check).
   * Accepts either the raw token string or the `{ token }` object returned by `acquireLeaderLock`.
   */
  async releaseLeaderLock(name, tokenOrLock) {
    const cleanName = String(name || '').trim()
    const token = typeof tokenOrLock === 'string' ? tokenOrLock : tokenOrLock?.token
    if (!cleanName || !token) return false

    const local = this._localLocks.get(cleanName)
    let localReleased = false
    if (local && local.token === token) {
      this._localLocks.delete(cleanName)
      localReleased = true
    }

    if (typeof this.stateCache?.releaseDistributedLock === 'function') {
      return await this.stateCache.releaseDistributedLock(cleanName, token, { keyPrefix: LOCK_PREFIX })
    }

    return localReleased
  }

  /** Extend TTL of a held leader lock if still owned by `token`. */
  async renewLeaderLock(name, tokenOrLock, ttlMs = 300_000) {
    const cleanName = String(name || '').trim()
    const token = typeof tokenOrLock === 'string' ? tokenOrLock : tokenOrLock?.token
    if (!cleanName || !token) return false
    const ttl = Math.max(1_000, Number(ttlMs) || 300_000)

    if (typeof this.stateCache?.renewDistributedLock === 'function') {
      const ok = await this.stateCache.renewDistributedLock(cleanName, token, ttl, { keyPrefix: LOCK_PREFIX })
      if (ok) this._localLocks.set(cleanName, { token, expiresAt: Date.now() + ttl })
      return ok
    }

    const local = this._localLocks.get(cleanName)
    if (local && local.token === token && local.expiresAt > Date.now()) {
      local.expiresAt = Date.now() + ttl
      return true
    }
    return false
  }
}
