/**
 * Distributed Concurrency Slot, RPM Bucket, and Sticky Session Cache.
 *
 * Modeled on sub2api's `concurrency_cache.go`, `rpm_cache.go`, and `gateway_cache.go`:
 * - Uses Redis `TIME` inside Lua / MULTI-EXEC so multi-instance clock skew cannot cause ghost locks.
 * - Expired slots are pruned atomically on every acquire/count/batch read.
 * - Supports account/user/key scoped concurrency + Pipeline batch counts (`getBatchConcurrency`).
 * - Minute-bucket RPM counter (`checkAndIncrRpm`) via `MULTI/EXEC` + Redis `TIME`.
 * - Sticky Session helpers (`getSticky`/`setSticky`/`delSticky`) with 1h TTL, hit renewal, and instant delete on fault.
 * - Full Fail-Open degradation to in-process bounded Maps when Redis is unconfigured/unavailable.
 */
import { BoundedLruCache } from './cache-client.mjs'

const SLOT_PREFIX = 'conc:slot:'
const ACTIVE_INDEX_KEY = 'conc:active:scopes'
const RPM_PREFIX = 'rpm:'
const STICKY_PREFIX = 'sticky:'
const DEFAULT_TTL_SEC = 300
const DEFAULT_STICKY_TTL_MS = 3_600_000
const DEFAULT_BATCH_CACHE_TTL_MS = 200
const MAX_LOCAL_SCOPE_ENTRIES = 16_384
const MAX_LOCAL_RPM_ENTRIES = 16_384
const MAX_LOCAL_STICKY_ENTRIES = 16_384
const MAX_BATCH_CACHE_ENTRIES = 16_384
const ACQUIRE_SLOT_LUA = `
local t = redis.call('TIME')
local now = tonumber(t[1])
local ttl = tonumber(ARGV[1])
local maxSlots = tonumber(ARGV[2])
local reqId = ARGV[3]
local scope = ARGV[4]

redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', now - ttl)
if redis.call('ZSCORE', KEYS[1], reqId) ~= false then
  redis.call('ZADD', KEYS[1], now, reqId)
  redis.call('EXPIRE', KEYS[1], ttl + 60)
  redis.call('SADD', KEYS[2], scope)
  return 1
end
local count = redis.call('ZCARD', KEYS[1])
if count < maxSlots then
  redis.call('ZADD', KEYS[1], now, reqId)
  redis.call('EXPIRE', KEYS[1], ttl + 60)
  redis.call('SADD', KEYS[2], scope)
  return 1
end
return 0
`

const RELEASE_SLOT_LUA = `
redis.call('ZREM', KEYS[1], ARGV[1])
if redis.call('ZCARD', KEYS[1]) == 0 then
  redis.call('DEL', KEYS[1])
  redis.call('SREM', KEYS[2], ARGV[2])
end
return 1
`

const REFRESH_SLOT_LUA = `
local t = redis.call('TIME')
local now = tonumber(t[1])
local ttl = tonumber(ARGV[1])
local reqId = ARGV[2]
if redis.call('ZSCORE', KEYS[1], reqId) then
  redis.call('ZADD', KEYS[1], now, reqId)
  redis.call('EXPIRE', KEYS[1], ttl + 60)
  return 1
end
return 0
`

const COUNT_SLOTS_LUA = `
local t = redis.call('TIME')
local now = tonumber(t[1])
local ttl = tonumber(ARGV[1])
redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', now - ttl)
return redis.call('ZCARD', KEYS[1])
`

export class ConcurrencyCache {
  constructor(cacheClient, { slotTtlSec = DEFAULT_TTL_SEC, batchCacheTtlMs = DEFAULT_BATCH_CACHE_TTL_MS } = {}) {
    this.cache = cacheClient
    this.slotTtlSec = Math.max(10, Number(slotTtlSec) || DEFAULT_TTL_SEC)
    this.batchCacheTtlMs = Math.max(0, Number(batchCacheTtlMs ?? DEFAULT_BATCH_CACHE_TTL_MS) || 0)
    /** Fallback in-process slots: scope -> Map<reqId, expiresAtMs> */
    this.local = new Map()
    /** Fallback in-process RPM buckets: bucketKey -> { count, expiresAtMs } */
    this.localRpm = new Map()
    /** Fallback in-process Sticky sessions (used only when Redis is unavailable) */
    this.localSticky = new BoundedLruCache(MAX_LOCAL_STICKY_ENTRIES)
    /** Short-TTL (200ms) in-process batch concurrency cache: `${prefix}${id}:${ttl}` -> { count, expiresAt } */
    this._batchCache = new Map()
    /** Singleflight map for concurrent Redis batch reads: `${prefix}|${ttl}|${sortedIds}` -> Promise */
    this._batchInflight = new Map()
    this.batchCacheHits = 0
    this.batchSingleflightCoalesced = 0
  }

  clearBatchCache() {
    this._batchCache.clear()
  }

  _invalidateScopeBatchCache(scope) {
    if (!this._batchCache.size || !scope) return
    const prefix = `${scope}:`
    for (const key of this._batchCache.keys()) {
      if (key.startsWith(prefix)) this._batchCache.delete(key)
    }
  }

  _sweepLocalScopesIfNeeded(now = Date.now()) {
    if (this.local.size < MAX_LOCAL_SCOPE_ENTRIES) return
    for (const scope of [...this.local.keys()]) {
      this._pruneLocal(scope, now)
    }
    while (this.local.size >= MAX_LOCAL_SCOPE_ENTRIES) {
      const oldest = this.local.keys().next().value
      if (oldest === undefined) break
      this.local.delete(oldest)
    }
  }
  _putBatchCache(prefix, ttl, id, count, cacheTtlMs, now) {
    if (cacheTtlMs <= 0) return
    const key = `${prefix}${id}:${ttl}`
    if (!this._batchCache.has(key) && this._batchCache.size >= MAX_BATCH_CACHE_ENTRIES) {
      for (const [k, v] of this._batchCache) {
        if (v.expiresAt <= now) this._batchCache.delete(k)
      }
      while (this._batchCache.size >= MAX_BATCH_CACHE_ENTRIES) {
        const oldest = this._batchCache.keys().next().value
        if (oldest === undefined) break
        this._batchCache.delete(oldest)
      }
    }
    this._batchCache.set(key, { count, expiresAt: now + cacheTtlMs })
  }

  _pruneLocal(scope, now = Date.now()) {
    const map = this.local.get(scope)
    if (!map) return null
    for (const [id, exp] of map) {
      if (exp <= now) map.delete(id)
    }
    if (map.size === 0) {
      this.local.delete(scope)
      return null
    }
    return map
  }

  async _redisNowSec() {
    if (this.cache?.hasRedis && typeof this.cache.redis?.time === 'function') {
      try {
        const res = await this.cache.redis.time()
        const sec = Array.isArray(res) ? Number.parseInt(String(res[0]), 10) : Number(res)
        if (Number.isFinite(sec) && sec > 0) return sec
      } catch {
        this.cache.l2Errors += 1
      }
    }
    return Math.floor(Date.now() / 1000)
  }

  async acquire(scope, reqId, maxConcurrency, ttlSec = this.slotTtlSec) {
    const limit = Math.max(1, Number(maxConcurrency) || 1)
    const ttl = Math.max(5, Number(ttlSec) || this.slotTtlSec)
    const cleanScope = String(scope)
    if (this.cache?.hasRedis) {
      const res = await this.cache.evalLua(
        ACQUIRE_SLOT_LUA,
        [`${SLOT_PREFIX}${cleanScope}`, ACTIVE_INDEX_KEY],
        [String(ttl), String(limit), String(reqId), cleanScope],
      )
      if (res != null) {
        const ok = Number(res) === 1
        if (ok) this._invalidateScopeBatchCache(cleanScope)
        return ok
      }
    }

    const now = Date.now()
    let map = this._pruneLocal(cleanScope, now)
    if (!map) {
      this._sweepLocalScopesIfNeeded(now)
      map = new Map()
      this.local.set(cleanScope, map)
    }
    if (map.has(reqId) || map.size < limit) {
      map.set(reqId, now + ttl * 1000)
      this._invalidateScopeBatchCache(cleanScope)
      return true
    }
    return false
  }

  async release(scope, reqId) {
    const cleanScope = String(scope)
    if (this.cache?.hasRedis) {
      await this.cache.evalLua(
        RELEASE_SLOT_LUA,
        [`${SLOT_PREFIX}${cleanScope}`, ACTIVE_INDEX_KEY],
        [String(reqId), cleanScope],
      )
    }
    const map = this.local.get(cleanScope)
    if (map) {
      map.delete(reqId)
      if (map.size === 0) this.local.delete(cleanScope)
    }
    this._invalidateScopeBatchCache(cleanScope)
  }

  async refresh(scope, reqId, ttlSec = this.slotTtlSec) {
    const ttl = Math.max(5, Number(ttlSec) || this.slotTtlSec)
    const cleanScope = String(scope)
    if (this.cache?.hasRedis) {
      const res = await this.cache.evalLua(
        REFRESH_SLOT_LUA,
        [`${SLOT_PREFIX}${cleanScope}`],
        [String(ttl), String(reqId)],
      )
      if (res != null) return Number(res) === 1
    }
    const map = this.local.get(cleanScope)
    if (map?.has(reqId)) {
      map.set(reqId, Date.now() + ttl * 1000)
      return true
    }
    return false
  }

  async count(scope, ttlSec = this.slotTtlSec) {
    const ttl = Math.max(5, Number(ttlSec) || this.slotTtlSec)
    const cleanScope = String(scope)
    if (this.cache?.hasRedis) {
      const res = await this.cache.evalLua(COUNT_SLOTS_LUA, [`${SLOT_PREFIX}${cleanScope}`], [String(ttl)])
      if (res != null) return Number(res) || 0
    }
    const map = this._pruneLocal(cleanScope)
    return map ? map.size : 0
  }

  // ---- Scoped User & API Key Concurrency Convenience Helpers ----

  acquireUser(userId, reqId, maxConcurrency, ttlSec = this.slotTtlSec) {
    return this.acquire(`user:${userId}`, reqId, maxConcurrency, ttlSec)
  }

  releaseUser(userId, reqId) {
    return this.release(`user:${userId}`, reqId)
  }

  refreshUser(userId, reqId, ttlSec = this.slotTtlSec) {
    return this.refresh(`user:${userId}`, reqId, ttlSec)
  }

  countUser(userId, ttlSec = this.slotTtlSec) {
    return this.count(`user:${userId}`, ttlSec)
  }

  acquireKey(keyId, reqId, maxConcurrency, ttlSec = this.slotTtlSec) {
    return this.acquire(`key:${keyId}`, reqId, maxConcurrency, ttlSec)
  }

  releaseKey(keyId, reqId) {
    return this.release(`key:${keyId}`, reqId)
  }

  countKey(keyId, ttlSec = this.slotTtlSec) {
    return this.count(`key:${keyId}`, ttlSec)
  }

  /**
   * Pipeline-batched active concurrency count for multiple IDs under `scope`
   * (e.g. scope='account'|'user'|'key', or '' if ids are already full scopes).
   *
   * Applies a 200ms in-process short-TTL cache + singleflight Promise coalescing
   * in Redis mode (modeled on sub2api) so concurrent requests collapse into 1
   * Redis Pipeline per 200ms window. Pass `{ fresh: true }` on slot-acquire
   * contention to bypass the cache and read fresh counts directly from Redis.
   *
   * @param {string} scope
   * @param {string[]} ids
   * @param {number | { ttlSec?: number, fresh?: boolean, cacheTtlMs?: number }} [opts]
   * @returns {Promise<Map<string, number>>}
   */
  async getBatchConcurrency(scope, ids, opts = this.slotTtlSec) {
    const out = new Map()
    if (!Array.isArray(ids) || !ids.length) return out
    const uniqueIds = [...new Set(ids.filter((id) => id != null && id !== '').map(String))]
    if (!uniqueIds.length) return out

    let ttlSec = this.slotTtlSec
    let fresh = false
    let cacheTtlMs = this.batchCacheTtlMs
    if (opts && typeof opts === 'object') {
      if (opts.ttlSec != null) ttlSec = opts.ttlSec
      fresh = opts.fresh === true
      if (opts.cacheTtlMs != null) cacheTtlMs = Math.max(0, Number(opts.cacheTtlMs) || 0)
    } else if (opts != null) {
      ttlSec = opts
    }

    const ttl = Math.max(5, Number(ttlSec) || this.slotTtlSec)
    const prefix = scope ? `${scope}:` : ''

    if (this.cache?.hasRedis) {
      const nowMs = Date.now()
      const cachedHits = new Map()
      const missingIds = []
      if (!fresh && cacheTtlMs > 0) {
        for (const id of uniqueIds) {
          const entry = this._batchCache.get(`${prefix}${id}:${ttl}`)
          if (entry && entry.expiresAt > nowMs) {
            cachedHits.set(id, entry.count)
          } else {
            if (entry) this._batchCache.delete(`${prefix}${id}:${ttl}`)
            missingIds.push(id)
          }
        }
        if (missingIds.length === 0) {
          this.batchCacheHits += 1
          for (const id of uniqueIds) out.set(id, cachedHits.get(id) ?? 0)
          return out
        }
      } else {
        missingIds.push(...uniqueIds)
      }

      const fetchFromRedis = async (targetIds) => {
        const fetched = new Map()
        try {
          const nowSec = await this._redisNowSec()
          const cutoff = nowSec - ttl
          const pipe = this.cache.redis.pipeline()
          for (const id of targetIds) {
            const rKey = this.cache.redisKey(`${SLOT_PREFIX}${prefix}${id}`)
            pipe.zremrangebyscore(rKey, '-inf', cutoff)
            pipe.zcard(rKey)
          }
          const results = await pipe.exec()
          if (Array.isArray(results)) {
            const fetchedAt = Date.now()
            for (let i = 0; i < targetIds.length; i += 1) {
              const [cardErr, cardVal] = results[i * 2 + 1] || []
              const count = !cardErr ? Number(cardVal) || 0 : 0
              fetched.set(targetIds[i], count)
              this._putBatchCache(prefix, ttl, targetIds[i], count, cacheTtlMs, fetchedAt)
            }
            return { ok: true, map: fetched }
          }
        } catch {
          this.cache.l2Errors += 1
        }
        return { ok: false, map: null }
      }

      let redisRes
      if (fresh) {
        redisRes = await fetchFromRedis(uniqueIds)
      } else {
        const sortedMissing = [...missingIds].sort()
        const flightKey = `${prefix}|${ttl}|${sortedMissing.join(',')}`
        let inflight = this._batchInflight.get(flightKey)
        if (inflight) {
          this.batchSingleflightCoalesced += 1
        } else {
          inflight = fetchFromRedis(sortedMissing).finally(() => {
            if (this._batchInflight.get(flightKey) === inflight) {
              this._batchInflight.delete(flightKey)
            }
          })
          this._batchInflight.set(flightKey, inflight)
        }
        redisRes = await inflight
      }

      if (redisRes?.ok && redisRes.map) {
        for (const id of uniqueIds) {
          if (cachedHits.has(id)) out.set(id, cachedHits.get(id))
          else out.set(id, redisRes.map.get(id) ?? 0)
        }
        return out
      }
    }

    const now = Date.now()
    for (const id of uniqueIds) {
      const map = this._pruneLocal(`${prefix}${id}`, now)
      out.set(id, map ? map.size : 0)
    }
    return out
  }

  // ---- Minute-Bucket RPM Counter (MULTI/EXEC + Redis TIME, Fail-Open) ----

  _pruneLocalRpm(nowMs) {
    if (this.localRpm.size < MAX_LOCAL_RPM_ENTRIES) return
    for (const [k, v] of this.localRpm) {
      if (v.expiresAtMs <= nowMs) this.localRpm.delete(k)
    }
    while (this.localRpm.size >= MAX_LOCAL_RPM_ENTRIES) {
      const oldest = this.localRpm.keys().next().value
      if (oldest === undefined) break
      this.localRpm.delete(oldest)
    }
  }

  /**
   * Check and increment a fixed-window RPM counter using Redis `TIME` + `MULTI/EXEC`.
   * Rejects without inflating the counter when `current > limit`.
   * Falls back to an in-process window bucket when Redis is unavailable.
   *
   * @returns {Promise<{ allowed: boolean, current: number, limit: number, remaining: number | null, retryAfterSec: number, resetAt: number }>}
   */
  async checkAndIncrRpm(scope, id, limit, windowSec = 60) {
    const cap = Number(limit) || 0
    const win = Math.max(1, Math.floor(Number(windowSec) || 60))
    if (cap <= 0 || !id) {
      return { allowed: true, current: 0, limit: 0, remaining: null, retryAfterSec: 0, resetAt: 0 }
    }

    const cleanScope = String(scope || 'key')
    const cleanId = String(id)

    if (this.cache?.hasRedis) {
      try {
        const nowSec = await this._redisNowSec()
        const bucket = Math.floor(nowSec / win)
        const resetSec = (bucket + 1) * win
        const retryAfterSec = Math.max(1, resetSec - nowSec)
        const rKey = this.cache.redisKey(`${RPM_PREFIX}${cleanScope}:${cleanId}:${bucket}`)

        const tx = this.cache.redis.multi()
        tx.incr(rKey)
        tx.expire(rKey, win * 2)
        const results = await tx.exec()
        const [incrErr, rawCount] = results?.[0] || []
        if (!incrErr && rawCount != null) {
          const count = Number(rawCount) || 0
          if (count > cap) {
            // Undo increment for rejected requests so counters stay accurate
            if (typeof this.cache.redis.decr === 'function') {
              this.cache.redis.decr(rKey).catch(() => {})
            }
            const effective = Math.max(cap, count - 1)
            return {
              allowed: false,
              current: effective,
              limit: cap,
              remaining: 0,
              retryAfterSec,
              resetAt: resetSec * 1000,
            }
          }
          return {
            allowed: true,
            current: count,
            limit: cap,
            remaining: Math.max(0, cap - count),
            retryAfterSec: 0,
            resetAt: resetSec * 1000,
          }
        }
      } catch {
        this.cache.l2Errors += 1
      }
    }

    // Local fallback (no Redis or Redis error -> Fail-Open with local enforcement)
    const nowMs = Date.now()
    const nowSec = Math.floor(nowMs / 1000)
    const bucket = Math.floor(nowSec / win)
    const resetSec = (bucket + 1) * win
    const retryAfterSec = Math.max(1, resetSec - nowSec)
    const localKey = `${cleanScope}:${cleanId}:${bucket}`
    this._pruneLocalRpm(nowMs)

    const existing = this.localRpm.get(localKey)
    const current = existing && existing.expiresAtMs > nowMs ? existing.count : 0
    if (current >= cap) {
      return {
        allowed: false,
        current,
        limit: cap,
        remaining: 0,
        retryAfterSec,
        resetAt: resetSec * 1000,
      }
    }
    const next = current + 1
    this.localRpm.set(localKey, { count: next, expiresAtMs: (resetSec + win) * 1000 })
    return {
      allowed: true,
      current: next,
      limit: cap,
      remaining: Math.max(0, cap - next),
      retryAfterSec: 0,
      resetAt: resetSec * 1000,
    }
  }

  /** Read current window RPM count without incrementing. */
  async getRpmCount(scope, id, windowSec = 60) {
    if (!id) return 0
    const win = Math.max(1, Math.floor(Number(windowSec) || 60))
    const cleanScope = String(scope || 'key')
    const cleanId = String(id)

    if (this.cache?.hasRedis) {
      try {
        const nowSec = await this._redisNowSec()
        const bucket = Math.floor(nowSec / win)
        const rKey = this.cache.redisKey(`${RPM_PREFIX}${cleanScope}:${cleanId}:${bucket}`)
        const raw = await this.cache.redis.get(rKey)
        return Math.max(0, Number.parseInt(String(raw ?? '0'), 10) || 0)
      } catch {
        this.cache.l2Errors += 1
      }
    }

    const nowMs = Date.now()
    const bucket = Math.floor(Math.floor(nowMs / 1000) / win)
    const entry = this.localRpm.get(`${cleanScope}:${cleanId}:${bucket}`)
    return entry && entry.expiresAtMs > nowMs ? entry.count : 0
  }

  /**
   * Unconditionally record one RPM observation in the current time bucket (observability only,
   * never enforces a cap). Always mirrors into localRpm for synchronous fallback reads.
   */
  async recordRpmObservation(scope, id, windowSec = 60) {
    if (!id) return 0
    const win = Math.max(1, Math.floor(Number(windowSec) || 60))
    const cleanScope = String(scope || 'codex')
    const cleanId = String(id)

    const nowMs = Date.now()
    const localNowSec = Math.floor(nowMs / 1000)
    const localBucket = Math.floor(localNowSec / win)
    const localResetSec = (localBucket + 1) * win
    const localKey = `${cleanScope}:${cleanId}:${localBucket}`
    this._pruneLocalRpm(nowMs)
    const existing = this.localRpm.get(localKey)
    const localNext = (existing && existing.expiresAtMs > nowMs ? existing.count : 0) + 1
    this.localRpm.set(localKey, { count: localNext, expiresAtMs: (localResetSec + win) * 1000 })

    if (this.cache?.hasRedis) {
      try {
        const nowSec = await this._redisNowSec()
        const bucket = Math.floor(nowSec / win)
        const rKey = this.cache.redisKey(`${RPM_PREFIX}${cleanScope}:${cleanId}:${bucket}`)
        const tx = this.cache.redis.multi()
        tx.incr(rKey)
        tx.expire(rKey, win * 2)
        const results = await tx.exec()
        const [incrErr, rawCount] = results?.[0] || []
        if (!incrErr && rawCount != null) return Math.max(0, Number(rawCount) || 0)
      } catch {
        this.cache.l2Errors += 1
      }
    }
    return localNext
  }

  /**
   * Pipeline-batched current-bucket RPM counts for multiple IDs under `scope`.
   * Single Redis pipeline RTT when Redis is connected; local bucket map fallback otherwise.
   * @returns {Promise<Map<string, number>>}
   */
  async getBatchRpmCounts(scope, ids, windowSec = 60) {
    const out = new Map()
    if (!Array.isArray(ids) || !ids.length) return out
    const uniqueIds = [...new Set(ids.filter((id) => id != null && id !== '').map(String))]
    if (!uniqueIds.length) return out
    const win = Math.max(1, Math.floor(Number(windowSec) || 60))
    const cleanScope = String(scope || 'codex')

    if (this.cache?.hasRedis) {
      try {
        const nowSec = await this._redisNowSec()
        const bucket = Math.floor(nowSec / win)
        const pipe = this.cache.redis.pipeline()
        for (const id of uniqueIds) {
          pipe.get(this.cache.redisKey(`${RPM_PREFIX}${cleanScope}:${id}:${bucket}`))
        }
        const results = await pipe.exec()
        if (Array.isArray(results)) {
          for (let i = 0; i < uniqueIds.length; i += 1) {
            const [err, raw] = results[i] || []
            out.set(uniqueIds[i], !err ? Math.max(0, Number.parseInt(String(raw ?? '0'), 10) || 0) : 0)
          }
          return out
        }
      } catch {
        this.cache.l2Errors += 1
      }
    }

    const nowMs = Date.now()
    const bucket = Math.floor(Math.floor(nowMs / 1000) / win)
    for (const id of uniqueIds) {
      const entry = this.localRpm.get(`${cleanScope}:${id}:${bucket}`)
      out.set(id, entry && entry.expiresAtMs > nowMs ? entry.count : 0)
    }
    return out
  }

  /** Synchronous O(1) peek of in-process observed RPM count for `scope:id`. */
  peekLocalRpm(scope, id, windowSec = 60) {
    if (!id) return 0
    const win = Math.max(1, Math.floor(Number(windowSec) || 60))
    const nowMs = Date.now()
    const bucket = Math.floor(Math.floor(nowMs / 1000) / win)
    const entry = this.localRpm.get(`${String(scope || 'codex')}:${String(id)}:${bucket}`)
    return entry && entry.expiresAtMs > nowMs ? entry.count : 0
  }

  /** Synchronous O(1) peek of in-process active concurrency count for `scope`. */
  peekLocalConcurrency(scope) {
    if (!scope) return 0
    const map = this._pruneLocal(String(scope))
    return map ? map.size : 0
  }

  // ---- Sticky Session Redis Helpers (1h TTL + Hit Renewal + Instant Delete on Fault) ----

  /**
   * Read a sticky session binding; automatically renews TTL on hit.
   * Returns parsed value (string or object) or null. Fail-Open on Redis errors.
   */
  async getSticky(key, { renewTtlMs = DEFAULT_STICKY_TTL_MS } = {}) {
    if (!key) return null
    const cleanKey = String(key)
    const renew = Math.max(0, Number(renewTtlMs) || 0)

    if (this.cache?.hasRedis) {
      try {
        const rKey = this.cache.redisKey(`${STICKY_PREFIX}${cleanKey}`)
        const raw = await this.cache.redis.get(rKey)
        if (raw == null) return null
        if (renew > 0 && typeof this.cache.redis.pexpire === 'function') {
          this.cache.redis.pexpire(rKey, renew).catch(() => {})
        }
        try {
          return JSON.parse(raw)
        } catch {
          return raw
        }
      } catch {
        this.cache.l2Errors += 1
      }
    }

    const local = this.localSticky.get(cleanKey)
    if (!local.hit) return null
    if (renew > 0) {
      this.localSticky.set(cleanKey, local.value, renew)
    }
    return local.value
  }

  /** Store a sticky session binding with 1h default TTL. */
  async setSticky(key, value, { ttlMs = DEFAULT_STICKY_TTL_MS } = {}) {
    if (!key || value === undefined || value === null) return false
    const cleanKey = String(key)
    const ttl = Math.max(1_000, Number(ttlMs) || DEFAULT_STICKY_TTL_MS)

    if (this.cache?.hasRedis) {
      try {
        const rKey = this.cache.redisKey(`${STICKY_PREFIX}${cleanKey}`)
        await this.cache.redis.set(rKey, JSON.stringify(value), 'PX', ttl)
        return true
      } catch {
        this.cache.l2Errors += 1
      }
    }

    this.localSticky.set(cleanKey, value, ttl)
    return true
  }

  /** Immediately delete a sticky session binding (e.g. on account fault / cooldown). */
  async delSticky(key) {
    if (!key) return false
    const cleanKey = String(key)
    const localDeleted = this.localSticky.delete(cleanKey)
    if (this.cache?.hasRedis) {
      try {
        const deleted = await this.cache.redis.del(this.cache.redisKey(`${STICKY_PREFIX}${cleanKey}`))
        return Number(deleted) > 0 || localDeleted
      } catch {
        this.cache.l2Errors += 1
      }
    }
    return localDeleted
  }
}
