/**
 * Billing, rate-limit window, and API-key usage dirty-set write-behind cache.
 *
 * Modeled on sub2api's `billing_cache.go` and `user_platform_quota_flusher.go`:
 * - Uses jittered TTL (`5m - rand(30s)`) to prevent synchronized cache stampedes.
 * - Atomic balance deduction & window increment via Lua (epoch-versioned keys).
 * - Dirty-Set Write-Behind for API key usage deltas (`accumulateKeyUsage`,
 *   `popDirtyKeyUsage`, `readdDirtyKeyUsage`): atomic Lua `HINCRBYFLOAT` + `SADD dirty`,
 *   `SPOP` + Pipeline atomic drain, with identical in-process Map fallback when Redis is absent.
 */

import crypto from 'node:crypto'

const DOMAIN_PREFIX = 'billing:'
const BALANCE_PREFIX = 'billing:bal:'
const RATE_LIMIT_PREFIX = 'billing:rl:'
const DIRTY_SET_KEY = 'billing:keyusage:dirty'
const DIRTY_HASH_PREFIX = 'billing:keyusage:delta:'
const DIRTY_INFLIGHT_PREFIX = 'billing:keyusage:inflight:'
const DIRTY_INFLIGHT_ZSET_KEY = 'billing:keyusage:inflight_zset'
const DEFAULT_INFLIGHT_LEASE_MS = 30_000
const DEFAULT_TTL_MS = 300_000
const DEFAULT_JITTER_MS = 30_000

const USAGE_NUMERIC_FIELDS = [
  'requests',
  'quota_requests_used',
  'tokens_in',
  'tokens_out',
  'cache_read_tokens',
  'cache_creation_tokens',
  'cost',
]

// Atomically subtract cost from cached balance only if key exists (avoids resurrecting evicted keys)
const DEDUCT_BALANCE_LUA = `
local cur = redis.call('GET', KEYS[1])
if not cur then
  return nil
end
local next = tonumber(cur) - tonumber(ARGV[1])
local pttl = redis.call('PTTL', KEYS[1])
if pttl > 0 then
  redis.call('SET', KEYS[1], tostring(next), 'PX', pttl)
else
  redis.call('SET', KEYS[1], tostring(next), 'PX', tonumber(ARGV[2]))
end
return tostring(next)
`

// Atomically increment a rate-limit usage counter with expiry
const INCR_WINDOW_LUA = `
local cur = redis.call('GET', KEYS[1])
local delta = tonumber(ARGV[1])
local ttl = tonumber(ARGV[2])
local next = (tonumber(cur) or 0) + delta
if cur then
  local pttl = redis.call('PTTL', KEYS[1])
  if pttl > 0 then
    redis.call('SET', KEYS[1], tostring(next), 'PX', pttl)
  else
    redis.call('SET', KEYS[1], tostring(next), 'PX', ttl)
  end
else
  redis.call('SET', KEYS[1], tostring(next), 'PX', ttl)
end
return tostring(next)
`

// Atomically accumulate API key usage deltas into a hash and register keyId in the dirty set
const ACCUMULATE_KEY_USAGE_LUA = `
local hashKey = KEYS[1]
local dirtyKey = KEYS[2]
local reqs = tonumber(ARGV[1]) or 0
local quotaReqs = tonumber(ARGV[2]) or 0
local tokIn = tonumber(ARGV[3]) or 0
local tokOut = tonumber(ARGV[4]) or 0
local cacheRead = tonumber(ARGV[5]) or 0
local cacheCreate = tonumber(ARGV[6]) or 0
local cost = tonumber(ARGV[7]) or 0
local lastUsedAt = ARGV[8] or ''
local keyId = ARGV[9]

if reqs ~= 0 then redis.call('HINCRBYFLOAT', hashKey, 'requests', reqs) end
if quotaReqs ~= 0 then redis.call('HINCRBYFLOAT', hashKey, 'quota_requests_used', quotaReqs) end
if tokIn ~= 0 then redis.call('HINCRBYFLOAT', hashKey, 'tokens_in', tokIn) end
if tokOut ~= 0 then redis.call('HINCRBYFLOAT', hashKey, 'tokens_out', tokOut) end
if cacheRead ~= 0 then redis.call('HINCRBYFLOAT', hashKey, 'cache_read_tokens', cacheRead) end
if cacheCreate ~= 0 then redis.call('HINCRBYFLOAT', hashKey, 'cache_creation_tokens', cacheCreate) end
if cost ~= 0 then redis.call('HINCRBYFLOAT', hashKey, 'cost', cost) end
if lastUsedAt ~= '' then
  local prev = redis.call('HGET', hashKey, 'last_used_at')
  if (not prev) or (lastUsedAt > prev) then
    redis.call('HSET', hashKey, 'last_used_at', lastUsedAt)
  end
end
redis.call('PERSIST', hashKey)
redis.call('SADD', dirtyKey, keyId)
redis.call('PERSIST', dirtyKey)
return 1
`

// Phase 1: Atomically move one key's accumulated usage hash into an inflight staging hash
// under a lease + unique `_lease_gen` so a lost response or slow DB commit never drops or mis-acks deltas.
const CLAIM_KEY_USAGE_LUA = `
local deltaKey = KEYS[1]
local inflightKey = KEYS[2]
local dirtyKey = KEYS[3]
local inflightZset = KEYS[4]
local keyId = ARGV[1]
local nowMs = tonumber(ARGV[2]) or 0
local leaseUntil = tonumber(ARGV[3]) or 0
local leaseGen = ARGV[4] or ''
if leaseGen == '' then
  leaseGen = tostring(leaseUntil)
end

local existingLease = redis.call('ZSCORE', inflightZset, keyId)
if existingLease and tonumber(existingLease) > nowMs then
  return {}
end

local deltaVals = redis.call('HGETALL', deltaKey)
for i = 1, #deltaVals, 2 do
  local f = deltaVals[i]
  local v = deltaVals[i + 1]
  if f ~= '_lease_gen' then
    if f == 'last_used_at' then
      local prev = redis.call('HGET', inflightKey, f)
      if (not prev) or (v > prev) then
        redis.call('HSET', inflightKey, f, v)
      end
    else
      local num = tonumber(v) or 0
      if num ~= 0 then
        redis.call('HINCRBYFLOAT', inflightKey, f, num)
      end
    end
  end
end
if #deltaVals > 0 then
  redis.call('DEL', deltaKey)
end
redis.call('SREM', dirtyKey, keyId)

redis.call('HDEL', inflightKey, '_lease_gen')
local vals = redis.call('HGETALL', inflightKey)
if #vals > 0 then
  redis.call('HSET', inflightKey, '_lease_gen', leaseGen)
  redis.call('PERSIST', inflightKey)
  redis.call('ZADD', inflightZset, leaseUntil, keyId)
  redis.call('PERSIST', inflightZset)
  return redis.call('HGETALL', inflightKey)
end
redis.call('DEL', inflightKey)
redis.call('ZREM', inflightZset, keyId)
return {}
`

// Phase 2: Post-commit ACK guarded by `_lease_gen` so a slow worker never deletes a newer worker's lease.
const ACK_KEY_USAGE_LUA = `
local inflightKey = KEYS[1]
local inflightZset = KEYS[2]
local keyId = ARGV[1]
local expectedGen = ARGV[2] or ''

local curGen = redis.call('HGET', inflightKey, '_lease_gen')
if not curGen then
  return 0
end
if expectedGen ~= '' and curGen ~= expectedGen then
  return 0
end
redis.call('DEL', inflightKey)
redis.call('ZREM', inflightZset, keyId)
return 1
`

// Roll back an unacknowledged inflight staging hash additively back into the live delta hash + dirty set.
const RECLAIM_KEY_USAGE_LUA = `
local deltaKey = KEYS[1]
local inflightKey = KEYS[2]
local dirtyKey = KEYS[3]
local inflightZset = KEYS[4]
local keyId = ARGV[1]
local expectedGen = ARGV[2] or ''
local nowMs = tonumber(ARGV[3]) or 0

if expectedGen ~= '' then
  local curGen = redis.call('HGET', inflightKey, '_lease_gen')
  if curGen ~= expectedGen then
    return 0
  end
elseif nowMs > 0 then
  local activeLease = redis.call('ZSCORE', KEYS[4], ARGV[1])
  if activeLease and tonumber(activeLease) > nowMs then
    return 0
  end
end

local vals = redis.call('HGETALL', inflightKey)
local hasData = false
for i = 1, #vals, 2 do
  local f = vals[i]
  local v = vals[i + 1]
  if f ~= '_lease_gen' then
    if f == 'last_used_at' then
      if v ~= '' then
        hasData = true
        local prev = redis.call('HGET', deltaKey, f)
        if (not prev) or (v > prev) then
          redis.call('HSET', deltaKey, f, v)
        end
      end
    else
      local num = tonumber(v) or 0
      if num ~= 0 then
        hasData = true
        redis.call('HINCRBYFLOAT', deltaKey, f, num)
      end
    end
  end
end
if hasData then
  redis.call('PERSIST', deltaKey)
  redis.call('SADD', dirtyKey, keyId)
  redis.call('PERSIST', dirtyKey)
end
redis.call('DEL', inflightKey)
redis.call('ZREM', inflightZset, keyId)
return hasData and 1 or 0
`

function normalizeUsageDelta(delta = {}) {
  const requests = Number(delta.requests ?? 0) || 0
  const quotaRequestsUsed = delta.quota_requests_used !== undefined ? Number(delta.quota_requests_used) || 0 : requests
  return {
    requests,
    quota_requests_used: quotaRequestsUsed,
    tokens_in: Number(delta.tokens_in ?? 0) || 0,
    tokens_out: Number(delta.tokens_out ?? 0) || 0,
    cache_read_tokens: Number(delta.cache_read_tokens ?? 0) || 0,
    cache_creation_tokens: Number(delta.cache_creation_tokens ?? 0) || 0,
    cost: Number(delta.cost ?? delta.quota_used ?? 0) || 0,
    last_used_at: delta.last_used_at ? String(delta.last_used_at) : '',
  }
}

function isNonEmptyUsageDelta(d) {
  if (!d) return false
  if (d.last_used_at) return true
  return USAGE_NUMERIC_FIELDS.some((f) => (Number(d[f]) || 0) !== 0)
}

function mergeUsageDeltas(target, addition) {
  for (const f of USAGE_NUMERIC_FIELDS) {
    target[f] = (Number(target[f]) || 0) + (Number(addition[f]) || 0)
  }
  if (addition.last_used_at && (!target.last_used_at || addition.last_used_at > target.last_used_at)) {
    target.last_used_at = addition.last_used_at
  }
  return target
}

function parseRedisHashReply(raw) {
  if (!raw) return null
  const obj = {}
  if (Array.isArray(raw)) {
    if (raw.length === 0) return null
    for (let i = 0; i + 1 < raw.length; i += 2) {
      obj[String(raw[i])] = raw[i + 1]
    }
  } else if (typeof raw === 'object') {
    const keys = Object.keys(raw)
    if (keys.length === 0) return null
    Object.assign(obj, raw)
  } else {
    return null
  }
  return {
    requests: Number(obj.requests) || 0,
    quota_requests_used: Number(obj.quota_requests_used) || 0,
    tokens_in: Number(obj.tokens_in) || 0,
    tokens_out: Number(obj.tokens_out) || 0,
    cache_read_tokens: Number(obj.cache_read_tokens) || 0,
    cache_creation_tokens: Number(obj.cache_creation_tokens) || 0,
    cost: Number(obj.cost) || 0,
    last_used_at: obj.last_used_at ? String(obj.last_used_at) : null,
  }
}

export class BillingCache {
  constructor(
    cacheClient,
    {
      stateClient = null,
      ttlMs = DEFAULT_TTL_MS,
      jitterMs = DEFAULT_JITTER_MS,
      inflightLeaseMs = DEFAULT_INFLIGHT_LEASE_MS,
    } = {},
  ) {
    this.cache = cacheClient
    this.stateCache = stateClient || cacheClient
    this.ttlMs = Math.max(5_000, Number(ttlMs) || DEFAULT_TTL_MS)
    this.jitterMs = Math.max(0, Number(jitterMs) || DEFAULT_JITTER_MS)
    this._inflightLeaseMs = Math.max(100, Number(inflightLeaseMs) || DEFAULT_INFLIGHT_LEASE_MS)
    /** Fallback in-process dirty set when Redis is unavailable: keyId -> normalized delta */
    this._localDirtyUsage = new Map()
    /** Keys whose claim response or reclaim failed transiently and should be reclaimed next pass (keyId -> leaseGen|'') */
    this._pendingRecoverKeys = new Map()
  }

  async getUserBalance(userId, loader) {
    if (!userId) return 0
    if (!this.cache?.enabled) return loader()
    return this.cache.getOrLoad(`${BALANCE_PREFIX}${userId}`, loader, {
      ttlMs: this.ttlMs,
      jitterMs: this.jitterMs,
      prefixes: [DOMAIN_PREFIX, BALANCE_PREFIX],
    })
  }

  async setUserBalance(userId, balance) {
    if (!userId || !this.cache?.enabled) return
    await this.cache.set(`${BALANCE_PREFIX}${userId}`, Number(balance) || 0, {
      ttlMs: this.ttlMs,
      jitterMs: this.jitterMs,
      prefixes: [DOMAIN_PREFIX, BALANCE_PREFIX],
    })
  }

  /** Atomically deduct amount from cached balance in L2 Redis + update L1. */
  async deductUserBalance(userId, amount) {
    if (!userId || !this.cache?.enabled) return null
    const delta = Number(amount) || 0
    if (delta === 0) return null
    const key = `${BALANCE_PREFIX}${userId}`

    if (this.cache.hasRedis) {
      const evalFn = this.cache.evalLuaVersioned || this.cache.evalLua
      const luaRes = await evalFn.call(this.cache, DEDUCT_BALANCE_LUA, [key], [String(delta), String(this.ttlMs)], {
        prefixes: [DOMAIN_PREFIX, BALANCE_PREFIX],
      })
      if (luaRes != null) {
        const next = Number(luaRes)
        if (Number.isFinite(next)) {
          this.cache.setL1(key, next, this.ttlMs, this.jitterMs)
          return next
        }
      }
    }

    const l1 = this.cache.getL1(key)
    if (l1.hit && Number.isFinite(Number(l1.value))) {
      const next = Number(l1.value) - delta
      this.cache.setL1(key, next, this.ttlMs, this.jitterMs)
      return next
    }
    return null
  }

  async invalidateUserBalance(userId) {
    if (!userId || !this.cache) return
    await this.cache.invalidate({ keys: [`${BALANCE_PREFIX}${userId}`] })
  }

  async recordKeyWindowUsage(apiKeyId, windowName, costDelta, windowTtlMs) {
    if (!apiKeyId || !windowName || !this.cache?.enabled) return null
    const delta = Number(costDelta) || 0
    const ttl = Math.max(1_000, Number(windowTtlMs) || 3_600_000)
    const key = `${RATE_LIMIT_PREFIX}${apiKeyId}:${windowName}`

    const prefixes = [DOMAIN_PREFIX, RATE_LIMIT_PREFIX, `${RATE_LIMIT_PREFIX}${apiKeyId}:`]
    if (this.stateCache === this.cache) {
      if (this.cache.hasRedis) {
        const evalFn = this.cache.evalLuaVersioned || this.cache.evalLua
        const res = await evalFn.call(this.cache, INCR_WINDOW_LUA, [key], [String(delta), String(ttl)], {
          prefixes,
        })
        if (res != null && Number.isFinite(Number(res))) {
          const next = Number(res)
          this.cache.setL1(key, next, Math.min(ttl, 30_000))
          return next
        }
      }
    } else if (this.stateCache?.hasRedis) {
      // Keep epoch:* counters on redis-cache (volatile-lru) while storing billing:rl:* on redis-state (noeviction).
      const tag =
        typeof this.cache._computeEpochTag === 'function' ? await this.cache._computeEpochTag(key, prefixes) : ''
      const versionedKey = tag ? `v:${tag}:${key}` : key
      const res = await this.stateCache.evalLua(INCR_WINDOW_LUA, [versionedKey], [String(delta), String(ttl)])
      if (res != null && Number.isFinite(Number(res))) {
        const next = Number(res)
        this.cache.setL1(key, next, Math.min(ttl, 30_000))
        return next
      }
    }

    const cur = this.cache.getL1(key)
    const next = (cur.hit ? Number(cur.value) || 0 : 0) + delta
    this.cache.setL1(key, next, ttl)
    return next
  }

  async invalidateApiKey(apiKeyId) {
    if (!apiKeyId || !this.cache) return
    await this.cache.invalidate({ prefixes: [`${RATE_LIMIT_PREFIX}${apiKeyId}:`] })
  }

  async invalidateAll() {
    if (!this.cache) return
    await this.cache.invalidate({ prefixes: [BALANCE_PREFIX, RATE_LIMIT_PREFIX] })
  }

  _accumulateLocalDirty(keyId, delta) {
    const id = String(keyId)
    const existing = this._localDirtyUsage.get(id)
    if (existing) {
      mergeUsageDeltas(existing, delta)
    } else {
      this._localDirtyUsage.set(id, { ...delta })
    }
  }

  /**
   * Accumulate API key usage delta into the Redis dirty set (atomic Lua HINCRBYFLOAT + SADD)
   * or in-process Map when Redis is unavailable.
   */
  async accumulateKeyUsage(keyId, delta = {}) {
    if (!keyId) return false
    const id = String(keyId)
    const norm = normalizeUsageDelta(delta)
    if (!isNonEmptyUsageDelta(norm)) return false

    if (this.stateCache?.hasRedis) {
      const res = await this.stateCache.evalLua(
        ACCUMULATE_KEY_USAGE_LUA,
        [`${DIRTY_HASH_PREFIX}${id}`, DIRTY_SET_KEY],
        [
          String(norm.requests),
          String(norm.quota_requests_used),
          String(norm.tokens_in),
          String(norm.tokens_out),
          String(norm.cache_read_tokens),
          String(norm.cache_creation_tokens),
          String(norm.cost),
          norm.last_used_at,
          id,
        ],
      )
      if (res != null) return true
    }

    this._accumulateLocalDirty(id, norm)
    return true
  }

  async _reclaimInflightKeys(redis, dirtyRedisKey, inflightZsetKey, items, { nowMs = 0 } = {}) {
    if (!items?.length) return
    const pipe = redis.pipeline()
    if (typeof pipe?.eval !== 'function') return
    const normalized = items.map((item) =>
      typeof item === 'string'
        ? { keyId: item, leaseGen: '' }
        : { keyId: String(item.keyId || ''), leaseGen: String(item.leaseGen || '') },
    )
    for (const { keyId, leaseGen } of normalized) {
      if (!keyId) continue
      const dKey = this.stateCache.redisKey(`${DIRTY_HASH_PREFIX}${keyId}`)
      const iKey = this.stateCache.redisKey(`${DIRTY_INFLIGHT_PREFIX}${keyId}`)
      const nowArg = leaseGen ? '0' : String(nowMs || 0)
      pipe.eval(RECLAIM_KEY_USAGE_LUA, 4, dKey, iKey, dirtyRedisKey, inflightZsetKey, keyId, leaseGen, nowArg)
    }
    const results = await pipe.exec()
    if (Array.isArray(results)) {
      for (let i = 0; i < normalized.length; i += 1) {
        const [err] = results[i] || []
        const { keyId, leaseGen } = normalized[i]
        if (!err && keyId) {
          const cur = this._pendingRecoverKeys.get(keyId)
          if (cur === undefined || !leaseGen || cur === leaseGen || cur === '') {
            this._pendingRecoverKeys.delete(keyId)
          }
        }
      }
    }
  }

  /**
   * Phase 1: Claim up to `batchSize` dirty API key usage entries for DB write-behind flush
   * WITHOUT deleting Redis inflight hashes yet. Caller must invoke `ackDirtyKeyUsage(redisClaims)`
   * after DB persistence commits, or `reclaimDirtyKeyUsage(redisClaims)` + `readdDirtyKeyUsage(localEntries)`
   * on failure so crashes or delayed flushes never lose or mis-ack billing deltas.
   */
  async claimDirtyKeyUsage(batchSize = 200) {
    const limit = Math.max(1, Math.min(5_000, Number(batchSize) || 200))
    const merged = new Map()
    const redisClaims = []
    const localEntries = []

    if (this.stateCache?.hasRedis) {
      const redis = this.stateCache.redis
      const dirtyRedisKey = this.stateCache.redisKey(DIRTY_SET_KEY)
      const inflightZsetKey = this.stateCache.redisKey(DIRTY_INFLIGHT_ZSET_KEY)
      let candidateClaims = []
      let usedSpopFallback = false
      try {
        const nowMs = Date.now()
        // Step A: Reclaim pending recovery keys (with leaseGen) + lease-expired inflight hashes first.
        const toReclaim = new Map(this._pendingRecoverKeys)
        if (typeof redis.zrangebyscore === 'function') {
          try {
            const expired = await redis.zrangebyscore(inflightZsetKey, '-inf', nowMs, 'LIMIT', 0, limit)
            if (Array.isArray(expired)) {
              for (const k of expired) {
                if (k && !toReclaim.has(String(k))) toReclaim.set(String(k), '')
              }
            }
          } catch {}
        }
        if (toReclaim.size > 0) {
          const items = [...toReclaim.entries()].map(([keyId, leaseGen]) => ({ keyId, leaseGen }))
          await this._reclaimInflightKeys(redis, dirtyRedisKey, inflightZsetKey, items, { nowMs })
        }

        // Step B: Peek candidate dirty keyIds without destructively popping them.
        let picked = null
        if (typeof redis.srandmember === 'function') {
          picked = await redis.srandmember(dirtyRedisKey, limit)
        } else if (typeof redis.spop === 'function') {
          usedSpopFallback = true
          picked = await redis.spop(dirtyRedisKey, limit)
        }
        const rawIds = Array.isArray(picked) ? picked.filter(Boolean).map(String) : picked ? [String(picked)] : []
        const keyIds = [...new Set(rawIds)]

        if (keyIds.length > 0) {
          const leaseUntil = nowMs + this._inflightLeaseMs
          const pipe = redis.pipeline()
          const canPipeEval = typeof pipe.eval === 'function'
          candidateClaims = keyIds.map((keyId) => ({
            keyId,
            leaseGen: canPipeEval ? crypto.randomUUID().replace(/-/g, '') : '',
          }))
          for (const { keyId, leaseGen } of candidateClaims) {
            const dKey = this.stateCache.redisKey(`${DIRTY_HASH_PREFIX}${keyId}`)
            const iKey = this.stateCache.redisKey(`${DIRTY_INFLIGHT_PREFIX}${keyId}`)
            if (canPipeEval) {
              pipe.eval(
                CLAIM_KEY_USAGE_LUA,
                4,
                dKey,
                iKey,
                dirtyRedisKey,
                inflightZsetKey,
                keyId,
                String(nowMs),
                String(leaseUntil),
                leaseGen,
              )
            } else {
              pipe.hgetall(dKey)
              pipe.del(dKey)
            }
          }
          const results = await pipe.exec()
          const failedItems = []
          const emptyClaims = []
          if (Array.isArray(results)) {
            for (let i = 0; i < candidateClaims.length; i += 1) {
              const { keyId, leaseGen } = candidateClaims[i]
              const idx = canPipeEval ? i : i * 2
              const [err, raw] = results[idx] || []
              if (err) {
                failedItems.push({ keyId, leaseGen })
                continue
              }
              const parsed = parseRedisHashReply(raw)
              if (parsed && isNonEmptyUsageDelta(parsed)) {
                const entry = { keyId, ...parsed }
                merged.set(keyId, entry)
                if (canPipeEval) {
                  redisClaims.push({ keyId, leaseGen })
                } else {
                  localEntries.push({ ...entry })
                }
              } else if (canPipeEval && Array.isArray(raw) && raw.length > 0) {
                emptyClaims.push({ keyId, leaseGen })
              } else if (canPipeEval && raw && !Array.isArray(raw) && Object.keys(raw).length > 0) {
                emptyClaims.push({ keyId, leaseGen })
              }
            }
          } else {
            failedItems.push(...candidateClaims)
          }

          if (emptyClaims.length > 0) {
            await this.ackDirtyKeyUsage(emptyClaims).catch(() => {})
          }

          if (failedItems.length > 0) {
            for (const { keyId, leaseGen } of failedItems) {
              this._pendingRecoverKeys.set(keyId, leaseGen)
            }
            if (usedSpopFallback && typeof redis.sadd === 'function') {
              await redis.sadd(dirtyRedisKey, ...failedItems.map((it) => it.keyId)).catch(() => {})
            }
            await this._reclaimInflightKeys(redis, dirtyRedisKey, inflightZsetKey, failedItems).catch(() => {})
          }
          candidateClaims = []
        }
      } catch {
        this.stateCache.l2Errors += 1
        if (candidateClaims.length > 0) {
          for (const { keyId, leaseGen } of candidateClaims) {
            this._pendingRecoverKeys.set(keyId, leaseGen)
          }
          if (usedSpopFallback && typeof redis?.sadd === 'function') {
            await redis.sadd(dirtyRedisKey, ...candidateClaims.map((it) => it.keyId)).catch(() => {})
          }
          await this._reclaimInflightKeys(redis, dirtyRedisKey, inflightZsetKey, candidateClaims).catch(() => {})
        }
      }
    }

    // Drain any locally buffered dirty entries (no-Redis mode or transient Redis blip)
    if (this._localDirtyUsage.size > 0 && merged.size < limit) {
      const toRemove = []
      for (const [keyId, delta] of this._localDirtyUsage) {
        if (merged.size >= limit && !merged.has(keyId)) break
        toRemove.push(keyId)
        if (!isNonEmptyUsageDelta(delta)) continue
        const localEntry = {
          keyId,
          ...delta,
          last_used_at: delta.last_used_at || null,
        }
        localEntries.push(localEntry)
        const existing = merged.get(keyId)
        if (existing) {
          mergeUsageDeltas(existing, delta)
        } else {
          merged.set(keyId, { ...localEntry })
        }
      }
      for (const id of toRemove) this._localDirtyUsage.delete(id)
    }

    return { entries: [...merged.values()], redisClaims, localEntries }
  }

  /**
   * Phase 2: Post-commit ACK of claimed Redis `inflight` keys guarded by `_lease_gen`.
   */
  async ackDirtyKeyUsage(claims) {
    if (!Array.isArray(claims) || !claims.length || !this.stateCache?.hasRedis) return 0
    const redis = this.stateCache.redis
    const inflightZsetKey = this.stateCache.redisKey(DIRTY_INFLIGHT_ZSET_KEY)
    try {
      const ackPipe = redis.pipeline()
      if (typeof ackPipe?.eval === 'function') {
        for (const item of claims) {
          const keyId = typeof item === 'string' ? item : String(item?.keyId || '')
          const leaseGen = typeof item === 'string' ? '' : String(item?.leaseGen || '')
          if (!keyId) continue
          const iKey = this.stateCache.redisKey(`${DIRTY_INFLIGHT_PREFIX}${keyId}`)
          ackPipe.eval(ACK_KEY_USAGE_LUA, 2, iKey, inflightZsetKey, keyId, leaseGen)
        }
        const results = await ackPipe.exec()
        if (!Array.isArray(results)) return 0
        let acked = 0
        for (const [err, val] of results) {
          if (!err && Number(val) > 0) acked += 1
        }
        return acked
      }
      if (typeof ackPipe?.del === 'function' && typeof ackPipe?.zrem === 'function') {
        const ids = []
        for (const item of claims) {
          const keyId = typeof item === 'string' ? item : String(item?.keyId || '')
          if (!keyId) continue
          ids.push(keyId)
          ackPipe.del(this.stateCache.redisKey(`${DIRTY_INFLIGHT_PREFIX}${keyId}`))
        }
        if (ids.length > 0) {
          ackPipe.zrem(inflightZsetKey, ...ids)
          await ackPipe.exec()
          return ids.length
        }
      }
      return 0
    } catch {
      this.stateCache.l2Errors += 1
      return 0
    }
  }

  /**
   * Reclaim unacknowledged Redis `inflight` hashes back to `delta` + `dirty` on DB failure,
   * guarded by `_lease_gen` so expired/re-leased batches owned by another instance are untouched.
   */
  async reclaimDirtyKeyUsage(claims) {
    if (!Array.isArray(claims) || !claims.length) return 0
    const items = claims
      .map((item) =>
        typeof item === 'string'
          ? { keyId: item, leaseGen: '' }
          : { keyId: String(item?.keyId || ''), leaseGen: String(item?.leaseGen || '') },
      )
      .filter((it) => it.keyId)
    if (!items.length) return 0
    for (const { keyId, leaseGen } of items) {
      this._pendingRecoverKeys.set(keyId, leaseGen)
    }
    if (!this.stateCache?.hasRedis) return 0
    try {
      const redis = this.stateCache.redis
      const dirtyRedisKey = this.stateCache.redisKey(DIRTY_SET_KEY)
      const inflightZsetKey = this.stateCache.redisKey(DIRTY_INFLIGHT_ZSET_KEY)
      await this._reclaimInflightKeys(redis, dirtyRedisKey, inflightZsetKey, items)
      return items.length
    } catch {
      this.stateCache.l2Errors += 1
      return 0
    }
  }

  /**
   * Pop up to `batchSize` dirty API key usage entries for asynchronous DB write-behind flush.
   * Preserved for callers/tests expecting immediate pop semantics; `flushPendingUsage` uses
   * `claimDirtyKeyUsage` -> DB commit -> `ackDirtyKeyUsage` for F05 post-commit safety.
   */
  async popDirtyKeyUsage(batchSize = 200) {
    const { entries, redisClaims } = await this.claimDirtyKeyUsage(batchSize)
    if (redisClaims.length > 0) {
      await this.ackDirtyKeyUsage(redisClaims)
    }
    return entries
  }

  /**
   * Re-add failed flush entries back into the dirty set (additive merge so newer deltas are never lost).
   */
  async readdDirtyKeyUsage(entries) {
    const list = Array.isArray(entries) ? entries : entries ? [entries] : []
    if (!list.length) return 0
    let count = 0
    for (const entry of list) {
      const keyId = entry?.keyId || entry?.api_key_id || entry?.id
      if (!keyId) continue
      const ok = await this.accumulateKeyUsage(keyId, entry)
      if (ok) count += 1
    }
    return count
  }

  pendingLocalDirtyCount() {
    return this._localDirtyUsage.size
  }
}
