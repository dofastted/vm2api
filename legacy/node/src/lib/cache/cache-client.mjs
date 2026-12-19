/**
 * Multi-tier Cache Client (L1 in-process LRU+TTL + singleflight + optional L2 Redis + Pub/Sub & PG NOTIFY).
 *
 * Designed on sub2api's Redis + L1 caching patterns:
 * - L1 bounded LRU cache provides <0.01ms lookups with zero network hops.
 * - Singleflight coalesces concurrent cache misses for the same key.
 * - L2 Redis (`ioredis`) is strictly optional and fail-open: if unconfigured or
 *   temporarily unavailable, traffic continues cleanly on L1 + PostgreSQL.
 * - O(1) namespace epoch versioning ensures `invalidate({ prefixes })` immediately
 *   invalidates both L1 and Redis L2 across instances without KEYS or blocking SCAN.
 * - L2 hits backfill L1 using remaining Redis PTTL (clamped to maxL1TtlMs) so stale
 *   entries never outlive their L2 expiration.
 * - Supports SWR (`getOrSetSWR`), ±10% TTL jitter, and in-process `createSnapshotCache`.
 */
import crypto from 'node:crypto'
import Redis from 'ioredis'
import { resolveCacheConfig, resolveRedisConfig } from '../db/pg/config.mjs'

const NOTIFY_CHANNEL = 'vm2api_cache_invalidate'
const MAX_AUTO_PREFIX_DEPTH = 3
const EPOCH_SYNC_TTL_MS = 30_000
const DISTRIBUTED_LOCK_PREFIX = 'lock:'
const LOCAL_LOCKS_PRUNE_THRESHOLD = 256
const DEFAULT_CIRCUIT_FAILURE_THRESHOLD = 3
const DEFAULT_CIRCUIT_COOLDOWNS_MS = [5_000, 10_000, 30_000]
export const ALL_CACHE_PREFIXES = ['apikey:', 'billing:', 'sched:', 'dash:', 'entity:', 'risk:', 'live:', 'quota:']
const RECONNECT_INVALIDATE_PREFIXES = ALL_CACHE_PREFIXES
const MAX_PENDING_KEY_INVALIDATIONS = 256
const MAX_L1_KEY_WRITE_SEQ_ENTRIES = 8192
const BARE_KEY_EPOCH_PREFIX = '__bare__'
const LUA_GUARD_ABORTED = Symbol('lua_guard_aborted')

const RELEASE_LOCK_LUA = `
if redis.call('GET', KEYS[1]) == ARGV[1] then
  return redis.call('DEL', KEYS[1])
end
return 0
`

const RENEW_LOCK_LUA = `
if redis.call('GET', KEYS[1]) == ARGV[1] then
  return redis.call('PEXPIRE', KEYS[1], tonumber(ARGV[2]))
end
return 0
`

const KEY_GEN_TTL_MS = 3_600_000

const INVALIDATE_KEY_WITH_GEN_LUA = `
local numDel = tonumber(ARGV[2]) or 0
for i = 1, (#KEYS - 1 - numDel) do
  local cur = redis.call('GET', KEYS[1 + numDel + i]) or '0'
  if cur ~= ARGV[2 + i] then
    return -1
  end
end
local g = redis.call('INCR', KEYS[1])
redis.call('PEXPIRE', KEYS[1], tonumber(ARGV[1]))
for i = 2, 1 + numDel do
  if KEYS[i] ~= '' then
    redis.call('DEL', KEYS[i])
  end
end
return g
`

const SET_IF_GEN_LUA = `
for i = 2, #KEYS do
  local cur = redis.call('GET', KEYS[i]) or '0'
  if cur ~= ARGV[i + 1] then
    return 0
  end
end
redis.call('SET', KEYS[1], ARGV[1], 'PX', tonumber(ARGV[2]))
local genTtl = math.max(tonumber(ARGV[#KEYS + 2]) or 3600000, tonumber(ARGV[2]) or 0)
redis.call('INCR', KEYS[2])
redis.call('PEXPIRE', KEYS[2], genTtl)
return 1
`

const SET_IF_GEN_NX_LUA = `
for i = 2, #KEYS do
  local cur = redis.call('GET', KEYS[i]) or '0'
  if cur ~= ARGV[i + 1] then
    return 0
  end
end
if redis.call('SET', KEYS[1], ARGV[1], 'PX', tonumber(ARGV[2]), 'NX') then
  local genTtl = math.max(tonumber(ARGV[#KEYS + 2]) or 3600000, tonumber(ARGV[2]) or 0)
  redis.call('INCR', KEYS[2])
  redis.call('PEXPIRE', KEYS[2], genTtl)
  return 1
end
return 0
`

/** Deterministic JSON serialization with recursively sorted object keys. */
export function stableStringify(value) {
  if (value === null || value === undefined) return 'null'
  if (typeof value === 'bigint') return JSON.stringify(value.toString())
  if (typeof value !== 'object') return JSON.stringify(value)
  if (value instanceof Date) return JSON.stringify(value.toISOString())
  if (Array.isArray(value)) {
    return `[${value.map((item) => (item === undefined ? 'null' : stableStringify(item))).join(',')}]`
  }
  const keys = Object.keys(value)
    .filter((k) => value[k] !== undefined)
    .sort()
  const parts = keys.map((k) => `${JSON.stringify(k)}:${stableStringify(value[k])}`)
  return `{${parts.join(',')}}`
}

/** Compute quoted SHA-256 ETag for HTTP 304 conditional responses. */
export function computeEtag(value) {
  const raw = typeof value === 'string' ? value : stableStringify(value)
  const digest = crypto.createHash('sha256').update(raw).digest('hex').slice(0, 32)
  return `"${digest}"`
}

/** Match HTTP If-None-Match header against a computed ETag (supports weak W/ and lists). */
export function matchesEtag(ifNoneMatch, etag) {
  if (!ifNoneMatch || !etag) return false
  const raw = String(ifNoneMatch).trim()
  if (raw === '*') return true
  const norm = (s) => s.trim().replace(/^W\//i, '')
  const target = norm(String(etag))
  return raw.split(',').some((candidate) => norm(candidate) === target)
}

export class BoundedLruCache {
  constructor(maxItems = 8192) {
    this.maxItems = Math.max(64, Number(maxItems) || 8192)
    this.map = new Map()
    this.hits = 0
    this.misses = 0
    this.sets = 0
    this.evictions = 0
  }

  _getEntry(key, now = Date.now()) {
    const entry = this.map.get(key)
    if (!entry) {
      this.misses += 1
      return null
    }
    if (entry.expiresAt > 0 && entry.expiresAt <= now) {
      this.map.delete(key)
      this.misses += 1
      return null
    }
    // Refresh LRU recency
    this.map.delete(key)
    this.map.set(key, entry)
    this.hits += 1
    return entry
  }

  get(key, now = Date.now()) {
    const entry = this._getEntry(key, now)
    if (!entry) return { hit: false, value: undefined }
    return { hit: true, value: entry.value, expiresAt: entry.expiresAt }
  }

  getWithSeq(key, now = Date.now()) {
    const entry = this._getEntry(key, now)
    if (!entry) return { hit: false, value: undefined, writeSeq: null }
    return { hit: true, value: entry.value, expiresAt: entry.expiresAt, writeSeq: entry.writeSeq }
  }

  hasLive(key, now = Date.now()) {
    const entry = this.map.get(key)
    if (!entry) return false
    if (entry.expiresAt > 0 && entry.expiresAt <= now) {
      this.map.delete(key)
      return false
    }
    return true
  }

  set(key, value, ttlMs = 60_000, now = Date.now(), writeSeq = 0) {
    const expiresAt = ttlMs > 0 ? now + ttlMs : 0
    if (this.map.has(key)) {
      this.map.delete(key)
    } else if (this.map.size >= this.maxItems) {
      const oldest = this.map.keys().next().value
      if (oldest !== undefined) {
        this.map.delete(oldest)
        this.evictions += 1
      }
    }
    this.map.set(key, { value, expiresAt, writeSeq })
    this.sets += 1
  }

  delete(key) {
    return this.map.delete(key)
  }

  deleteIfOwned(key, writeSeq = null) {
    const entry = this.map.get(key)
    if (!entry) return false
    if (writeSeq == null || entry.writeSeq !== writeSeq) return false
    return this.map.delete(key)
  }

  deleteIfWriteSeq(key, writeSeq) {
    return this.deleteIfOwned(key, writeSeq)
  }

  deleteIfOlderThan(key, maxWriteSeq) {
    const entry = this.map.get(key)
    if (!entry) return false
    if (entry.writeSeq >= maxWriteSeq) return false
    return this.map.delete(key)
  }

  deleteByPrefix(prefix) {
    let removed = 0
    if (prefix === BARE_KEY_EPOCH_PREFIX) {
      for (const k of this.map.keys()) {
        if (!k.includes(':')) {
          this.map.delete(k)
          removed += 1
        }
      }
      return removed
    }
    for (const k of this.map.keys()) {
      if (k.startsWith(prefix)) {
        this.map.delete(k)
        removed += 1
      }
    }
    return removed
  }

  clear() {
    this.map.clear()
  }

  size() {
    return this.map.size
  }
}

/**
 * In-process bounded snapshot cache with singleflight coalescing and SHA-256 ETag.
 *
 * Designed for high-cardinality multi-filter panel queries so arbitrary filter
 * combinations never pollute Redis L2 memory while still absorbing concurrent
 * refreshes and enabling HTTP 304 Not Modified responses.
 */
export function createSnapshotCache({ maxEntries = 512, defaultTtlMs = 30_000 } = {}) {
  const lru = new BoundedLruCache(Math.max(16, Number(maxEntries) || 512))
  const fallbackTtlMs = Math.max(500, Number(defaultTtlMs) || 30_000)
  const inflight = new Map() // key -> { promise, invalidated }
  let singleflightCoalesced = 0

  function normalizeKey(keyOrNamespace, params) {
    if (params !== undefined) {
      const hash = crypto.createHash('sha1').update(stableStringify(params)).digest('hex').slice(0, 16)
      return `${String(keyOrNamespace)}:${hash}`
    }
    return typeof keyOrNamespace === 'string' ? keyOrNamespace : stableStringify(keyOrNamespace)
  }

  function get(key, now = Date.now()) {
    const res = lru.get(String(key), now)
    if (!res.hit) {
      return { hit: false, value: undefined, etag: null, cachedAt: null }
    }
    const { value, etag, cachedAt } = res.value
    return { hit: true, value, etag, cachedAt }
  }

  function set(key, value, ttlMs = fallbackTtlMs, now = Date.now()) {
    const effectiveTtl = Math.max(0, Number(ttlMs ?? fallbackTtlMs) || fallbackTtlMs)
    const entry = {
      value,
      etag: computeEtag(value),
      cachedAt: now,
    }
    lru.set(String(key), entry, effectiveTtl, now)
    return entry
  }

  async function getOrLoad(key, loader, { ttlMs = fallbackTtlMs, bypass = false } = {}) {
    const k = String(key)
    if (!bypass) {
      const cached = get(k)
      if (cached.hit) {
        return {
          value: cached.value,
          etag: cached.etag,
          hit: true,
          cacheStatus: 'hit',
          cachedAt: cached.cachedAt,
        }
      }
      const existing = inflight.get(k)
      if (existing) {
        singleflightCoalesced += 1
        return existing.promise
      }
    }

    const token = { invalidated: false, promise: null }
    const promise = Promise.resolve()
      .then(() => loader())
      .then((value) => {
        const now = Date.now()
        if (!token.invalidated && value !== undefined) {
          const entry = set(k, value, ttlMs, now)
          return {
            value: entry.value,
            etag: entry.etag,
            hit: false,
            cacheStatus: bypass ? 'bypass' : 'miss',
            cachedAt: entry.cachedAt,
          }
        }
        return {
          value,
          etag: computeEtag(value),
          hit: false,
          cacheStatus: bypass ? 'bypass' : 'miss',
          cachedAt: now,
        }
      })
      .finally(() => {
        if (inflight.get(k) === token) inflight.delete(k)
      })

    token.promise = promise
    if (!bypass) inflight.set(k, token)
    return promise
  }

  function del(key) {
    const k = String(key)
    const active = inflight.get(k)
    if (active) {
      active.invalidated = true
      inflight.delete(k)
    }
    return lru.delete(k)
  }

  function invalidatePrefix(prefix) {
    const p = String(prefix || '')
    if (!p) return 0
    for (const [k, token] of inflight) {
      if (k.startsWith(p)) {
        token.invalidated = true
        inflight.delete(k)
      }
    }
    return lru.deleteByPrefix(p)
  }

  function clear() {
    for (const token of inflight.values()) token.invalidated = true
    inflight.clear()
    lru.clear()
  }

  function stats() {
    const total = lru.hits + lru.misses
    return {
      size: lru.size(),
      max_entries: lru.maxItems,
      hits: lru.hits,
      misses: lru.misses,
      hit_rate: total > 0 ? Math.round((lru.hits / total) * 10_000) / 10_000 : null,
      sets: lru.sets,
      evictions: lru.evictions,
      singleflight_coalesced: singleflightCoalesced,
    }
  }

  return {
    buildKey: normalizeKey,
    computeEtag,
    matchesEtag,
    get,
    set,
    getOrLoad,
    delete: del,
    invalidatePrefix,
    clear,
    stats,
  }
}

export class MultiTierCacheClient {
  constructor({ redisConfig = null, cacheConfig = null, enablePubSub = true, lockClient = null } = {}) {
    this.instanceId = crypto.randomBytes(6).toString('hex')
    this.cacheConfig = cacheConfig || resolveCacheConfig()
    this.redisConfig = redisConfig !== undefined ? redisConfig : resolveRedisConfig()
    this._enablePubSub = enablePubSub !== false
    this._lockClient = lockClient && lockClient !== this ? lockClient : null
    this.l1 = new BoundedLruCache(this.cacheConfig.l1MaxItems)
    this.inflight = new Map() // key -> { promise, invalidated }
    this.swrRefreshing = new Map() // key -> { promise, invalidated }
    this.singleflightCoalesced = 0
    this.swrStaleHits = 0
    this.swrRefreshes = 0
    this.l2Hits = 0
    this.l2Misses = 0
    this.l2Errors = 0
    this.invalidations = 0
    this.redis = null
    this.redisSub = null
    this.redisReady = false
    this.redisSubReady = false
    this.pgNotifyClient = null
    this.pgPool = null
    this.prefix = this.redisConfig?.keyPrefix || 'vm2api:'
    this.invalidationListeners = new Set()
    this._epochs = new Map() // prefix -> { epoch, confirmedEpoch, speculativeEpoch, pendingRedisBump, pendingBumpSeq, syncedAt }
    this._epochSyncTtlMs = EPOCH_SYNC_TTL_MS
    this._invalidationEpoch = 0
    this._l2SkipKeysUntil = new Map() // key -> expiresAtMs
    this._l2SkipAllUntil = 0
    this._l1WriteSeq = 0
    this._activeSetOwners = new Map() // key -> writeSeq of active unguarded set()
    this._activeSetCounts = new Map() // key -> count of in-flight unguarded set() calls
    this._l1KeyWriteSeq = new Map() // key -> seq (LRU order)
    this._l1KeyWriteSeqNext = 0
    this._l1KeyWriteSeqEvictedWatermark = 0
    this._maxL1KeyWriteSeqEntries = Math.max(64, Number(this.cacheConfig.l1MaxItems) || MAX_L1_KEY_WRITE_SEQ_ENTRIES)
    this._pendingKeyInvalidations = new Map() // key -> { seq, extraPrefixes }
    this._pendingKeyInvSeq = 0
    this._globalBypassSeq = 0
    this._localLocks = new Map() // fullKey -> { token: string, expiresAt: number }
    this._luaShaCache = new Map() // script -> sha1 hex
    this._redisReconnectTimer = null
    this._redisReconnectAttempt = 0
    this._redisConnecting = false
    this._redisHadDisconnect = false
    this._redisRetryBaseMs = Math.max(10, Number(this.cacheConfig.redisRetryBaseMs) || 2_000)
    this._redisRetryMaxMs = Math.max(this._redisRetryBaseMs, Number(this.cacheConfig.redisRetryMaxMs) || 30_000)
    this._pgNotifyReconnectTimer = null
    this._pgNotifyReconnectAttempt = 0
    this._pgNotifyConnecting = false
    this._pgNotifyHadDisconnect = false
    this._pgNotifyRetryBaseMs = Math.max(10, Number(this.cacheConfig.pgNotifyRetryBaseMs) || 1_000)
    this._cbFailureThreshold = Math.max(
      1,
      Number(this.cacheConfig.circuitFailureThreshold) || DEFAULT_CIRCUIT_FAILURE_THRESHOLD,
    )
    this._cbCooldownsMs =
      Array.isArray(this.cacheConfig.circuitCooldownsMs) && this.cacheConfig.circuitCooldownsMs.length
        ? this.cacheConfig.circuitCooldownsMs.map((ms) => Math.max(10, Number(ms) || 10))
        : DEFAULT_CIRCUIT_COOLDOWNS_MS
    this._cbConsecutiveFailures = 0
    this._cbTripCount = 0
    this._cbTotalTrips = 0
    this._cbOpenUntil = 0
    this._cbHadDisconnect = false
    this._closed = false
  }

  get enabled() {
    return !this.cacheConfig.disabled
  }

  _isCircuitOpen(now = Date.now()) {
    if (this._cbOpenUntil > now) return true
    if (this._cbOpenUntil > 0) {
      // Cooldown elapsed: transition to half-open probe.
      this._cbOpenUntil = 0
    }
    return false
  }

  isCircuitOpen(now = Date.now()) {
    return this._isCircuitOpen(now)
  }

  _recordRedisFailure(now = Date.now()) {
    this.l2Errors += 1
    // Do not double-trip or escalate cooldown for trailing in-flight failures while circuit is already open.
    if (this._cbOpenUntil > now) return 0
    this._cbConsecutiveFailures += 1
    if (this._cbConsecutiveFailures >= this._cbFailureThreshold) {
      const idx = Math.min(this._cbTripCount, this._cbCooldownsMs.length - 1)
      const cooldown = this._cbCooldownsMs[idx]
      this._cbTripCount += 1
      this._cbTotalTrips += 1
      this._cbOpenUntil = now + cooldown
      this._cbHadDisconnect = true
      return cooldown
    }
    return 0
  }

  _recordRedisSuccess() {
    const recovered = this._cbHadDisconnect
    this._cbConsecutiveFailures = 0
    this._cbTripCount = 0
    this._cbOpenUntil = 0
    this._cbHadDisconnect = false
    if (recovered) {
      this._invalidateAllLocalAfterReconnect('redis_circuit_recovered')
    }
  }

  get hasRedis() {
    return !!(this.redis && this.redisReady && !this._isCircuitOpen())
  }

  /** Whether the target Redis backing distributed locks (`_lockClient` in dual-Redis mode) is ready. */
  get hasLockRedis() {
    return this._lockClient ? Boolean(this._lockClient.hasRedis) : this.hasRedis
  }

  isRedisReady() {
    return this.hasRedis
  }

  getRedisClient() {
    return this.hasRedis ? this.redis : null
  }

  redisKey(key) {
    return this._redisKey(key)
  }

  setLockClient(client) {
    this._lockClient = client && client !== this ? client : null
  }

  onInvalidate(fn) {
    if (typeof fn === 'function') this.invalidationListeners.add(fn)
    return () => this.invalidationListeners.delete(fn)
  }

  async connect({ pgPool = null } = {}) {
    this.pgPool = pgPool || null
    if (!this.enabled) return

    if (this.redisConfig) {
      await this._connectRedis()
      if (this._enablePubSub && !this.hasRedis && this.pgPool && !this.pgNotifyClient) {
        await this._connectPgNotify()
      }
    } else if (this._enablePubSub && this.pgPool && !this.pgNotifyClient) {
      await this._connectPgNotify()
    }
  }

  _resetEpochSyncTimestamps() {
    for (const entry of this._epochs.values()) {
      entry.syncedAt = 0
    }
  }

  _invalidateAllLocalAfterReconnect(reason) {
    this._invalidationEpoch += 1
    this.l1.clear()
    for (const entry of this.inflight.values()) entry.invalidated = true
    this.inflight.clear()
    for (const entry of this.swrRefreshing.values()) entry.invalidated = true
    this._resetEpochSyncTimestamps()
    this.invalidations += 1
    const event = {
      origin: 'reconnect',
      reason,
      keys: [],
      prefixes: RECONNECT_INVALIDATE_PREFIXES,
    }
    for (const listener of this.invalidationListeners) {
      try {
        listener(event)
      } catch {}
    }
  }

  _createRedisClient(opts) {
    return this.redisConfig.url
      ? new Redis(this.redisConfig.url, opts)
      : new Redis({
          host: this.redisConfig.host,
          port: this.redisConfig.port,
          password: this.redisConfig.password,
          db: this.redisConfig.db,
          tls: this.redisConfig.tls,
          ...opts,
        })
  }

  _scheduleRedisReconnect() {
    if (this._closed || !this.redisConfig || this.redis || this._redisReconnectTimer || this._redisConnecting) {
      return
    }
    this._redisReconnectAttempt += 1
    const delay = Math.min(this._redisRetryMaxMs, this._redisRetryBaseMs * 2 ** (this._redisReconnectAttempt - 1))
    this._redisReconnectTimer = setTimeout(() => {
      this._redisReconnectTimer = null
      if (this._closed || !this.redisConfig || this.redis) return
      void this._connectRedis()
    }, delay)
    this._redisReconnectTimer.unref?.()
  }

  async _disconnectPgNotify() {
    if (this._pgNotifyReconnectTimer) {
      clearTimeout(this._pgNotifyReconnectTimer)
      this._pgNotifyReconnectTimer = null
    }
    this._pgNotifyReconnectAttempt = 0
    this._pgNotifyHadDisconnect = false
    if (this.pgNotifyClient) {
      const notifyClient = this.pgNotifyClient
      this.pgNotifyClient = null
      try {
        await notifyClient.query(`UNLISTEN ${NOTIFY_CHANNEL}`)
      } catch {}
      try {
        notifyClient.release()
      } catch {}
    }
  }

  async _connectRedis() {
    if (this._closed || !this.redisConfig || this.redis || this._redisConnecting) return
    this._redisConnecting = true
    let client = null
    let sub = null
    try {
      const opts = {
        connectTimeout: this.redisConfig.connectTimeout ?? 3_000,
        commandTimeout: this.redisConfig.commandTimeout ?? 2_000,
        maxRetriesPerRequest: this.redisConfig.maxRetriesPerRequest ?? 1,
        enableOfflineQueue: false,
        lazyConnect: true,
        retryStrategy: (times) => Math.min(times * 500, 15_000),
      }
      client = this._createRedisClient(opts)

      const onRedisRecovered = () => {
        if (this.redisReady && (!this._enablePubSub || this.redisSubReady) && this._redisHadDisconnect) {
          this._redisHadDisconnect = false
          this._cbHadDisconnect = false
          this._invalidateAllLocalAfterReconnect('redis_reconnect')
          void this._flushAllPendingInvalidations()
        }
      }

      client.on('ready', () => {
        this.redisReady = true
        this._cbConsecutiveFailures = 0
        this._cbTripCount = 0
        this._cbOpenUntil = 0
        this._resetEpochSyncTimestamps()
        onRedisRecovered()
      })
      client.on('close', () => {
        if (this.redis === client) {
          this.redisReady = false
          this._redisHadDisconnect = true
        }
      })
      client.on('end', () => {
        if (this.redis === client) {
          this.redisReady = false
          this._redisHadDisconnect = true
        }
      })
      client.on('error', (err) => {
        this.l2Errors += 1
        if (this.redis === client) {
          this.redisReady = false
          this._redisHadDisconnect = true
        }
        if (!this._closed) {
          console.warn('[cache:redis]', err?.message || err)
        }
      })

      this.redis = client
      await client.connect()
      if (this._closed) {
        try {
          client.disconnect()
        } catch {}
        if (this.redis === client) this.redis = null
        return
      }
      this.redisReady = true
      this._resetEpochSyncTimestamps()

      if (this._enablePubSub) {
        // Dedicated Pub/Sub subscriber for cross-instance invalidation
        sub = client.duplicate({ lazyConnect: true, enableOfflineQueue: true })
        sub.on('ready', () => {
          this.redisSubReady = true
          this._resetEpochSyncTimestamps()
          onRedisRecovered()
        })
        sub.on('close', () => {
          if (this.redisSub === sub) {
            this.redisSubReady = false
            this._redisHadDisconnect = true
          }
        })
        sub.on('end', () => {
          if (this.redisSub === sub) {
            this.redisSubReady = false
            this._redisHadDisconnect = true
          }
        })
        sub.on('error', () => {
          if (this.redisSub === sub) {
            this.redisSubReady = false
            this._redisHadDisconnect = true
          }
        })
        sub.on('message', (_channel, raw) => {
          this._handleRemoteInvalidation(raw)
        })
        this.redisSub = sub
        await sub.connect()
        await sub.subscribe(`${this.prefix}invalidation`)
        if (this._closed) {
          try {
            sub.disconnect()
          } catch {}
          try {
            client.disconnect()
          } catch {}
          if (this.redisSub === sub) this.redisSub = null
          if (this.redis === client) this.redis = null
          this.redisReady = false
          this.redisSubReady = false
          return
        }
        this.redisSubReady = true
      }
      this._redisReconnectAttempt = 0
      if (this.pgNotifyClient || this._pgNotifyReconnectTimer) {
        void this._disconnectPgNotify()
      }
      if (this._redisHadDisconnect) {
        this._redisHadDisconnect = false
        this._invalidateAllLocalAfterReconnect('redis_reconnect')
        void this._flushAllPendingInvalidations()
      }
    } catch (err) {
      this.redisReady = false
      this.redisSubReady = false
      this._redisHadDisconnect = true
      this.l2Errors += 1
      if (sub) {
        try {
          sub.disconnect()
        } catch {}
      }
      if (client) {
        try {
          client.disconnect()
        } catch {}
      }
      if (this.redisSub === sub) this.redisSub = null
      if (this.redis === client) this.redis = null
      console.warn('[cache:redis] unavailable, running in L1-only mode:', err?.message || err)
    } finally {
      this._redisConnecting = false
      if (!this._closed && this.redisConfig && !this.redis) {
        this._scheduleRedisReconnect()
      }
    }
  }

  _schedulePgNotifyReconnect() {
    if (this._closed || this.hasRedis || !this.pgPool || this.pgNotifyClient || this._pgNotifyReconnectTimer) {
      return
    }
    this._pgNotifyReconnectAttempt += 1
    const delay = Math.min(30_000, this._pgNotifyRetryBaseMs * 2 ** (this._pgNotifyReconnectAttempt - 1))
    this._pgNotifyReconnectTimer = setTimeout(() => {
      this._pgNotifyReconnectTimer = null
      if (this._closed || this.hasRedis || !this.pgPool || this.pgNotifyClient) return
      void this._connectPgNotify()
    }, delay)
    this._pgNotifyReconnectTimer.unref?.()
  }

  async _connectPgNotify() {
    if (this._closed || !this.pgPool || this.pgNotifyClient || this._pgNotifyConnecting) return
    this._pgNotifyConnecting = true
    let client = null
    let released = false
    const releaseBroken = (c) => {
      if (!c || released) return
      released = true
      if (this.pgNotifyClient === c) {
        this.pgNotifyClient = null
      }
      try {
        c.release(true)
      } catch {}
    }
    try {
      client = await this.pgPool.connect()
      if (this._closed || this.hasRedis) {
        released = true
        try {
          client.release()
        } catch {}
        return
      }
      const onDisconnect = () => {
        if (this.pgNotifyClient !== client) return
        this._pgNotifyHadDisconnect = true
        releaseBroken(client)
        if (!this._closed && !this.hasRedis) {
          this._schedulePgNotifyReconnect()
        }
      }
      client.on('error', onDisconnect)
      client.on('end', onDisconnect)
      client.on('notification', (msg) => {
        if (msg?.channel === NOTIFY_CHANNEL && msg.payload) {
          this._handleRemoteInvalidation(msg.payload)
        }
      })
      await client.query(`LISTEN ${NOTIFY_CHANNEL}`)
      if (this._closed || this.hasRedis) {
        released = true
        try {
          await client.query(`UNLISTEN ${NOTIFY_CHANNEL}`)
        } catch {}
        try {
          client.release()
        } catch {}
        return
      }
      this.pgNotifyClient = client
      this._pgNotifyReconnectAttempt = 0
      if (this._pgNotifyHadDisconnect) {
        this._pgNotifyHadDisconnect = false
        // Invalidate local L1 + domain caches AFTER LISTEN is active so any NOTIFY
        // missed during the disconnect window cannot leave stale entries cached.
        this._invalidateAllLocalAfterReconnect('pg_notify_reconnect')
      }
    } catch (err) {
      this._pgNotifyHadDisconnect = true
      if (client) releaseBroken(client)
      if (!this._closed) {
        console.warn('[cache:pg-notify] listener unavailable:', err?.message || err)
        if (!this.hasRedis) {
          this._schedulePgNotifyReconnect()
        }
      }
    } finally {
      this._pgNotifyConnecting = false
    }
  }

  _markInflightInvalidated(keys, prefixes) {
    const markMap = (map, removeActive) => {
      for (const k of keys) {
        const entry = map.get(k)
        if (entry) {
          entry.invalidated = true
          if (removeActive) map.delete(k)
        }
      }
      if (prefixes.length) {
        for (const [k, entry] of map) {
          if (prefixes.some((p) => (p === BARE_KEY_EPOCH_PREFIX ? !k.includes(':') : k.startsWith(p)))) {
            entry.invalidated = true
            if (removeActive) map.delete(k)
          }
        }
      }
    }
    markMap(this.inflight, true)
    markMap(this.swrRefreshing, false)
  }

  _handleRemoteInvalidation(raw) {
    try {
      const payload = JSON.parse(raw)
      if (!payload || payload.origin === this.instanceId) return
      const cleanKeys = Array.isArray(payload.keys) ? payload.keys.filter(Boolean).map(String) : []
      const cleanPrefixes = Array.isArray(payload.prefixes) ? payload.prefixes.filter(Boolean).map(String) : []
      const cleanBypassKeys = Array.isArray(payload.bypass_l2_keys)
        ? payload.bypass_l2_keys.filter(Boolean).map(String)
        : []
      const bypassAllL2 = payload.bypass_all_l2 === true
      const allKeys = [...cleanKeys, ...cleanBypassKeys]
      const allPrefixes = bypassAllL2 ? [...new Set([...cleanPrefixes, 'apikey:'])] : cleanPrefixes
      for (const k of allKeys) this.l1.delete(k)
      for (const p of allPrefixes) this.l1.deleteByPrefix(p)
      this._markInflightInvalidated(allKeys, allPrefixes)
      this._invalidationEpoch += 1

      const now = Date.now()
      for (const k of cleanBypassKeys) {
        this._markKeyL2Skipped(k, now)
        if (this._isRedisConfigured()) {
          this._markKeyInvalidationPending(k)
        }
      }
      const appliedEpochPrefixes = new Set()
      if (payload.epochs && typeof payload.epochs === 'object') {
        for (const [p, ep] of Object.entries(payload.epochs)) {
          const n = Math.max(0, Number(ep) || 0)
          if (p && n > 0) appliedEpochPrefixes.add(p)
          const cur = this._epochs.get(p)
          if (!cur) {
            this._epochs.set(p, {
              epoch: n,
              confirmedEpoch: n,
              speculativeEpoch: null,
              pendingRedisBump: false,
              pendingBumpSeq: 0,
              flushedGlobalBypassSeq: 0,
              syncedAt: now,
            })
          } else if (n > (cur.confirmedEpoch || 0)) {
            const nextSpec = cur.pendingRedisBump ? cur.speculativeEpoch : null
            this._epochs.set(p, {
              epoch: Math.max(n, nextSpec || 0),
              confirmedEpoch: n,
              speculativeEpoch: nextSpec,
              pendingRedisBump: Boolean(cur.pendingRedisBump),
              pendingBumpSeq: cur.pendingBumpSeq || 0,
              flushedGlobalBypassSeq: cur.flushedGlobalBypassSeq || 0,
              syncedAt: cur.pendingRedisBump ? 0 : now,
            })
          } else if (
            n === (cur.confirmedEpoch || 0) &&
            !cur.pendingRedisBump &&
            cur.speculativeEpoch == null &&
            (cur.syncedAt || 0) > 0
          ) {
            this._epochs.set(p, {
              ...cur,
              pendingBumpSeq: cur.pendingBumpSeq || 0,
              flushedGlobalBypassSeq: cur.flushedGlobalBypassSeq || 0,
              syncedAt: now,
            })
          }
        }
      }
      for (const p of cleanPrefixes) {
        if (appliedEpochPrefixes.has(p)) continue
        const cur = this._epochs.get(p)
        if (cur) cur.syncedAt = 0
      }
      if (bypassAllL2 && this._isRedisConfigured()) {
        if (cleanPrefixes.length === 0) {
          this._markGlobalBypass(now)
        } else {
          for (const p of cleanPrefixes) {
            this._markPrefixPendingLocal(p, true)
          }
        }
      }

      this.invalidations += 1
      for (const listener of this.invalidationListeners) {
        try {
          listener(payload)
        } catch {}
      }
    } catch {}
  }

  _redisKey(key) {
    return `${this.prefix}${key}`
  }

  _epochRedisKey(prefix) {
    return `${this.prefix}epoch:${prefix}`
  }

  /** Extract hierarchical colon-delimited prefixes (up to depth 3) plus explicit prefixes. */
  _extractKeyPrefixes(key, extraPrefixes = null) {
    const out = new Set()
    const str = String(key || '')
    let idx = str.indexOf(':')
    let depth = 0
    while (idx !== -1 && depth < MAX_AUTO_PREFIX_DEPTH) {
      out.add(str.slice(0, idx + 1))
      depth += 1
      idx = str.indexOf(':', idx + 1)
    }
    if (Array.isArray(extraPrefixes)) {
      for (const p of extraPrefixes) {
        if (p) out.add(String(p))
      }
    }
    return [...out].sort()
  }

  /** Return hierarchical/explicit prefixes, falling back to `BARE_KEY_EPOCH_PREFIX` for prefixless keys. */
  _effectiveKeyPrefixes(key, extraPrefixes = null) {
    const prefixes = this._extractKeyPrefixes(key, extraPrefixes)
    return prefixes.length ? prefixes : [BARE_KEY_EPOCH_PREFIX]
  }

  _isRedisConfigured() {
    return Boolean(this.redis || this.redisConfig?.enabled)
  }

  _l2SkipTtlMs() {
    return Math.max(5_000, Number(this.cacheConfig?.defaultTtlMs) || 60_000)
  }

  _markKeyL2Skipped(key, now = Date.now()) {
    if (!key) return
    this._l2SkipKeysUntil.set(key, now + this._l2SkipTtlMs())
  }

  _isKeyL2Skipped(key, now = Date.now()) {
    if (this._l2SkipAllUntil > now) return true
    if (this._l2SkipAllUntil > 0) this._l2SkipAllUntil = 0
    const until = this._l2SkipKeysUntil.get(key)
    if (until != null) {
      if (until > now) return true
      this._l2SkipKeysUntil.delete(key)
    }
    return false
  }

  _markGlobalBypass(now = Date.now()) {
    this._l2SkipAllUntil = now + this._l2SkipTtlMs()
    if (!this._isRedisConfigured()) return
    this._globalBypassSeq += 1
    this.l1.clear()
    const toMark = new Set([...ALL_CACHE_PREFIXES, BARE_KEY_EPOCH_PREFIX])
    for (const p of this._epochs.keys()) toMark.add(p)
    for (const p of toMark) {
      this._markPrefixPendingLocal(p, true)
    }
  }

  _markKeyInvalidationPending(key, extraPrefixes = null) {
    if (!this._isRedisConfigured() || !key) return
    const cleanExtra = []
    if (Array.isArray(extraPrefixes)) {
      for (const p of extraPrefixes) {
        const t = String(p || '').trim()
        if (t && !cleanExtra.includes(t)) cleanExtra.push(t)
      }
    }
    this._pendingKeyInvSeq += 1
    const seq = this._pendingKeyInvSeq
    const existing = this._pendingKeyInvalidations.get(key)
    if (existing) {
      for (const p of existing.extraPrefixes) {
        if (!cleanExtra.includes(p)) cleanExtra.push(p)
      }
      this._pendingKeyInvalidations.delete(key)
      this._pendingKeyInvalidations.set(key, { seq, extraPrefixes: cleanExtra })
      return
    }
    while (this._pendingKeyInvalidations.size >= MAX_PENDING_KEY_INVALIDATIONS) {
      const oldestKey = this._pendingKeyInvalidations.keys().next().value
      if (oldestKey === undefined) break
      const oldestEntry = this._pendingKeyInvalidations.get(oldestKey)
      this._pendingKeyInvalidations.delete(oldestKey)
      for (const p of this._effectiveKeyPrefixes(oldestKey, oldestEntry?.extraPrefixes)) {
        this.l1.deleteByPrefix(p)
        this._markPrefixPendingLocal(p, true)
      }
    }
    this._pendingKeyInvalidations.set(key, { seq, extraPrefixes: cleanExtra })
  }

  _hasPendingInvalidationFor(key, prefixes) {
    if (this._pendingKeyInvalidations.has(key)) return true
    const gseq = this._globalBypassSeq
    for (const p of prefixes) {
      const cur = this._epochs.get(p)
      if (cur) {
        if (cur.pendingRedisBump || (gseq > 0 && (cur.flushedGlobalBypassSeq || 0) < gseq)) return true
      } else if (gseq > 0) {
        return true
      }
    }
    return false
  }

  _markPrefixPendingLocal(prefix, pendingRedisBump) {
    if (!prefix) return 0
    const cur = this._epochs.get(prefix)
    const curConfirmed = cur?.confirmedEpoch || 0
    const nextSpec = Math.max(curConfirmed, cur?.speculativeEpoch || 0) + 1
    const nextSeq = pendingRedisBump ? (cur?.pendingBumpSeq || 0) + 1 : cur?.pendingBumpSeq || 0
    this._epochs.set(prefix, {
      epoch: nextSpec,
      confirmedEpoch: curConfirmed,
      speculativeEpoch: nextSpec,
      pendingRedisBump: Boolean(pendingRedisBump || cur?.pendingRedisBump),
      pendingBumpSeq: nextSeq,
      flushedGlobalBypassSeq: cur?.flushedGlobalBypassSeq || 0,
      syncedAt: 0,
    })
    return nextSeq
  }

  _completePendingPrefixBump(prefix, ep, now, seqBefore, bumped = null, sameInvEpoch = true, gseqBefore = 0) {
    const cur = this._epochs.get(prefix)
    const prevConfirmed = cur?.confirmedEpoch || 0
    const confirmed = Math.max(prevConfirmed, ep)
    const nextFlushedGseq = Math.max(cur?.flushedGlobalBypassSeq || 0, gseqBefore || 0)
    if (!cur || (cur.pendingRedisBump && (cur.pendingBumpSeq || 0) === seqBefore)) {
      this._epochs.set(prefix, {
        epoch: confirmed,
        confirmedEpoch: confirmed,
        speculativeEpoch: null,
        pendingRedisBump: false,
        pendingBumpSeq: seqBefore,
        flushedGlobalBypassSeq: nextFlushedGseq,
        syncedAt: sameInvEpoch ? now : 0,
      })
      if (bumped && sameInvEpoch) bumped[prefix] = confirmed
      return { cleared: true, shouldEvictL1: true }
    }
    if (cur.pendingRedisBump) {
      const nextSpec = Math.max(cur.speculativeEpoch || 0, confirmed + 1)
      this._epochs.set(prefix, {
        epoch: nextSpec,
        confirmedEpoch: confirmed,
        speculativeEpoch: nextSpec,
        pendingRedisBump: true,
        pendingBumpSeq: cur.pendingBumpSeq,
        flushedGlobalBypassSeq: cur.flushedGlobalBypassSeq || 0,
        syncedAt: 0,
      })
      return { cleared: false, shouldEvictL1: true }
    }
    const advanced = confirmed > prevConfirmed
    const keepFresh = advanced && sameInvEpoch && (cur.syncedAt || 0) > 0
    this._epochs.set(prefix, {
      epoch: confirmed,
      confirmedEpoch: confirmed,
      speculativeEpoch: null,
      pendingRedisBump: false,
      pendingBumpSeq: cur.pendingBumpSeq,
      flushedGlobalBypassSeq: nextFlushedGseq,
      syncedAt: keepFresh ? now : cur.syncedAt || 0,
    })
    if (bumped && advanced && sameInvEpoch) bumped[prefix] = confirmed
    return { cleared: true, shouldEvictL1: advanced }
  }

  _mergeSyncedEpoch(prefix, ep, fetchedAt, sameInvEpoch) {
    const cur = this._epochs.get(prefix)
    const syncedAt = sameInvEpoch ? fetchedAt : 0
    if (!cur) {
      this._epochs.set(prefix, {
        epoch: ep,
        confirmedEpoch: ep,
        speculativeEpoch: null,
        pendingRedisBump: false,
        pendingBumpSeq: 0,
        flushedGlobalBypassSeq: 0,
        syncedAt,
      })
      return
    }
    const curConfirmed = cur.confirmedEpoch || 0
    if (ep > curConfirmed) {
      const nextSpec = cur.pendingRedisBump ? cur.speculativeEpoch : null
      this._epochs.set(prefix, {
        epoch: Math.max(ep, nextSpec || 0),
        confirmedEpoch: ep,
        speculativeEpoch: nextSpec,
        pendingRedisBump: Boolean(cur.pendingRedisBump),
        pendingBumpSeq: cur.pendingBumpSeq || 0,
        flushedGlobalBypassSeq: cur.flushedGlobalBypassSeq || 0,
        syncedAt: cur.pendingRedisBump ? 0 : syncedAt,
      })
    } else if (ep === curConfirmed && sameInvEpoch && !cur.pendingRedisBump) {
      this._epochs.set(prefix, {
        epoch: ep,
        confirmedEpoch: ep,
        speculativeEpoch: null,
        pendingRedisBump: false,
        pendingBumpSeq: cur.pendingBumpSeq || 0,
        flushedGlobalBypassSeq: cur.flushedGlobalBypassSeq || 0,
        syncedAt: Math.max(cur.syncedAt || 0, fetchedAt),
      })
    }
  }

  async _flushPendingPrefixBumps(prefixes) {
    return (await this._flushPendingPrefixBumpsWithCount(prefixes)).ok
  }

  async _flushPendingPrefixBumpsWithCount(prefixes) {
    if (!this._isRedisConfigured() || !Array.isArray(prefixes) || !prefixes.length) {
      return { ok: true, selfEpochBumps: 0 }
    }
    const gseqBefore = this._globalBypassSeq
    const seen = new Set()
    const pending = []
    let registeredAny = false
    for (const p of prefixes) {
      if (!p || seen.has(p)) continue
      seen.add(p)
      const cur = this._epochs.get(p)
      if (cur?.pendingRedisBump) {
        pending.push([p, cur.pendingBumpSeq || 0])
      } else if (gseqBefore > 0 && (!cur || (cur.flushedGlobalBypassSeq || 0) < gseqBefore)) {
        const seq = this._markPrefixPendingLocal(p, true)
        this.l1.deleteByPrefix(p)
        registeredAny = true
        pending.push([p, seq])
      }
    }
    let selfEpochBumps = 0
    if (registeredAny) {
      this._invalidationEpoch += 1
      selfEpochBumps += 1
    }
    if (!pending.length) return { ok: true, selfEpochBumps }
    if (!this.hasRedis) return { ok: false, selfEpochBumps }
    try {
      let succeeded = 0
      if (typeof this.redis.pipeline === 'function') {
        const invEpBefore = this._invalidationEpoch
        const pipe = this.redis.pipeline()
        for (const [p] of pending) pipe.incr(this._epochRedisKey(p))
        const results = await pipe.exec()
        const allFailed = Array.isArray(results) && results.length > 0 && results.every((entry) => Boolean(entry?.[0]))
        if (allFailed) {
          this._recordRedisFailure()
          return { ok: false, selfEpochBumps }
        }
        this._recordRedisSuccess()
        if (Array.isArray(results)) {
          const now = Date.now()
          const sameInvEpoch = this._invalidationEpoch === invEpBefore
          let anyEvict = false
          for (let i = 0; i < pending.length; i += 1) {
            const [p, seqBefore] = pending[i]
            const [err, val] = results[i] || []
            if (!err && val != null) {
              const ep = Math.max(1, Number(val) || 1)
              const { cleared, shouldEvictL1 } = this._completePendingPrefixBump(
                p,
                ep,
                now,
                seqBefore,
                null,
                sameInvEpoch,
                gseqBefore,
              )
              if (shouldEvictL1) {
                anyEvict = true
                this.l1.deleteByPrefix(p)
              }
              if (cleared) succeeded += 1
            }
          }
          if (anyEvict) {
            this._invalidationEpoch += 1
            selfEpochBumps += 1
          }
        }
      } else if (typeof this.redis.incr === 'function') {
        for (const [p, seqBefore] of pending) {
          const invEpBefore = this._invalidationEpoch
          const val = await this.redis.incr(this._epochRedisKey(p))
          const ep = Math.max(1, Number(val) || 1)
          const sameInvEpoch = this._invalidationEpoch === invEpBefore
          const { cleared, shouldEvictL1 } = this._completePendingPrefixBump(
            p,
            ep,
            Date.now(),
            seqBefore,
            null,
            sameInvEpoch,
            gseqBefore,
          )
          if (shouldEvictL1) {
            this._invalidationEpoch += 1
            selfEpochBumps += 1
            this.l1.deleteByPrefix(p)
          }
          if (cleared) succeeded += 1
        }
        this._recordRedisSuccess()
      }
      return { ok: succeeded === pending.length, selfEpochBumps }
    } catch {
      this._recordRedisFailure()
      return { ok: false, selfEpochBumps }
    }
  }

  async _flushPendingKeyInvalidationsWithCount(keys, extraPrefixes = null) {
    if (!this._isRedisConfigured() || !Array.isArray(keys) || !keys.length) {
      return { ok: true, selfEpochBumps: 0 }
    }
    const cleanExtra = Array.isArray(extraPrefixes)
      ? [...new Set(extraPrefixes.map((p) => String(p || '').trim()).filter(Boolean))]
      : []
    const todo = []
    const seenKeys = new Set()
    for (const rawKey of keys) {
      const k = String(rawKey || '')
      if (!k || seenKeys.has(k)) continue
      seenKeys.add(k)
      const entry = this._pendingKeyInvalidations.get(k)
      if (!entry) continue
      const mergedExtra = [...new Set([...cleanExtra, ...(entry.extraPrefixes || [])])]
      todo.push({ key: k, seqBefore: entry.seq, mergedExtra })
    }
    if (!todo.length) return { ok: true, selfEpochBumps: 0 }

    const allPrefixes = [...new Set(todo.flatMap((item) => this._effectiveKeyPrefixes(item.key, item.mergedExtra)))]
    const prefRes = await this._flushPendingPrefixBumpsWithCount(allPrefixes)
    let selfEpochBumps = prefRes.selfEpochBumps
    if (!prefRes.ok) return { ok: false, selfEpochBumps }
    if (!this.hasRedis || typeof this.redis.eval !== 'function') {
      return { ok: false, selfEpochBumps }
    }

    let allOk = true
    for (const { key: k, seqBefore, mergedExtra } of todo) {
      const extraArg = mergedExtra.length ? mergedExtra : null
      let keyOk = false
      for (let attempt = 0; attempt < 3; attempt += 1) {
        try {
          const ver = await this._readKeyVersionRaw(k, extraArg)
          if (!ver) break
          const targets = new Set([ver.rKey, this._redisKey(k)])
          const localTag = this._computeEpochTagLocal(k, extraArg)
          targets.add(localTag ? `${this.prefix}v:${localTag}:${k}` : this._redisKey(k))
          const rKeys = [...targets]
          const genKey = ver.versionKeys[0] || `${this.prefix}gen:${k}`
          const epochKeys = ver.versionKeys.slice(1)
          const expectedEpochs = ver.expectedVersions.slice(1)
          const invRes = await this.redis.eval(
            INVALIDATE_KEY_WITH_GEN_LUA,
            1 + rKeys.length + epochKeys.length,
            genKey,
            ...rKeys,
            ...epochKeys,
            String(KEY_GEN_TTL_MS),
            String(rKeys.length),
            ...expectedEpochs,
          )
          if (invRes == null) {
            this._recordRedisFailure()
            break
          }
          this._recordRedisSuccess()
          if (Number(invRes) >= 0) {
            keyOk = true
            break
          }
        } catch {
          this._recordRedisFailure()
          break
        }
      }
      if (!keyOk) {
        allOk = false
        continue
      }
      this.l1.delete(k)
      this._invalidationEpoch += 1
      selfEpochBumps += 1
      const cur = this._pendingKeyInvalidations.get(k)
      if (cur && cur.seq === seqBefore) {
        this._pendingKeyInvalidations.delete(k)
      } else if (cur) {
        allOk = false
      }
    }
    return { ok: allOk, selfEpochBumps }
  }

  async _flushPendingKeyInvalidations(keys, extraPrefixes = null) {
    return (await this._flushPendingKeyInvalidationsWithCount(keys, extraPrefixes)).ok
  }

  async _flushAllPendingInvalidations() {
    if (!this._isRedisConfigured() || !this.hasRedis) return
    const pendingPrefixes = []
    for (const [p, entry] of this._epochs) {
      if (entry?.pendingRedisBump) pendingPrefixes.push(p)
    }
    if (pendingPrefixes.length) {
      await this._flushPendingPrefixBumps(pendingPrefixes)
    }
    if (this._pendingKeyInvalidations.size > 0) {
      await this._flushPendingKeyInvalidations([...this._pendingKeyInvalidations.keys()])
    }
  }

  async _syncEpochsFromRedis(prefixes) {
    if (!this._isRedisConfigured()) return true
    if (!(await this._flushPendingPrefixBumps(prefixes))) return false
    if (!Array.isArray(prefixes) || !prefixes.length) return true
    const now = Date.now()
    const syncTtl = this.redisSubReady ? this._epochSyncTtlMs : 0
    const stale = []
    for (const p of prefixes) {
      const entry = this._epochs.get(p)
      if (!entry || syncTtl === 0 || now - entry.syncedAt >= syncTtl) {
        stale.push(p)
      }
    }
    if (!stale.length) return true
    if (!this.hasRedis) return false
    try {
      const invEpBefore = this._invalidationEpoch
      const rKeys = stale.map((p) => this._epochRedisKey(p))
      const vals = await this.redis.mget(...rKeys)
      this._recordRedisSuccess()
      if (!Array.isArray(vals) || vals.length !== stale.length) return false
      const fetchedAt = Date.now()
      const sameInvEpoch = this._invalidationEpoch === invEpBefore
      for (let i = 0; i < stale.length; i += 1) {
        const p = stale[i]
        const raw = vals[i]
        const ep = Math.max(0, Number.parseInt(String(raw ?? '0'), 10) || 0)
        this._mergeSyncedEpoch(p, ep, fetchedAt, sameInvEpoch)
      }
      return true
    } catch {
      this._recordRedisFailure()
      return false
    }
  }

  _computeEpochTagLocal(key, extraPrefixes = null) {
    const prefixes = this._effectiveKeyPrefixes(key, extraPrefixes)
    const active = []
    for (const p of prefixes) {
      const ep = this._epochs.get(p)?.epoch || 0
      if (ep > 0) active.push(`${p}=${ep}`)
    }
    if (!active.length) return ''
    return crypto.createHash('sha1').update(active.join('|')).digest('hex').slice(0, 10)
  }

  async _computeEpochTag(key, extraPrefixes = null) {
    const prefixes = this._effectiveKeyPrefixes(key, extraPrefixes)
    await this._syncEpochsFromRedis(prefixes)
    return this._computeEpochTagLocal(key, extraPrefixes)
  }

  /** Return the current Redis invalidation generation counter for `key` (`'0'` if unset/no-Redis, `null` on error). */
  async readKeyGen(key) {
    if (!this.hasRedis) return '0'
    try {
      const raw = await this.redis.get(`${this.prefix}gen:${key}`)
      this._recordRedisSuccess()
      if (raw == null) return '0'
      const parsed = Number.parseInt(String(raw), 10)
      return String(Number.isFinite(parsed) && parsed >= 0 ? parsed : 0)
    } catch {
      this._recordRedisFailure()
      return null
    }
  }

  /** Capture atomic per-key gen + prefix epochs + resolved L2 key via one MGET (returns `null` on error). */
  async readKeyVersion(key, extraPrefixes = null) {
    const prefixes = this._effectiveKeyPrefixes(key, extraPrefixes)
    if (!this.hasRedis) {
      if (this._isRedisConfigured() && this._hasPendingInvalidationFor(key, prefixes)) return null
      return { rKey: `${this.prefix}${key}`, versionKeys: [], expectedVersions: [] }
    }
    if (!(await this._flushPendingPrefixBumps(prefixes))) return null
    if (!(await this._flushPendingKeyInvalidations([key], extraPrefixes))) return null
    return this._readKeyVersionRaw(key, extraPrefixes)
  }

  async _readKeyVersionRaw(key, extraPrefixes = null) {
    if (!this.hasRedis) {
      return { rKey: `${this.prefix}${key}`, versionKeys: [], expectedVersions: [] }
    }
    try {
      const prefixes = this._effectiveKeyPrefixes(key, extraPrefixes)
      const invEpBefore = this._invalidationEpoch
      const versionKeys = [`${this.prefix}gen:${key}`, ...prefixes.map((p) => this._epochRedisKey(p))]
      const vals = await this.redis.mget(...versionKeys)
      this._recordRedisSuccess()
      if (!Array.isArray(vals) || vals.length !== versionKeys.length) return null
      const expectedVersions = vals.map((raw) => {
        const n = Number.parseInt(String(raw ?? '0'), 10)
        return String(Number.isFinite(n) && n >= 0 ? n : 0)
      })
      const fetchedAt = Date.now()
      const sameInvEpoch = this._invalidationEpoch === invEpBefore
      const active = []
      for (let i = 0; i < prefixes.length; i += 1) {
        const ep = Number.parseInt(expectedVersions[i + 1], 10) || 0
        this._mergeSyncedEpoch(prefixes[i], ep, fetchedAt, sameInvEpoch)
        if (ep > 0) active.push(`${prefixes[i]}=${ep}`)
      }
      const tag = active.length ? crypto.createHash('sha1').update(active.join('|')).digest('hex').slice(0, 10) : ''
      const rKey = tag ? `${this.prefix}v:${tag}:${key}` : `${this.prefix}${key}`
      return { rKey, versionKeys, expectedVersions }
    } catch {
      this._recordRedisFailure()
      return null
    }
  }

  /** Resolve the epoch-versioned Redis key, returning `null` if an epoch refresh fails. */
  async _resolveRedisKeyChecked(key, extraPrefixes = null) {
    const prefixes = this._effectiveKeyPrefixes(key, extraPrefixes)
    if (prefixes.length && !(await this._syncEpochsFromRedis(prefixes))) {
      return null
    }
    const tag = this._computeEpochTagLocal(key, extraPrefixes)
    return tag ? `${this.prefix}v:${tag}:${key}` : `${this.prefix}${key}`
  }

  /** Resolve the epoch-versioned Redis key for a logical cache key. */
  async resolveRedisKey(key, extraPrefixes = null) {
    const tag = await this._computeEpochTag(key, extraPrefixes)
    return tag ? `${this.prefix}v:${tag}:${key}` : `${this.prefix}${key}`
  }

  async _bumpPrefixEpochsWithStatus(prefixes) {
    const bumped = {}
    const uniquePrefixes = [...new Set(prefixes.filter(Boolean))]
    if (!uniquePrefixes.length) return { bumped, l2Ok: true }
    const redisConfigured = this._isRedisConfigured()
    const seqByPrefix = new Map()
    const optimistic = {}
    for (const p of uniquePrefixes) {
      const seq = this._markPrefixPendingLocal(p, redisConfigured)
      seqByPrefix.set(p, seq)
      optimistic[p] = this._epochs.get(p)?.speculativeEpoch || 1
    }
    if (!redisConfigured) return { bumped, l2Ok: true }
    if (!this.hasRedis) return { bumped, l2Ok: false }
    let l2Ok = false
    try {
      let succeeded = 0
      if (typeof this.redis.pipeline === 'function') {
        const invEpBefore = this._invalidationEpoch
        const pipe = this.redis.pipeline()
        for (const p of uniquePrefixes) pipe.incr(this._epochRedisKey(p))
        const results = await pipe.exec()
        const allFailed = Array.isArray(results) && results.length > 0 && results.every((entry) => Boolean(entry?.[0]))
        if (allFailed) {
          this._recordRedisFailure()
          return { bumped, l2Ok: false }
        }
        this._recordRedisSuccess()
        if (Array.isArray(results)) {
          const now = Date.now()
          const sameInvEpoch = this._invalidationEpoch === invEpBefore
          for (let i = 0; i < uniquePrefixes.length; i += 1) {
            const p = uniquePrefixes[i]
            const [err, val] = results[i] || []
            if (!err && val != null) {
              const ep = Math.max(1, Number(val) || optimistic[p])
              this._completePendingPrefixBump(p, ep, now, seqByPrefix.get(p), bumped, sameInvEpoch)
              succeeded += 1
            }
          }
        }
        l2Ok = succeeded === uniquePrefixes.length
      } else if (typeof this.redis.incr === 'function') {
        for (const p of uniquePrefixes) {
          const invEpBefore = this._invalidationEpoch
          const val = await this.redis.incr(this._epochRedisKey(p))
          const ep = Math.max(1, Number(val) || optimistic[p])
          const sameInvEpoch = this._invalidationEpoch === invEpBefore
          this._completePendingPrefixBump(p, ep, Date.now(), seqByPrefix.get(p), bumped, sameInvEpoch)
          succeeded += 1
        }
        this._recordRedisSuccess()
        l2Ok = succeeded === uniquePrefixes.length
      }
    } catch {
      this._recordRedisFailure()
      l2Ok = false
    }
    return { bumped, l2Ok }
  }

  async _bumpPrefixEpochs(prefixes) {
    const { bumped } = await this._bumpPrefixEpochsWithStatus(prefixes)
    return bumped
  }

  _applyJitter(ttlMs, jitterMs = 0, jitter = false) {
    const base = Math.max(0, Number(ttlMs) || 0)
    if (base <= 0) return 0
    if (jitter) {
      const ratio = typeof jitter === 'number' && Number.isFinite(jitter) ? Math.min(0.5, Math.max(0, jitter)) : 0.1
      if (ratio <= 0) return base
      const delta = Math.round((Math.random() * 2 - 1) * base * ratio)
      return Math.max(500, base + delta)
    }
    const j = Math.max(0, Math.min(Number(jitterMs) || 0, Math.floor(base * 0.5)))
    if (j <= 0) return base
    return Math.max(500, base - Math.floor(Math.random() * j))
  }

  getL1(key) {
    if (!this.enabled) return { hit: false, value: undefined }
    if (this._isKeyL2Skipped(key) || this._pendingKeyInvalidations.has(key)) {
      return { hit: false, value: undefined }
    }
    return this.l1.get(key)
  }

  isKeySkipped(key) {
    return this._isKeyL2Skipped(key) || this._hasPendingInvalidationFor(key, this._effectiveKeyPrefixes(key))
  }

  _recordL1KeyWrite(key) {
    this._l1KeyWriteSeqNext += 1
    const seq = this._l1KeyWriteSeqNext
    if (this._l1KeyWriteSeq.has(key)) {
      this._l1KeyWriteSeq.delete(key)
    }
    this._l1KeyWriteSeq.set(key, seq)
    while (this._l1KeyWriteSeq.size > this._maxL1KeyWriteSeqEntries) {
      const oldest = this._l1KeyWriteSeq.entries().next().value
      if (!oldest) break
      const [oldKey, oldSeq] = oldest
      this._l1KeyWriteSeq.delete(oldKey)
      if (oldSeq > this._l1KeyWriteSeqEvictedWatermark) {
        this._l1KeyWriteSeqEvictedWatermark = oldSeq
      }
    }
    return seq
  }

  _snapshotL1KeyWrite(key) {
    return {
      globalSeq: this._l1KeyWriteSeqNext,
      keySeq: this._l1KeyWriteSeq.get(key) || 0,
    }
  }

  _isL1KeyWriteUnchanged(key, snap) {
    if (!snap) return true
    const cur = this._l1KeyWriteSeq.get(key) || 0
    if (snap.keySeq !== 0) {
      return cur === snap.keySeq
    }
    return cur === 0 && this._l1KeyWriteSeqEvictedWatermark <= snap.globalSeq
  }

  _hasActiveSet(key) {
    return this._activeSetOwners.has(key) || (this._activeSetCounts.get(key) || 0) > 0
  }

  _incActiveSetCount(key) {
    this._activeSetCounts.set(key, (this._activeSetCounts.get(key) || 0) + 1)
  }

  _decActiveSetCount(key) {
    const cur = this._activeSetCounts.get(key) || 0
    if (cur <= 1) {
      this._activeSetCounts.delete(key)
    } else {
      this._activeSetCounts.set(key, cur - 1)
    }
  }

  _isWriteSuperseded(key, writeSeqSnap) {
    return this._hasActiveSet(key) || !this._isL1KeyWriteUnchanged(key, writeSeqSnap)
  }

  _removeOwnedL1(key, ownerSeq) {
    const removed = this.l1.deleteIfOwned(key, ownerSeq)
    if (this._activeSetOwners.get(key) === ownerSeq) {
      this._recordL1KeyWrite(key)
      this._activeSetOwners.delete(key)
    } else if (removed) {
      this._recordL1KeyWrite(key)
    }
    return removed
  }

  _setL1Owned(key, value, ttlMs, ownerSeq = null) {
    if (ownerSeq != null) {
      this._activeSetOwners.set(key, ownerSeq)
      this._recordL1KeyWrite(key)
      this.l1.set(key, value, ttlMs, Date.now(), ownerSeq)
      return ownerSeq
    }
    this._activeSetOwners.delete(key)
    this._l1WriteSeq += 1
    this._recordL1KeyWrite(key)
    this.l1.set(key, value, ttlMs, Date.now(), this._l1WriteSeq)
    return this._l1WriteSeq
  }

  async _deleteRedisIfValueEq(rKey, expectedRaw) {
    if (!rKey || expectedRaw == null || !this.hasRedis || typeof this.redis?.eval !== 'function') {
      return false
    }
    try {
      return Number(await this.redis.eval(RELEASE_LOCK_LUA, 1, rKey, expectedRaw)) === 1
    } catch {
      return false
    }
  }

  setL1(key, value, ttlMs = this.cacheConfig.defaultTtlMs, jitterMs = 0, jitter = false) {
    if (!this.enabled) return
    this._setL1Owned(key, value, this._applyJitter(ttlMs, jitterMs, jitter))
  }

  async _readL2WithPttl(rKey) {
    if (typeof this.redis.multi === 'function') {
      const tx = this.redis.multi()
      tx.get(rKey)
      tx.pttl(rKey)
      const results = await tx.exec()
      if (!Array.isArray(results) || results.length < 2) {
        throw new Error('redis multi exec failed')
      }
      const [getErr, raw] = results[0] || []
      const [pttlErr, pttl] = results[1] || []
      if (getErr) throw getErr
      return {
        raw: raw ?? null,
        pttl: !pttlErr && typeof pttl === 'number' && Number.isFinite(pttl) ? pttl : null,
      }
    }
    const raw = await this.redis.get(rKey)
    let pttl = null
    if (raw != null && typeof this.redis.pttl === 'function') {
      const p = await this.redis.pttl(rKey)
      if (typeof p === 'number' && Number.isFinite(p)) pttl = p
    }
    return { raw: raw ?? null, pttl }
  }

  async get(key, opts = {}) {
    return (await this._getDetailed(key, opts)).result
  }

  async _getDetailed(key, { useL2 = true, prefixes = null, maxL1TtlMs = null } = {}) {
    let epSnap = this._invalidationEpoch
    const missDetail = (superseded = false, writeSeq = null, invEpoch = epSnap) => ({
      result: { hit: false, value: undefined, tier: null },
      tier: null,
      rKey: null,
      raw: null,
      l1WriteSeq: null,
      writeSeq,
      invEpoch,
      superseded,
    })
    if (!this.enabled) return missDetail(false, null, null)
    const writeSeqSnap = this._snapshotL1KeyWrite(key)
    if (this._isKeyL2Skipped(key)) return missDetail(false, writeSeqSnap, epSnap)
    if (!this._pendingKeyInvalidations.has(key)) {
      const l1Res = this.l1.getWithSeq(key)
      if (l1Res.hit) {
        return {
          result: { hit: true, value: l1Res.value, tier: 'l1' },
          tier: 'l1',
          rKey: null,
          raw: null,
          l1WriteSeq: l1Res.writeSeq,
          writeSeq: writeSeqSnap,
          invEpoch: epSnap,
          superseded: this._hasActiveSet(key),
        }
      }
    }

    if (useL2 && this.hasRedis) {
      const keyPrefixes = this._effectiveKeyPrefixes(key, prefixes)
      if (!(await this._flushPendingPrefixBumps(keyPrefixes))) {
        return missDetail(
          this._isWriteSuperseded(key, writeSeqSnap) || this._invalidationEpoch !== epSnap,
          writeSeqSnap,
          this._invalidationEpoch,
        )
      }
      if (!(await this._flushPendingKeyInvalidations([key], prefixes))) {
        return missDetail(
          this._isWriteSuperseded(key, writeSeqSnap) || this._invalidationEpoch !== epSnap,
          writeSeqSnap,
          this._invalidationEpoch,
        )
      }
      if (this._isKeyL2Skipped(key) || this._pendingKeyInvalidations.has(key)) {
        return missDetail(
          this._isWriteSuperseded(key, writeSeqSnap) || this._invalidationEpoch !== epSnap,
          writeSeqSnap,
          this._invalidationEpoch,
        )
      }
      const epBefore = this._invalidationEpoch
      epSnap = epBefore
      let rKey = null
      try {
        rKey = await this._resolveRedisKeyChecked(key, prefixes)
        if (
          !rKey ||
          !this.hasRedis ||
          this._invalidationEpoch !== epBefore ||
          this._isKeyL2Skipped(key) ||
          this._pendingKeyInvalidations.has(key)
        ) {
          return missDetail(
            this._isWriteSuperseded(key, writeSeqSnap) || this._invalidationEpoch !== epBefore,
            writeSeqSnap,
            epBefore,
          )
        }
        const { raw, pttl } = await this._readL2WithPttl(rKey)
        this._recordRedisSuccess()
        if (
          this._invalidationEpoch !== epBefore ||
          this._isKeyL2Skipped(key) ||
          this._pendingKeyInvalidations.has(key)
        ) {
          return missDetail(
            this._isWriteSuperseded(key, writeSeqSnap) || this._invalidationEpoch !== epBefore,
            writeSeqSnap,
            epBefore,
          )
        }
        if (raw != null) {
          let parsed
          try {
            parsed = JSON.parse(raw)
          } catch {
            // Active self-heal on corrupted JSON in Redis (conditional on current value & no newer write)
            this.l2Errors += 1
            const canHeal = !this._isWriteSuperseded(key, writeSeqSnap)
            let healDeleted = false
            if (canHeal) {
              healDeleted = await this._deleteRedisIfValueEq(rKey, raw)
            }
            const supersededAfterHeal =
              !canHeal ||
              !healDeleted ||
              this._isWriteSuperseded(key, writeSeqSnap) ||
              this._invalidationEpoch !== epBefore
            return missDetail(supersededAfterHeal, writeSeqSnap, epBefore)
          }
          this.l2Hits += 1
          const cap = Math.max(500, Number(maxL1TtlMs) || Math.min(this.cacheConfig.defaultTtlMs, 30_000))
          const canBackfill = !this._isWriteSuperseded(key, writeSeqSnap)
          let l1WriteSeq = null
          let detailWriteSeq = writeSeqSnap
          if (canBackfill) {
            if (pttl != null && pttl > 0) {
              l1WriteSeq = this._setL1Owned(key, parsed, Math.min(pttl, cap))
            } else if (pttl === -1) {
              l1WriteSeq = this._setL1Owned(key, parsed, cap)
            }
            if (l1WriteSeq != null) {
              detailWriteSeq = this._snapshotL1KeyWrite(key)
            }
          }
          return {
            result: { hit: true, value: parsed, tier: 'l2', pttlMs: pttl != null && pttl > 0 ? pttl : null },
            tier: 'l2',
            rKey,
            raw,
            l1WriteSeq,
            writeSeq: detailWriteSeq,
            invEpoch: epBefore,
            superseded: !canBackfill,
          }
        }
        this.l2Misses += 1
      } catch {
        this._recordRedisFailure()
      }
    }
    return missDetail(
      this._isWriteSuperseded(key, writeSeqSnap) || this._invalidationEpoch !== epSnap,
      writeSeqSnap,
      epSnap,
    )
  }

  async set(
    key,
    value,
    {
      ttlMs = this.cacheConfig.defaultTtlMs,
      l1TtlMs = null,
      jitterMs = 0,
      jitter = false,
      useL2 = true,
      prefixes = null,
      expectedGen = null,
      expectedVersion = null,
      expectedInvalidationEpoch = null,
      expectedWriteSeq = null,
      onlyIfAbsent = false,
    } = {},
  ) {
    if (!this.enabled) return false
    const effectiveTtl = this._applyJitter(ttlMs, jitterMs, jitter)
    const effectiveL1Ttl =
      l1TtlMs != null
        ? Math.min(effectiveTtl > 0 ? effectiveTtl : Infinity, this._applyJitter(l1TtlMs, 0, jitter))
        : effectiveTtl
    const isGuarded =
      expectedVersion != null ||
      expectedGen != null ||
      expectedInvalidationEpoch != null ||
      expectedWriteSeq != null ||
      onlyIfAbsent
    const invEp = expectedInvalidationEpoch != null ? expectedInvalidationEpoch : this._invalidationEpoch
    const keyPrefixes = this._effectiveKeyPrefixes(key, prefixes)
    const absentBlocked = () => onlyIfAbsent && this.l1.hasLive(key)
    const writeSeqBlocked = () =>
      expectedWriteSeq != null && (this._hasActiveSet(key) || !this._isL1KeyWriteUnchanged(key, expectedWriteSeq))

    if (!isGuarded) {
      const epStart = this._invalidationEpoch
      if (this._isKeyL2Skipped(key)) return false
      this._l1WriteSeq += 1
      const mySeq = this._l1WriteSeq
      const isRedisBacked = Boolean(useL2 && this.hasRedis && effectiveTtl > 0)
      if (isRedisBacked) {
        // Defer L1 publish until Redis CAS succeeds so losing replicas never expose uncommitted values
        this._activeSetOwners.set(key, mySeq)
        this._recordL1KeyWrite(key)
      } else {
        this._setL1Owned(key, value, effectiveL1Ttl, mySeq)
      }
      const isStillOwner = () => this._activeSetOwners.get(key) === mySeq
      let expectedEp = epStart
      let evalAttempted = false
      this._incActiveSetCount(key)
      try {
        if (isRedisBacked) {
          const encoded = JSON.stringify(value)
          const prefRes = await this._flushPendingPrefixBumpsWithCount(keyPrefixes)
          let totalBumps = prefRes.selfEpochBumps
          expectedEp = epStart + totalBumps
          if (!isStillOwner()) {
            return false
          }
          if (!prefRes.ok) {
            if (
              this._invalidationEpoch !== expectedEp ||
              this._isKeyL2Skipped(key) ||
              this._hasPendingInvalidationFor(key, keyPrefixes)
            ) {
              this._removeOwnedL1(key, mySeq)
            }
            return false
          }
          const keyRes = await this._flushPendingKeyInvalidationsWithCount([key], prefixes)
          totalBumps += keyRes.selfEpochBumps
          expectedEp = epStart + totalBumps
          if (
            !isStillOwner() ||
            !keyRes.ok ||
            this._invalidationEpoch !== expectedEp ||
            this._isKeyL2Skipped(key) ||
            this._hasPendingInvalidationFor(key, keyPrefixes)
          ) {
            this._removeOwnedL1(key, mySeq)
            return false
          }
          if (typeof this.redis.eval !== 'function') {
            this._removeOwnedL1(key, mySeq)
            return false
          }
          const ver = await this._readKeyVersionRaw(key, prefixes)
          if (!ver || !this.hasRedis) {
            if (
              !isStillOwner() ||
              this._invalidationEpoch !== expectedEp ||
              this._isKeyL2Skipped(key) ||
              this._hasPendingInvalidationFor(key, keyPrefixes)
            ) {
              this._removeOwnedL1(key, mySeq)
            }
            return false
          }
          if (
            !isStillOwner() ||
            this._invalidationEpoch !== expectedEp ||
            this._isKeyL2Skipped(key) ||
            this._hasPendingInvalidationFor(key, keyPrefixes)
          ) {
            this._removeOwnedL1(key, mySeq)
            return false
          }
          evalAttempted = true
          const res = await this.redis.eval(
            SET_IF_GEN_LUA,
            1 + ver.versionKeys.length,
            ver.rKey,
            ...ver.versionKeys,
            encoded,
            effectiveTtl,
            ...ver.expectedVersions,
            KEY_GEN_TTL_MS,
          )
          this._recordRedisSuccess()
          if (Number(res) !== 1) {
            this._removeOwnedL1(key, mySeq)
            return false
          }
          if (
            this._invalidationEpoch !== expectedEp ||
            this._isKeyL2Skipped(key) ||
            this._hasPendingInvalidationFor(key, keyPrefixes)
          ) {
            this._removeOwnedL1(key, mySeq)
            this.l1.deleteIfOlderThan(key, mySeq)
            this._recordL1KeyWrite(key)
            return false
          }
          if (isStillOwner()) {
            this._setL1Owned(key, value, effectiveL1Ttl, mySeq)
          } else {
            this.l1.deleteIfOlderThan(key, mySeq)
            this._recordL1KeyWrite(key)
          }
          return true
        }
        if (useL2 && !this.hasRedis && this._isRedisConfigured() && effectiveTtl > 0) {
          if (
            !isStillOwner() ||
            this._invalidationEpoch !== expectedEp ||
            this._isKeyL2Skipped(key) ||
            this._hasPendingInvalidationFor(key, keyPrefixes)
          ) {
            this._removeOwnedL1(key, mySeq)
            return false
          }
        }
        return true
      } catch {
        this._recordRedisFailure()
        if (evalAttempted) {
          this._removeOwnedL1(key, mySeq)
          this.l1.deleteIfOlderThan(key, mySeq)
          this._recordL1KeyWrite(key)
        } else if (
          this._invalidationEpoch !== expectedEp ||
          this._isKeyL2Skipped(key) ||
          this._hasPendingInvalidationFor(key, keyPrefixes)
        ) {
          this._removeOwnedL1(key, mySeq)
        }
        return false
      } finally {
        this._decActiveSetCount(key)
        if (this._activeSetOwners.get(key) === mySeq) {
          this._recordL1KeyWrite(key)
          this._activeSetOwners.delete(key)
        }
      }
    }

    if (
      this._invalidationEpoch !== invEp ||
      this._hasPendingInvalidationFor(key, keyPrefixes) ||
      absentBlocked() ||
      writeSeqBlocked()
    ) {
      return false
    }
    if (useL2 && this.hasRedis && effectiveTtl > 0) {
      if (typeof this.redis.eval !== 'function') {
        return false
      }
      const versionKeys = expectedVersion
        ? expectedVersion.versionKeys
        : expectedGen != null
          ? [`${this.prefix}gen:${key}`]
          : []
      const expectedVals = expectedVersion
        ? expectedVersion.expectedVersions
        : expectedGen != null
          ? [String(expectedGen)]
          : []
      if (
        !Array.isArray(versionKeys) ||
        versionKeys.length === 0 ||
        !Array.isArray(expectedVals) ||
        expectedVals.length !== versionKeys.length
      ) {
        return false
      }
      let guardedSeq = null
      let guardedEvalAttempted = false
      try {
        const encoded = JSON.stringify(value)
        const rKey = expectedVersion ? expectedVersion.rKey : await this._resolveRedisKeyChecked(key, prefixes)
        if (
          !rKey ||
          !this.hasRedis ||
          this._invalidationEpoch !== invEp ||
          this._hasPendingInvalidationFor(key, keyPrefixes) ||
          absentBlocked() ||
          writeSeqBlocked()
        ) {
          return false
        }
        guardedSeq = ++this._l1WriteSeq
        guardedEvalAttempted = true
        const setScript = onlyIfAbsent ? SET_IF_GEN_NX_LUA : SET_IF_GEN_LUA
        const res = await this.redis.eval(
          setScript,
          1 + versionKeys.length,
          rKey,
          ...versionKeys,
          encoded,
          effectiveTtl,
          ...expectedVals,
          KEY_GEN_TTL_MS,
        )
        this._recordRedisSuccess()
        if (Number(res) !== 1) {
          return false
        }
        if (
          this._invalidationEpoch !== invEp ||
          this._hasPendingInvalidationFor(key, keyPrefixes) ||
          absentBlocked() ||
          writeSeqBlocked()
        ) {
          this.l1.deleteIfOlderThan(key, guardedSeq)
          this._recordL1KeyWrite(key)
          return false
        }
        this._l2SkipKeysUntil.delete(key)
        this._setL1Owned(key, value, effectiveL1Ttl)
        return true
      } catch {
        this._recordRedisFailure()
        if (guardedEvalAttempted && guardedSeq != null) {
          this.l1.deleteIfOlderThan(key, guardedSeq)
          this._recordL1KeyWrite(key)
        }
        return false
      }
    }
    if (
      this._invalidationEpoch !== invEp ||
      this._isKeyL2Skipped(key) ||
      this._hasPendingInvalidationFor(key, keyPrefixes) ||
      absentBlocked() ||
      writeSeqBlocked()
    ) {
      return false
    }
    this._setL1Owned(key, value, effectiveL1Ttl)
    return true
  }

  /**
   * Read-through with singleflight coalescing across concurrent callers.
   */
  async getOrLoad(key, loader, opts = {}) {
    if (!this.enabled) return loader()
    const isSuperseded = (d) =>
      Boolean(
        d &&
          (d.superseded ||
            (d.writeSeq != null && this._isWriteSuperseded(key, d.writeSeq)) ||
            (d.invEpoch != null && d.invEpoch !== this._invalidationEpoch)),
      )
    let detail = await this._getDetailed(key, opts)
    if (isSuperseded(detail)) {
      detail = await this._getDetailed(key, opts)
    }
    if (detail.result.hit) return detail.result.value
    if (isSuperseded(detail)) return loader()

    const existing = this.inflight.get(key)
    if (existing) {
      this.singleflightCoalesced += 1
      return existing.promise
    }

    const readWriteSeq = detail.writeSeq || this._snapshotL1KeyWrite(key)
    const token = { invalidated: false, promise: null }
    const promise = (async () => {
      const useL2 = opts.useL2 !== false
      const verBefore = useL2 && this.hasRedis ? await this.readKeyVersion(key, opts.prefixes ?? null) : null
      const invEpBefore = this._invalidationEpoch
      const value = await loader()
      if (!token.invalidated && (value !== undefined || opts.cacheUndefined)) {
        await this.set(key, value, {
          ...opts,
          expectedVersion: verBefore,
          expectedInvalidationEpoch: invEpBefore,
          expectedWriteSeq: readWriteSeq,
          onlyIfAbsent: !this._isKeyL2Skipped(key),
        })
      }
      return value
    })().finally(() => {
      if (this.inflight.get(key) === token) this.inflight.delete(key)
    })

    token.promise = promise
    this.inflight.set(key, token)
    return promise
  }

  /**
   * Stale-While-Revalidate cache read-through (sub2api pattern).
   *
   * Stores `{ v, ts }` in L1+L2:
   * - Within `freshTtlMs`: returns immediately with zero refresh.
   * - Between `freshTtlMs` and hard `ttlMs`: returns stale value immediately and
   *   triggers at most 1 singleflight background refresh.
   * - Beyond `ttlMs` or corrupted payload: deletes bad entry and loads synchronously
   *   with singleflight coalescing.
   */
  async getOrSetSWR(
    key,
    loader,
    {
      freshTtlMs = null,
      ttlMs = this.cacheConfig.defaultTtlMs,
      prefixes = null,
      jitter = true,
      useL2 = true,
      maxL1TtlMs = null,
      bypass = false,
      cacheUndefined = false,
      withMeta = false,
      now = Date.now(),
      staleBefore = null,
    } = {},
  ) {
    if (!this.enabled) {
      const value = await loader()
      return withMeta ? { value, etag: computeEtag(value), cacheStatus: 'bypass' } : value
    }
    const hardTtl = Math.max(1_000, Number(ttlMs) || this.cacheConfig.defaultTtlMs)
    const freshWindow = Math.min(hardTtl, Math.max(250, Number(freshTtlMs) || Math.floor(hardTtl / 2)))
    const l1Cap = maxL1TtlMs != null ? maxL1TtlMs : hardTtl
    const envelopeOf = (val) =>
      withMeta ? { v: val, ts: Date.now(), etag: computeEtag(val) } : { v: val, ts: Date.now() }
    const etagOf = (env) => {
      if (typeof env.etag === 'string' && env.etag) return env.etag
      const tag = computeEtag(env.v)
      env.etag = tag
      return tag
    }

    let skipCacheWrite = false
    let onlyIfAbsent = !bypass && !this._isKeyL2Skipped(key)
    let readWriteSeq = null
    const isSuperseded = (d) =>
      Boolean(
        d &&
          (d.superseded ||
            (d.writeSeq != null && this._isWriteSuperseded(key, d.writeSeq)) ||
            (d.invEpoch != null && d.invEpoch !== this._invalidationEpoch)),
      )

    if (!bypass) {
      let detail = await this._getDetailed(key, { useL2, prefixes, maxL1TtlMs: l1Cap })
      let cached = detail.result
      let shouldReread = isSuperseded(detail)
      readWriteSeq = detail.writeSeq
      if (!shouldReread && cached.hit) {
        const env = cached.value
        const validEnvelope = env && typeof env === 'object' && 'v' in env && typeof env.ts === 'number'
        if (!validEnvelope) {
          const l1EvictedOrAbsent = detail.l1WriteSeq != null ? this._removeOwnedL1(key, detail.l1WriteSeq) : true
          const postRemoveWriteSeq =
            detail.l1WriteSeq != null && l1EvictedOrAbsent ? this._snapshotL1KeyWrite(key) : detail.writeSeq
          let l2EvictedOrUnused = true
          if (detail.rKey && detail.raw != null) {
            l2EvictedOrUnused = await this._deleteRedisIfValueEq(detail.rKey, detail.raw)
          } else if (useL2 && this.hasRedis) {
            const expectedRaw = JSON.stringify(env)
            if (expectedRaw !== undefined) {
              const rKey = await this._resolveRedisKeyChecked(key, prefixes).catch(() => null)
              l2EvictedOrUnused = rKey ? await this._deleteRedisIfValueEq(rKey, expectedRaw) : false
            }
          }
          if (
            !l1EvictedOrAbsent ||
            !l2EvictedOrUnused ||
            (postRemoveWriteSeq != null && this._isWriteSuperseded(key, postRemoveWriteSeq)) ||
            (detail.invEpoch != null && detail.invEpoch !== this._invalidationEpoch)
          ) {
            shouldReread = true
          } else {
            cached = { hit: false, value: undefined, tier: null }
            readWriteSeq = postRemoveWriteSeq
          }
        }
      }

      if (shouldReread) {
        detail = await this._getDetailed(key, { useL2, prefixes, maxL1TtlMs: l1Cap })
        cached = detail.result
        readWriteSeq = detail.writeSeq
        const stillSuperseded = isSuperseded(detail)
        if (cached.hit) {
          const env = cached.value
          const validEnvelope = env && typeof env === 'object' && 'v' in env && typeof env.ts === 'number'
          if (!validEnvelope) {
            cached = { hit: false, value: undefined, tier: null }
            skipCacheWrite = true
          } else if (stillSuperseded) {
            skipCacheWrite = true
          }
        } else if (stillSuperseded) {
          skipCacheWrite = true
        }
        onlyIfAbsent = !this._isKeyL2Skipped(key)
      }

      if (cached.hit) {
        const env = cached.value
        const age = Math.max(0, now - env.ts)
        // `staleBefore`: an envelope written before a soft mark is never fresh, however young.
        const markedStale = staleBefore != null && env.ts <= staleBefore
        if (age <= freshWindow && !markedStale) {
          return withMeta ? { value: env.v, etag: etagOf(env), cacheStatus: 'hit' } : env.v
        }
        if (age <= hardTtl) {
          this.swrStaleHits += 1
          if (!skipCacheWrite && !this.swrRefreshing.has(key)) {
            this.swrRefreshes += 1
            const bgWriteSeqBefore = readWriteSeq ?? this._snapshotL1KeyWrite(key)
            const bgToken = { invalidated: false, promise: null }
            const bg = (async () => {
              const verBefore = useL2 && this.hasRedis ? await this.readKeyVersion(key, prefixes) : null
              const invEpBefore = this._invalidationEpoch
              const freshVal = await loader()
              if (!bgToken.invalidated && (freshVal !== undefined || cacheUndefined)) {
                await this.set(key, envelopeOf(freshVal), {
                  ttlMs: hardTtl,
                  l1TtlMs: l1Cap,
                  jitter,
                  useL2,
                  prefixes,
                  expectedVersion: verBefore,
                  expectedInvalidationEpoch: invEpBefore,
                  expectedWriteSeq: bgWriteSeqBefore,
                })
              }
            })()
              .catch(() => {})
              .finally(() => {
                if (this.swrRefreshing.get(key) === bgToken) this.swrRefreshing.delete(key)
              })
            bgToken.promise = bg
            this.swrRefreshing.set(key, bgToken)
          }
          return withMeta ? { value: env.v, etag: etagOf(env), cacheStatus: 'stale' } : env.v
        }
        onlyIfAbsent = false
      }

      if (skipCacheWrite) {
        const value = await loader()
        return withMeta ? { value, etag: computeEtag(value), cacheStatus: bypass ? 'bypass' : 'miss' } : value
      }

      const existing = this.inflight.get(key)
      if (existing) {
        this.singleflightCoalesced += 1
        if (!withMeta) return existing.promise
        const value = await existing.promise
        const etag = existing.etag || (existing.etag = computeEtag(value))
        return { value, etag, cacheStatus: 'hit' }
      }
    } else {
      const prev = this.inflight.get(key)
      if (prev) prev.invalidated = true
      const bg = this.swrRefreshing.get(key)
      if (bg) bg.invalidated = true
      readWriteSeq = this._snapshotL1KeyWrite(key)
    }

    const writeSeqBefore = readWriteSeq ?? this._snapshotL1KeyWrite(key)
    const token = { invalidated: false, promise: null, etag: null }
    const promise = (async () => {
      const verBefore = useL2 && this.hasRedis ? await this.readKeyVersion(key, prefixes) : null
      const invEpBefore = this._invalidationEpoch
      const value = await loader()
      const env = envelopeOf(value)
      if (env.etag) token.etag = env.etag
      if (!token.invalidated && (value !== undefined || cacheUndefined)) {
        await this.set(key, env, {
          ttlMs: hardTtl,
          l1TtlMs: l1Cap,
          jitter,
          useL2,
          prefixes,
          expectedVersion: verBefore,
          expectedInvalidationEpoch: invEpBefore,
          expectedWriteSeq: writeSeqBefore,
          onlyIfAbsent,
        })
      }
      return value
    })().finally(() => {
      if (this.inflight.get(key) === token) this.inflight.delete(key)
    })

    token.promise = promise
    this.inflight.set(key, token)
    if (!withMeta) return promise
    const value = await promise
    return {
      value,
      etag: token.etag || (token.etag = computeEtag(value)),
      cacheStatus: bypass ? 'bypass' : 'miss',
    }
  }

  /** Delete keys and/or prefixes locally + in Redis (via O(1) namespace epoch + per-key generation) + broadcast cross-instance invalidation. */
  async invalidate({
    keys = [],
    prefixes = [],
    extraPrefixes = null,
    broadcast = true,
    bypassL2Keys = [],
    bypassAllL2 = false,
    committedBillingOps = [],
  } = {}) {
    const cleanKeys = keys.filter(Boolean).map(String)
    const cleanPrefixes = prefixes.filter(Boolean).map(String)
    const cleanExtraPrefixes = Array.isArray(extraPrefixes) ? extraPrefixes.filter(Boolean).map(String) : []
    const cleanBypassSeed = Array.isArray(bypassL2Keys) ? bypassL2Keys.filter(Boolean).map(String) : []
    const cleanOps = Array.isArray(committedBillingOps) ? committedBillingOps : []
    for (const k of [...cleanKeys, ...cleanBypassSeed]) this.l1.delete(k)
    for (const p of cleanPrefixes) this.l1.deleteByPrefix(p)
    if (bypassAllL2) this.l1.deleteByPrefix('apikey:')
    this._markInflightInvalidated(
      [...cleanKeys, ...cleanBypassSeed],
      bypassAllL2 ? [...cleanPrefixes, 'apikey:'] : cleanPrefixes,
    )
    this._invalidationEpoch += 1
    this.invalidations += 1

    const keyEpochPrefixes =
      cleanExtraPrefixes.length || cleanPrefixes.length ? [...new Set([...cleanExtraPrefixes, ...cleanPrefixes])] : null
    const preBumpByKey = new Map()
    if (this.hasRedis && cleanKeys.length && cleanPrefixes.length) {
      try {
        for (const k of cleanKeys) {
          const s = new Set()
          s.add(await this.resolveRedisKey(k, keyEpochPrefixes))
          s.add(await this.resolveRedisKey(k))
          preBumpByKey.set(k, s)
        }
      } catch {}
    }

    const { bumped: bumpedEpochs, l2Ok: prefixL2Ok } = await this._bumpPrefixEpochsWithStatus(cleanPrefixes)
    const failedL2Keys = new Set(cleanBypassSeed)
    let effectiveBypassAllL2 = Boolean(bypassAllL2) || (cleanPrefixes.length > 0 && !prefixL2Ok)
    const seqBeforeByKey = new Map()
    for (const k of cleanKeys) {
      const existing = this._pendingKeyInvalidations.get(k)
      if (existing) seqBeforeByKey.set(k, existing.seq)
    }

    if (this.hasRedis && cleanKeys.length) {
      for (const k of cleanKeys) {
        try {
          if (typeof this.redis.eval === 'function') {
            const keyAllPrefixes = this._effectiveKeyPrefixes(k, keyEpochPrefixes)
            if (keyAllPrefixes.length && !(await this._flushPendingPrefixBumps(keyAllPrefixes))) {
              failedL2Keys.add(k)
              continue
            }
            let keyOk = false
            for (let attempt = 0; attempt < 3; attempt += 1) {
              const ver = await this._readKeyVersionRaw(k, keyEpochPrefixes)
              if (!ver) break
              const targets = new Set(preBumpByKey.get(k) || [])
              targets.add(ver.rKey)
              targets.add(this._redisKey(k))
              if (keyEpochPrefixes) {
                const defaultTag = this._computeEpochTagLocal(k, null)
                targets.add(defaultTag ? `${this.prefix}v:${defaultTag}:${k}` : this._redisKey(k))
              }
              const rKeys = [...targets]
              const genKey = ver.versionKeys[0] || `${this.prefix}gen:${k}`
              const epochKeys = ver.versionKeys.slice(1)
              const expectedEpochs = ver.expectedVersions.slice(1)
              const invRes = await this.redis.eval(
                INVALIDATE_KEY_WITH_GEN_LUA,
                1 + rKeys.length + epochKeys.length,
                genKey,
                ...rKeys,
                ...epochKeys,
                String(KEY_GEN_TTL_MS),
                String(rKeys.length),
                ...expectedEpochs,
              )
              if (invRes == null) {
                this._recordRedisFailure()
                break
              }
              this._recordRedisSuccess()
              if (Number(invRes) >= 0) {
                keyOk = true
                break
              }
            }
            if (!keyOk) failedL2Keys.add(k)
          } else {
            const targets = new Set(preBumpByKey.get(k) || [])
            targets.add(this._redisKey(k))
            targets.add(await this.resolveRedisKey(k, keyEpochPrefixes))
            if (keyEpochPrefixes) {
              targets.add(await this.resolveRedisKey(k))
            }
            await this.redis.del(...targets)
            this._recordRedisSuccess()
          }
        } catch {
          this._recordRedisFailure()
          failedL2Keys.add(k)
        }
      }
    } else if (!this.hasRedis && (this.redis || this.redisConfig?.enabled) && cleanKeys.length) {
      for (const k of cleanKeys) failedL2Keys.add(k)
    }

    // Re-evict L1 after Redis DEL to close the L2->L1 backfill race during DEL await.
    this._invalidationEpoch += 1
    for (const k of cleanKeys) this.l1.delete(k)
    for (const p of cleanPrefixes) this.l1.deleteByPrefix(p)
    if (effectiveBypassAllL2) this.l1.deleteByPrefix('apikey:')

    const finalBypassKeys = [...failedL2Keys]
    const now = Date.now()
    for (const k of cleanKeys) {
      if (!failedL2Keys.has(k)) {
        this._l2SkipKeysUntil.delete(k)
        const sb = seqBeforeByKey.get(k)
        if (sb != null && this._pendingKeyInvalidations.get(k)?.seq === sb) {
          this._pendingKeyInvalidations.delete(k)
        }
      }
    }
    for (const k of finalBypassKeys) {
      this._markKeyL2Skipped(k, now)
      if (this._isRedisConfigured()) {
        this._markKeyInvalidationPending(k, keyEpochPrefixes)
      }
    }
    if (effectiveBypassAllL2 && this._isRedisConfigured()) {
      if (cleanPrefixes.length === 0) {
        this._markGlobalBypass(now)
      } else if (bypassAllL2) {
        for (const p of cleanPrefixes) {
          if (!this._epochs.get(p)?.pendingRedisBump) {
            this._markPrefixPendingLocal(p, true)
          }
        }
      }
    }
    const event = {
      origin: this.instanceId,
      keys: cleanKeys,
      prefixes: cleanPrefixes,
      ...(Object.keys(bumpedEpochs).length ? { epochs: bumpedEpochs } : {}),
      ...(finalBypassKeys.length ? { bypass_l2_keys: finalBypassKeys } : {}),
      ...(effectiveBypassAllL2 ? { bypass_all_l2: true } : {}),
      ...(cleanOps.length ? { committed_billing_ops: cleanOps } : {}),
    }

    for (const listener of this.invalidationListeners) {
      try {
        listener(event)
      } catch {}
    }

    const hasPayloadContent =
      cleanKeys.length || cleanPrefixes.length || finalBypassKeys.length || effectiveBypassAllL2 || cleanOps.length
    if (broadcast && this._enablePubSub && hasPayloadContent) {
      const msg = JSON.stringify(event)
      let publishedRedis = false
      if (this.hasRedis) {
        try {
          await this.redis.publish(`${this.prefix}invalidation`, msg)
          this._recordRedisSuccess()
          publishedRedis = true
        } catch {
          this._recordRedisFailure()
        }
      }
      if (this.pgPool && (!publishedRedis || finalBypassKeys.length > 0 || effectiveBypassAllL2)) {
        let pgMsg = msg.length < 7_500 ? msg : null
        if (!pgMsg && cleanOps.length) {
          pgMsg = JSON.stringify({ ...event, committed_billing_ops: undefined })
          if (pgMsg.length >= 7_500) pgMsg = null
        }
        if (!pgMsg) {
          const compact = JSON.stringify({
            origin: this.instanceId,
            keys: [],
            prefixes: cleanPrefixes.length ? cleanPrefixes : ['apikey:', 'apikey:auth:'],
            ...(effectiveBypassAllL2 || finalBypassKeys.length ? { bypass_all_l2: true } : {}),
          })
          if (compact.length < 7_500) pgMsg = compact
        }
        if (pgMsg) {
          this.pgPool.query('SELECT pg_notify($1, $2)', [NOTIFY_CHANNEL, pgMsg]).catch(() => {})
        }
      }
    }
    return { l2Ok: finalBypassKeys.length === 0 && !effectiveBypassAllL2 }
  }

  /** Safe Redis pipeline helper (Fail-Open: returns null when Redis is unavailable or errors). */
  async execPipeline(buildFn) {
    if (!this.hasRedis || typeof buildFn !== 'function') return null
    try {
      const pipe = this.redis.pipeline()
      buildFn(pipe, (k) => this._redisKey(k))
      const res = await pipe.exec()
      const allFailed =
        Array.isArray(res) &&
        res.length > 0 &&
        res.every((entry) => entry?.[0] && !/NOSCRIPT/i.test(String(entry[0]?.message || entry[0])))
      if (allFailed) this._recordRedisFailure()
      else this._recordRedisSuccess()
      return res
    } catch {
      this._recordRedisFailure()
      return null
    }
  }

  /** Safe batched L2 MGET for logical keys with epoch resolution (Fail-Open: returns null if Redis unavailable). */
  async mget(keys, { prefixes = null } = {}) {
    if (!this.enabled || !this.hasRedis || !Array.isArray(keys) || !keys.length) return null
    const writeSeqSnaps = keys.map((k) => this._snapshotL1KeyWrite(k))
    try {
      const allPrefixes = [...new Set(keys.flatMap((k) => this._effectiveKeyPrefixes(k, prefixes)))]
      if (allPrefixes.length && !(await this._flushPendingPrefixBumps(allPrefixes))) return null
      if (!(await this._flushPendingKeyInvalidations(keys, prefixes))) return null
      if (!this.hasRedis) return null
      const epBefore = this._invalidationEpoch
      const rKeys = await Promise.all(keys.map((k) => this._resolveRedisKeyChecked(k, prefixes)))
      if (rKeys.some((rk) => !rk) || !this.hasRedis || this._invalidationEpoch !== epBefore) return null
      const rawList = await this.redis.mget(...rKeys)
      this._recordRedisSuccess()
      if (!Array.isArray(rawList) || this._invalidationEpoch !== epBefore) {
        return null
      }
      const heals = []
      const parsedList = rawList.map((raw, idx) => {
        const key = keys[idx]
        if (
          raw == null ||
          this._isKeyL2Skipped(key) ||
          this._pendingKeyInvalidations.has(key) ||
          this._isWriteSuperseded(key, writeSeqSnaps[idx])
        ) {
          return null
        }
        try {
          return JSON.parse(raw)
        } catch {
          this.l2Errors += 1
          const canHeal = !this._isWriteSuperseded(key, writeSeqSnaps[idx])
          if (canHeal) {
            heals.push(this._deleteRedisIfValueEq(rKeys[idx], raw))
          }
          return null
        }
      })
      if (heals.length) {
        await Promise.all(heals)
        if (!this.hasRedis || this._invalidationEpoch !== epBefore) {
          return null
        }
        for (let idx = 0; idx < parsedList.length; idx += 1) {
          const key = keys[idx]
          if (
            parsedList[idx] != null &&
            (this._isKeyL2Skipped(key) ||
              this._pendingKeyInvalidations.has(key) ||
              this._isWriteSuperseded(key, writeSeqSnaps[idx]))
          ) {
            parsedList[idx] = null
          }
        }
      }
      return parsedList
    } catch {
      this._recordRedisFailure()
      return null
    }
  }

  /** Safe raw string GET on prefixed key (no epoch versioning, Fail-Open). */
  async getRaw(key) {
    if (!this.hasRedis) return null
    try {
      const val = await this.redis.get(this._redisKey(key))
      this._recordRedisSuccess()
      return val
    } catch {
      this._recordRedisFailure()
      return null
    }
  }

  /** Safe raw string SET on prefixed key with optional PX TTL (no epoch versioning, Fail-Open). */
  async setRaw(key, value, ttlMs = 0) {
    if (!this.hasRedis) return false
    try {
      const rKey = this._redisKey(key)
      if (ttlMs > 0) {
        await this.redis.set(rKey, String(value), 'PX', Math.max(1, Math.floor(ttlMs)))
      } else {
        await this.redis.set(rKey, String(value))
      }
      this._recordRedisSuccess()
      return true
    } catch {
      this._recordRedisFailure()
      return false
    }
  }

  /** Safe raw DEL on prefixed keys (no epoch versioning, Fail-Open). */
  async delRaw(keys) {
    if (!this.hasRedis) return 0
    const list = (Array.isArray(keys) ? keys : [keys]).filter(Boolean)
    if (!list.length) return 0
    try {
      const n = Number(await this.redis.del(...list.map((k) => this._redisKey(k)))) || 0
      this._recordRedisSuccess()
      return n
    } catch {
      this._recordRedisFailure()
      return 0
    }
  }

  _scriptSha(script) {
    let sha = this._luaShaCache.get(script)
    if (!sha) {
      sha = crypto.createHash('sha1').update(script).digest('hex')
      if (this._luaShaCache.size >= 64) this._luaShaCache.clear()
      this._luaShaCache.set(script, sha)
    }
    return sha
  }

  async _execLua(script, resolvedKeys, args, preFallbackGuard = null) {
    if (typeof this.redis.evalsha === 'function') {
      const sha = this._scriptSha(script)
      try {
        return await this.redis.evalsha(sha, resolvedKeys.length, ...resolvedKeys, ...args)
      } catch (err) {
        if (!/NOSCRIPT/i.test(String(err?.message || ''))) throw err
        if (typeof preFallbackGuard === 'function' && !preFallbackGuard()) {
          return LUA_GUARD_ABORTED
        }
      }
    }
    if (typeof preFallbackGuard === 'function' && !preFallbackGuard()) {
      return LUA_GUARD_ABORTED
    }
    return await this.redis.eval(script, resolvedKeys.length, ...resolvedKeys, ...args)
  }

  /** Execute a Redis Lua script when Redis is ready (EVALSHA with NOSCRIPT fallback); returns null when unavailable. */
  async evalLua(script, keys = [], args = []) {
    if (!this.hasRedis) return null
    try {
      const prefixed = keys.map((k) => this._redisKey(k))
      const res = await this._execLua(script, prefixed, args)
      this._recordRedisSuccess()
      return res
    } catch {
      this._recordRedisFailure()
      return null
    }
  }

  /** Execute a Redis Lua script with epoch-versioned keys so prefix invalidation applies to Lua-managed keys. */
  async evalLuaVersioned(script, keys = [], args = [], { prefixes = null, withMeta = false, maxRetries = 2 } = {}) {
    const ret = (executed, value, staleL1, aborted) =>
      withMeta ? { executed, value, staleL1, aborted } : executed && !staleL1 ? value : null
    const allPrefixes = [...new Set(keys.flatMap((k) => this._effectiveKeyPrefixes(k, prefixes)))]
    const isSkipped = () => keys.some((k) => this._isKeyL2Skipped(k))
    const hasPending = () => keys.some((k) => this._hasPendingInvalidationFor(k, allPrefixes))
    if (isSkipped()) return ret(false, null, false, true)
    if (!this.hasRedis) return ret(false, null, false, hasPending())
    const retries = Number.isFinite(Number(maxRetries)) ? Math.max(0, Math.min(3, Math.trunc(Number(maxRetries)))) : 2
    const maxAttempts = 1 + retries
    try {
      for (let attempt = 0; attempt < maxAttempts; attempt += 1) {
        if (allPrefixes.length && !(await this._flushPendingPrefixBumps(allPrefixes))) {
          return ret(false, null, false, isSkipped() || hasPending())
        }
        if (!(await this._flushPendingKeyInvalidations(keys, prefixes))) {
          return ret(false, null, false, isSkipped() || hasPending())
        }
        if (isSkipped() || hasPending()) return ret(false, null, false, true)
        if (!this.hasRedis) return ret(false, null, false, hasPending())
        const epBefore = this._invalidationEpoch
        const resolved = await Promise.all(keys.map((k) => this._resolveRedisKeyChecked(k, prefixes)))
        if (isSkipped() || hasPending()) return ret(false, null, false, true)
        if (resolved.some((rk) => !rk) || !this.hasRedis) return ret(false, null, false, hasPending())
        if (this._invalidationEpoch !== epBefore) continue
        const guard = () => this.hasRedis && this._invalidationEpoch === epBefore && !isSkipped() && !hasPending()
        const res = await this._execLua(script, resolved, args, guard)
        if (res === LUA_GUARD_ABORTED) {
          if (isSkipped() || hasPending()) return ret(false, null, false, true)
          if (!this.hasRedis) return ret(false, null, false, hasPending())
          continue
        }
        this._recordRedisSuccess()
        const staleL1 = this._invalidationEpoch !== epBefore || isSkipped() || hasPending()
        return ret(true, res, staleL1, false)
      }
      return ret(false, null, false, true)
    } catch {
      this._recordRedisFailure()
      return ret(false, null, false, isSkipped() || hasPending())
    }
  }

  _pruneExpiredLocalLocks(now = Date.now()) {
    for (const [key, entry] of this._localLocks) {
      if (!entry || entry.expiresAt <= now) {
        this._localLocks.delete(key)
      }
    }
  }

  _setLocalLock(fullKey, token, expiresAt, now = Date.now()) {
    if (this._localLocks.size >= LOCAL_LOCKS_PRUNE_THRESHOLD) {
      this._pruneExpiredLocalLocks(now)
    }
    this._localLocks.set(fullKey, { token, expiresAt })
  }

  _acquireLocalDistributedLock(fullKey, ttlMs) {
    const now = Date.now()
    const existing = this._localLocks.get(fullKey)
    if (existing && existing.expiresAt > now) {
      return { acquired: false, token: null, key: fullKey, backend: 'local' }
    }
    if (existing) this._localLocks.delete(fullKey)
    const token = `${this.instanceId}:${crypto.randomBytes(8).toString('hex')}`
    this._setLocalLock(fullKey, token, now + ttlMs, now)
    return { acquired: true, token, key: fullKey, backend: 'local' }
  }

  /**
   * Acquire a distributed owner-token lock (`SET NX PX` on Redis, process-local fallback without Redis).
   * When `waitMs > 0` and Redis reports contention, polls with jittered backoff until acquired or timed out.
   * Fail-open on Redis errors so an unavailable Redis never stalls callers.
   *
   * @returns {Promise<{ acquired: boolean, token: string | null, key: string, backend: 'redis'|'local'|'failopen' }>}
   */
  async acquireDistributedLock(name, opts = {}) {
    const lockTarget = opts?.stateClient || this._lockClient
    if (lockTarget && lockTarget !== this) {
      const { stateClient: _ignored, ...rest } = opts || {}
      return lockTarget.acquireDistributedLock(name, rest)
    }
    const { ttlMs = 30_000, waitMs = 0, retryDelayMs = 50, keyPrefix = DISTRIBUTED_LOCK_PREFIX } = opts || {}
    const cleanName = String(name || '').trim()
    if (!cleanName) return { acquired: false, token: null, key: '', backend: 'local' }
    const fullKey = `${keyPrefix}${cleanName}`
    const ttl = Math.max(1_000, Number(ttlMs) || 30_000)
    const maxWait = Math.max(0, Number(waitMs) || 0)
    const stepMs = Math.max(10, Math.min(500, Number(retryDelayMs) || 50))

    if (this.hasRedis) {
      const deadline = Date.now() + maxWait
      let sawContention = false
      for (;;) {
        const token = `${this.instanceId}:${crypto.randomBytes(8).toString('hex')}`
        try {
          const rKey = this._redisKey(fullKey)
          const res = await this.redis.set(rKey, token, 'PX', ttl, 'NX')
          this._recordRedisSuccess()
          if (res === 'OK') {
            const now = Date.now()
            this._setLocalLock(fullKey, token, now + ttl, now)
            return { acquired: true, token, key: fullKey, backend: 'redis' }
          }
          sawContention = true
          if (maxWait <= 0 || Date.now() >= deadline) {
            return { acquired: false, token: null, key: fullKey, backend: 'redis' }
          }
          const jitter = Math.floor(Math.random() * Math.min(25, stepMs))
          const sleepMs = Math.min(stepMs + jitter, Math.max(5, deadline - Date.now()))
          await new Promise((resolve) => setTimeout(resolve, sleepMs))
        } catch {
          this._recordRedisFailure()
          if (sawContention) {
            // A peer was already observed holding this Redis lock; stay fail-closed instead
            // of falling back to a local lock mid-wait (prevents single-use token replay).
            return { acquired: false, token: null, key: fullKey, backend: 'redis' }
          }
          return { ...this._acquireLocalDistributedLock(fullKey, ttl), backend: 'failopen' }
        }
      }
    }

    return this._acquireLocalDistributedLock(fullKey, ttl)
  }

  /** Release a distributed lock only if still owned by `token` (atomic Lua check). */
  async releaseDistributedLock(name, tokenOrLock, opts = {}) {
    const lockTarget = opts?.stateClient || this._lockClient
    if (lockTarget && lockTarget !== this) {
      const { stateClient: _ignored, ...rest } = opts || {}
      return lockTarget.releaseDistributedLock(name, tokenOrLock, rest)
    }
    const { keyPrefix = DISTRIBUTED_LOCK_PREFIX } = opts || {}
    const cleanName = String(name || '').trim()
    const token = typeof tokenOrLock === 'string' ? tokenOrLock : tokenOrLock?.token
    const fullKey =
      (typeof tokenOrLock === 'object' && tokenOrLock?.key) || (cleanName ? `${keyPrefix}${cleanName}` : '')
    if (!fullKey || !token) return false

    const local = this._localLocks.get(fullKey)
    let localReleased = false
    if (local && local.token === token) {
      this._localLocks.delete(fullKey)
      localReleased = true
    }

    if (this.hasRedis) {
      const res = await this.evalLua(RELEASE_LOCK_LUA, [fullKey], [String(token)])
      if (res != null) return Number(res) === 1
    }

    return localReleased
  }

  /** Renew TTL of a distributed lock only if still owned by `token` (atomic Lua check). */
  async renewDistributedLock(name, tokenOrLock, ttlMs = 30_000, opts = {}) {
    const lockTarget = opts?.stateClient || this._lockClient
    if (lockTarget && lockTarget !== this) {
      const { stateClient: _ignored, ...rest } = opts || {}
      return lockTarget.renewDistributedLock(name, tokenOrLock, ttlMs, rest)
    }
    const { keyPrefix = DISTRIBUTED_LOCK_PREFIX } = opts || {}
    const cleanName = String(name || '').trim()
    const token = typeof tokenOrLock === 'string' ? tokenOrLock : tokenOrLock?.token
    const fullKey =
      (typeof tokenOrLock === 'object' && tokenOrLock?.key) || (cleanName ? `${keyPrefix}${cleanName}` : '')
    if (!fullKey || !token) return false
    const ttl = Math.max(1_000, Number(ttlMs) || 30_000)

    if (this.hasRedis) {
      const res = await this.evalLua(RENEW_LOCK_LUA, [fullKey], [String(token), String(ttl)])
      if (res != null) {
        const ok = Number(res) === 1
        if (ok) {
          const now = Date.now()
          this._setLocalLock(fullKey, token, now + ttl, now)
        }
        return ok
      }
    }

    const now = Date.now()
    const local = this._localLocks.get(fullKey)
    if (local && local.token === token && local.expiresAt > now) {
      local.expiresAt = now + ttl
      return true
    }
    if (local && local.expiresAt <= now) {
      this._localLocks.delete(fullKey)
    }
    return false
  }

  async pingRedis(clock = () => performance.now()) {
    if (!this.hasRedis) return { ok: false, latencyMs: null }
    const t0 = clock()
    try {
      const res = await this.redis.ping()
      this._recordRedisSuccess()
      const dt = clock() - t0
      return {
        ok: res === 'PONG',
        latencyMs: Number.isFinite(dt) ? Math.round(Math.max(dt, 0) * 1000) / 1000 : null,
      }
    } catch {
      this._recordRedisFailure()
      return { ok: false, latencyMs: null }
    }
  }

  /**
   * Read Redis `INFO memory`, `INFO stats`, `INFO clients` in a single 1-RTT pipeline
   * (single-section arguments keep full Redis 2.6–8.x compatibility). Fail-open: returns null.
   */
  async getRedisInfo() {
    if (!this.hasRedis) return null
    try {
      const sections = ['memory', 'stats', 'clients']
      let chunks = []
      let usedPipeline = false
      let pipeHadError = false
      if (typeof this.redis.pipeline === 'function') {
        const pipe = this.redis.pipeline()
        if (typeof pipe?.info === 'function') {
          usedPipeline = true
          for (const sec of sections) pipe.info(sec)
          const results = await pipe.exec()
          const list = Array.isArray(results) ? results : []
          pipeHadError = list.some((entry) => Boolean(entry?.[0]))
          chunks = list.map(([err, raw]) => (!err && typeof raw === 'string' ? raw : '')).filter(Boolean)
        }
      }
      if (!chunks.length && usedPipeline && pipeHadError) {
        this._recordRedisFailure()
        return null
      }
      if (!chunks.length && !usedPipeline && typeof this.redis.info === 'function') {
        const rawList = await Promise.all(sections.map((sec) => this.redis.info(sec)))
        chunks = rawList.filter((r) => typeof r === 'string' && r.length > 0)
      }
      if (!chunks.length) return null
      this._recordRedisSuccess()
      const kv = new Map()
      for (const block of chunks) {
        for (const line of block.split(/\r?\n/)) {
          if (!line || line.startsWith('#')) continue
          const idx = line.indexOf(':')
          if (idx <= 0) continue
          kv.set(line.slice(0, idx).trim(), line.slice(idx + 1).trim())
        }
      }
      const numOrNull = (k) => {
        const raw = kv.get(k)
        if (raw == null || raw === '') return null
        const n = Number(raw)
        return Number.isFinite(n) ? n : null
      }
      return {
        used_memory: numOrNull('used_memory'),
        used_memory_human: kv.get('used_memory_human') ?? null,
        maxmemory: numOrNull('maxmemory'),
        maxmemory_human: kv.get('maxmemory_human') ?? null,
        maxmemory_policy: kv.get('maxmemory_policy') ?? null,
        evicted_keys: numOrNull('evicted_keys'),
        instantaneous_ops_per_sec: numOrNull('instantaneous_ops_per_sec'),
        connected_clients: numOrNull('connected_clients'),
        keyspace_hits: numOrNull('keyspace_hits'),
        keyspace_misses: numOrNull('keyspace_misses'),
      }
    } catch {
      this._recordRedisFailure()
      return null
    }
  }

  stats() {
    const l1Total = this.l1.hits + this.l1.misses
    const l2Total = this.l2Hits + this.l2Misses
    const circuitOpen = this._cbOpenUntil > Date.now()
    const redisConnected = !!(this.redis && this.redisReady && !circuitOpen)
    return {
      enabled: this.enabled,
      mode: redisConnected ? 'l1+redis' : this.pgNotifyClient ? 'l1+pg_notify' : 'l1',
      l1: {
        size: this.l1.size(),
        max_items: this.l1.maxItems,
        hits: this.l1.hits,
        misses: this.l1.misses,
        hit_rate: l1Total > 0 ? Math.round((this.l1.hits / l1Total) * 10_000) / 10_000 : null,
        sets: this.l1.sets,
        evictions: this.l1.evictions,
      },
      l2_redis: {
        configured: !!this.redisConfig,
        connected: redisConnected,
        circuit_open: circuitOpen,
        circuit_trips: this._cbTotalTrips,
        hits: this.l2Hits,
        misses: this.l2Misses,
        hit_rate: l2Total > 0 ? Math.round((this.l2Hits / l2Total) * 10_000) / 10_000 : null,
        errors: this.l2Errors,
      },
      singleflight_coalesced: this.singleflightCoalesced,
      swr_stale_hits: this.swrStaleHits,
      swr_refreshes: this.swrRefreshes,
      invalidations: this.invalidations,
    }
  }

  async close() {
    this._closed = true
    if (this._redisReconnectTimer) {
      clearTimeout(this._redisReconnectTimer)
      this._redisReconnectTimer = null
    }
    if (this._pgNotifyReconnectTimer) {
      clearTimeout(this._pgNotifyReconnectTimer)
      this._pgNotifyReconnectTimer = null
    }
    this.l1.clear()
    this.inflight.clear()
    this.swrRefreshing.clear()
    this._epochs.clear()
    this._localLocks.clear()
    this._l2SkipKeysUntil.clear()
    this._l2SkipAllUntil = 0
    this._activeSetOwners.clear()
    this._activeSetCounts.clear()
    this._l1KeyWriteSeqNext += 1
    this._l1KeyWriteSeqEvictedWatermark = this._l1KeyWriteSeqNext
    this._l1KeyWriteSeq.clear()
    this._pendingKeyInvalidations.clear()
    this._pendingKeyInvSeq = 0
    this._globalBypassSeq = 0
    if (this.redisSub) {
      try {
        await this.redisSub.quit()
      } catch {
        try {
          this.redisSub.disconnect()
        } catch {}
      }
      this.redisSub = null
    }
    this.redisSubReady = false
    if (this.redis) {
      try {
        await this.redis.quit()
      } catch {
        try {
          this.redis.disconnect()
        } catch {}
      }
      this.redis = null
    }
    this.redisReady = false
    if (this.pgNotifyClient) {
      const notifyClient = this.pgNotifyClient
      this.pgNotifyClient = null
      try {
        await notifyClient.query(`UNLISTEN ${NOTIFY_CHANNEL}`)
      } catch {}
      try {
        notifyClient.release()
      } catch {}
    }
  }
}
