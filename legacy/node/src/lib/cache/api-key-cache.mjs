/**
 * API Key authentication cache with versioned snapshots, L1-only bounded negative caching,
 * ±10% TTL jitter, singleflight coalescing, and Pub/Sub cross-instance invalidation.
 *
 * Modeled on sub2api's `api_key_cache.go`:
 * - Keyed by HMAC/SHA-256 `key_hash` (`apikey:auth:<hash>`), never storing plaintext tokens.
 * - Positive entries wrap `{ v: version, data: record }` so schema changes auto-invalidate.
 * - Negative entries live ONLY in a dedicated bounded L1 LRU (30s default) and NEVER write
 *   to Redis L2 (deflects invalid-key brute-force without polluting Redis or evicting hot keys).
 * - PG `auth_cache_invalidation_outbox` inserts are disabled by default (0 consumers) and
 *   retained behind opt-in env `VM2API_ENABLE_CACHE_OUTBOX=1` / `VM2API_ENABLE_AUTH_OUTBOX=1`.
 */
import { BoundedLruCache } from './cache-client.mjs'

const PREFIX = 'apikey:auth:'
const DOMAIN_PREFIX = 'apikey:'
const CACHE_SCHEMA_VERSION = 1
const DEFAULT_NEG_TTL_MS = 30_000
const DEFAULT_L1_MAX_ITEMS = 8_192
const EMBEDDED_DEFAULT_L1_MAX_ITEMS = 1_024
const DEFAULT_NEG_MAX_ITEMS = 4_096
const EMBEDDED_DEFAULT_NEG_MAX_ITEMS = 256

function parseIntClamped(raw, fallback, min, max) {
  if (raw == null || raw === '') return fallback
  const n = Number.parseInt(String(raw), 10)
  if (!Number.isFinite(n)) return fallback
  return Math.max(min, Math.min(max, n))
}

export function resolveApiKeyCacheLimits({ env = process.env, negMaxItems } = {}) {
  const isEmbedded = String(env?.KIN_GATEWAY_EMBEDDED || '').trim() === '1'
  const l1MaxItems = parseIntClamped(
    env?.VM2API_CACHE_L1_MAX_ITEMS,
    isEmbedded ? EMBEDDED_DEFAULT_L1_MAX_ITEMS : DEFAULT_L1_MAX_ITEMS,
    128,
    200_000,
  )
  const resolvedNegMaxItems = parseIntClamped(
    negMaxItems ?? env?.VM2API_APIKEY_NEG_CACHE_MAX_ITEMS,
    isEmbedded ? EMBEDDED_DEFAULT_NEG_MAX_ITEMS : DEFAULT_NEG_MAX_ITEMS,
    64,
    65_536,
  )
  return { l1MaxItems, negMaxItems: resolvedNegMaxItems }
}

function parseBoolEnv(raw) {
  if (raw == null || raw === '') return false
  return ['1', 'true', 'yes', 'on'].includes(String(raw).trim().toLowerCase())
}

function resolveOutboxEnabled(explicit) {
  if (typeof explicit === 'boolean') return explicit
  return parseBoolEnv(process.env.VM2API_ENABLE_AUTH_OUTBOX) || parseBoolEnv(process.env.VM2API_ENABLE_CACHE_OUTBOX)
}

export class ApiKeyCache {
  constructor(
    cacheClient,
    {
      ttlMs = 60_000,
      l1TtlMs = null,
      l2TtlMs = null,
      negTtlMs = DEFAULT_NEG_TTL_MS,
      negMaxItems,
      version = CACHE_SCHEMA_VERSION,
      pgPool = null,
      enableOutbox,
      env = process.env,
    } = {},
  ) {
    const limits = resolveApiKeyCacheLimits({ env, negMaxItems })
    this.cache = cacheClient
    this.ttlMs = Math.max(1_000, Number(ttlMs) || 60_000)
    this.l1TtlMs = Math.max(1_000, Number(l1TtlMs) || Math.min(this.ttlMs, 15_000))
    this.l2TtlMs = Math.max(1_000, Number(l2TtlMs) || this.ttlMs)
    this.negTtlMs = Math.max(1_000, Number(negTtlMs) || DEFAULT_NEG_TTL_MS)
    this.version = Number(version) || CACHE_SCHEMA_VERSION
    this.pgPool = pgPool
    this.enableOutbox = resolveOutboxEnabled(enableOutbox)
    this.negCache = new BoundedLruCache(limits.negMaxItems)
    this._inflight = new Map() // keyHash -> { promise, invalidated }
    this._l2StaleUntil = new Map() // keyHash -> expiresAtMs
    this._l2AllStaleUntil = 0

    if (this.cache?.onInvalidate) {
      this._unsubscribe = this.cache.onInvalidate((payload) => {
        if (!payload) return
        if (payload.bypass_all_l2 === true) {
          this.markAllL2Stale()
          this.negCache.clear()
          for (const inf of this._inflight.values()) inf.invalidated = true
          this._inflight.clear()
        }
        const markHash = (k) => {
          if (typeof k === 'string' && k.startsWith(PREFIX)) {
            const hash = k.slice(PREFIX.length)
            this.negCache.delete(hash)
            const inf = this._inflight.get(hash)
            if (inf) {
              inf.invalidated = true
              this._inflight.delete(hash)
            }
            return hash
          }
          return null
        }
        if (Array.isArray(payload.keys)) {
          for (const k of payload.keys) {
            markHash(k)
          }
        }
        if (Array.isArray(payload.bypass_l2_keys)) {
          for (const k of payload.bypass_l2_keys) {
            const hash = markHash(k)
            if (hash) this.markL2Stale(hash)
          }
        }
        if (Array.isArray(payload.prefixes)) {
          if (payload.prefixes.some((p) => p === PREFIX || p === DOMAIN_PREFIX || PREFIX.startsWith(p))) {
            this.negCache.clear()
            for (const inf of this._inflight.values()) inf.invalidated = true
            this._inflight.clear()
          }
        }
      })
    }
  }

  _l2BypassTtlMs() {
    return Math.max(this.l2TtlMs + 5_000, 65_000)
  }

  markL2Stale(keyHash) {
    if (!keyHash) return
    const hash = String(keyHash)
    this._l2StaleUntil.set(hash, Date.now() + this._l2BypassTtlMs())
    this.cache?.l1?.delete(`${PREFIX}${hash}`)
    this.negCache.delete(hash)
  }

  markAllL2Stale() {
    this._l2AllStaleUntil = Date.now() + this._l2BypassTtlMs()
    this.cache?.l1?.deleteByPrefix(DOMAIN_PREFIX)
    this.negCache.clear()
  }

  isL2Bypassed(keyHash) {
    const now = Date.now()
    if (this._l2AllStaleUntil > now) return true
    if (!keyHash) return false
    const hash = String(keyHash)
    const exp = this._l2StaleUntil.get(hash)
    if (!exp) return false
    if (exp > now) return true
    this._l2StaleUntil.delete(hash)
    return false
  }

  setPgPool(pgPool) {
    this.pgPool = pgPool || null
  }

  _wrap(record) {
    return { v: this.version, data: record }
  }

  _unwrap(raw) {
    if (raw && typeof raw === 'object' && 'v' in raw && 'data' in raw) {
      if (raw.v !== this.version) return { valid: false, value: null }
      return { valid: true, value: raw.data }
    }
    // Backward compatibility with any unwrapped record placed in L1
    return { valid: true, value: raw }
  }

  _jitteredNegTtl() {
    if (this.cache?._applyJitter) {
      return this.cache._applyJitter(this.negTtlMs, 0, true)
    }
    return this.negTtlMs
  }

  /** Fast synchronous L1 lookup for hot-path auth middleware. */
  getSync(keyHash) {
    if (!keyHash || !this.cache?.enabled) return { hit: false, value: null }
    const hash = String(keyHash)
    if (this.isL2Bypassed(hash)) return { hit: false, value: null }
    const key = `${PREFIX}${hash}`
    const res = this.cache.getL1(key)
    if (res.hit) {
      const unpacked = this._unwrap(res.value)
      if (unpacked.valid) return { hit: true, value: unpacked.value }
      this.cache.l1?.delete(key)
      return { hit: false, value: null }
    }
    const neg = this.negCache.get(hash)
    if (neg.hit) return { hit: true, value: null }
    return { hit: false, value: null }
  }

  /** Populate L1 only (guarded L2 writes go through get()). */
  putSync(keyHash, record) {
    if (!keyHash || !this.cache?.enabled) return
    const hash = String(keyHash)
    if (this.isL2Bypassed(hash)) return
    const key = `${PREFIX}${hash}`
    if (!record) {
      this.cache.l1?.delete(key)
      this.negCache.set(hash, true, this._jitteredNegTtl())
      return
    }
    this.negCache.delete(hash)
    const wrapped = this._wrap(record)
    this.cache.setL1(key, wrapped, this.l1TtlMs, 0, true)
  }

  /**
   * Full async L1 -> bounded L1 negCache -> Redis L2 -> singleflight loader read-through.
   * Negative results are cached ONLY in bounded L1 (`negTtlMs`) and never written to Redis.
   */
  async get(keyHash, loader = null) {
    if (!keyHash) return null
    const hash = String(keyHash)
    if (!this.cache?.enabled) {
      return typeof loader === 'function' ? loader() : null
    }

    const key = `${PREFIX}${hash}`
    const bypassL2 = this.isL2Bypassed(hash)

    // 1 & 2. Positive and negative L1 (skipped while L2 bypass / fail-closed window is active)
    if (!bypassL2) {
      const l1Res = this.cache.getL1(key)
      if (l1Res.hit) {
        const unpacked = this._unwrap(l1Res.value)
        if (unpacked.valid) return unpacked.value
        this.cache.l1?.delete(key)
      }

      if (this.negCache.get(hash).hit) return null
    }

    // 3. Redis L2 (skipped while L2 bypass marker is active after a failed DEL)
    if (this.cache.hasRedis && !bypassL2) {
      const l2Res = await this.cache.get(key, {
        useL2: true,
        prefixes: [DOMAIN_PREFIX, PREFIX],
        maxL1TtlMs: this.l1TtlMs,
      })
      if (l2Res.hit) {
        if (this.isL2Bypassed(hash)) {
          this.cache.l1?.delete(key)
        } else {
          const unpacked = this._unwrap(l2Res.value)
          if (unpacked.valid) return unpacked.value
          // Version mismatch: evict stale entry and reload
          await this.cache.invalidate({ keys: [key], extraPrefixes: [DOMAIN_PREFIX, PREFIX], broadcast: false })
        }
      }
    }

    if (typeof loader !== 'function') return null

    // 4. Singleflight DB load
    const existing = this._inflight.get(hash)
    if (existing) {
      this.cache.singleflightCoalesced += 1
      return existing.promise
    }

    const token = { invalidated: false, promise: null }
    const promise = (async () => {
      const invEpBefore = typeof this.cache._invalidationEpoch === 'number' ? this.cache._invalidationEpoch : null
      const verBefore =
        this.cache.hasRedis && typeof this.cache.readKeyVersion === 'function'
          ? await this.cache.readKeyVersion(key, [DOMAIN_PREFIX, PREFIX])
          : null
      const rec = await loader()
      if (!token.invalidated) {
        if (!rec) {
          this.cache.l1?.delete(key)
          this.negCache.set(hash, true, this._jitteredNegTtl())
          return null
        }
        this.negCache.delete(hash)
        if (this.cache.hasRedis) {
          const hasValidVersion =
            verBefore != null &&
            Array.isArray(verBefore.versionKeys) &&
            verBefore.versionKeys.length > 0 &&
            Array.isArray(verBefore.expectedVersions) &&
            verBefore.expectedVersions.length === verBefore.versionKeys.length
          const wrote = hasValidVersion
            ? await this.cache.set(key, this._wrap(rec), {
                ttlMs: this.l2TtlMs,
                l1TtlMs: this.l1TtlMs,
                jitter: true,
                useL2: true,
                prefixes: [DOMAIN_PREFIX, PREFIX],
                expectedVersion: verBefore,
                expectedInvalidationEpoch: invEpBefore,
              })
            : false
          if (wrote !== false && !token.invalidated) {
            this._l2StaleUntil.delete(hash)
          } else {
            this.markL2Stale(hash)
          }
        } else {
          const wrote = await this.cache.set(key, this._wrap(rec), {
            ttlMs: this.l2TtlMs,
            l1TtlMs: this.l1TtlMs,
            jitter: true,
            useL2: false,
            prefixes: [DOMAIN_PREFIX, PREFIX],
            expectedInvalidationEpoch: invEpBefore,
          })
          if (wrote !== false && !token.invalidated && !this.cache.redis && !this.cache.redisConfig?.enabled) {
            this._l2StaleUntil.delete(hash)
          }
        }
      }
      return rec || null
    })().finally(() => {
      if (this._inflight.get(hash) === token) this._inflight.delete(hash)
    })

    token.promise = promise
    this._inflight.set(hash, token)
    return promise
  }

  /** Backward-compatible alias for `get(keyHash, loader)`. */
  async getOrLoad(keyHash, loader) {
    return this.get(keyHash, loader)
  }

  /** Precisely evict one key hash from L1 + L2 and broadcast cross-instance invalidation. */
  async invalidateHash(keyHash, reason = 'updated', { committedBillingOps = [] } = {}) {
    if (!keyHash || !this.cache) return
    const hash = String(keyHash)
    this.negCache.delete(hash)
    const inf = this._inflight.get(hash)
    if (inf) {
      inf.invalidated = true
      this._inflight.delete(hash)
    }
    const res = await this.cache.invalidate({
      keys: [`${PREFIX}${hash}`],
      extraPrefixes: [DOMAIN_PREFIX, PREFIX],
      committedBillingOps,
    })
    if (res && res.l2Ok === false) {
      this.markL2Stale(hash)
    }
    if (this.enableOutbox && this.pgPool) {
      this.pgPool
        .query('INSERT INTO auth_cache_invalidation_outbox (key_hash, reason) VALUES ($1, $2)', [hash, String(reason)])
        .catch(() => {})
    }
  }

  /** Backward-compatible alias for `invalidateHash`. */
  async invalidateByHash(keyHash, reason = 'updated') {
    return this.invalidateHash(keyHash, reason)
  }

  async invalidateAll() {
    this.negCache.clear()
    for (const inf of this._inflight.values()) inf.invalidated = true
    this._inflight.clear()
    if (!this.cache) return
    await this.cache.invalidate({ prefixes: [PREFIX] })
  }
}
