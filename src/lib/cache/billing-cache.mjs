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
local raw = redis.call('GET', KEYS[1])
if not raw then
  return nil
end
local rs = string.char(30)
local cur = raw
if string.sub(raw, 1, 7) == rs .. 'vm2wt:' then
  local sep = string.find(raw, rs, 8, true)
  if not sep then
    return nil
  end
  cur = string.sub(raw, sep + 1)
end
if not tonumber(cur) then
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
local inflightKey = KEYS[3]
local reqs = tonumber(ARGV[1]) or 0
local quotaReqs = tonumber(ARGV[2]) or 0
local tokIn = tonumber(ARGV[3]) or 0
local tokOut = tonumber(ARGV[4]) or 0
local cacheRead = tonumber(ARGV[5]) or 0
local cacheCreate = tonumber(ARGV[6]) or 0
local cost = tonumber(ARGV[7]) or 0
local lastUsedAt = ARGV[8] or ''
local keyId = ARGV[9]
local opId = ARGV[10] or ''
local opPayload = ARGV[11] or ''

if opId ~= '' then
  local opField = '_op:' .. opId
  if redis.call('HEXISTS', hashKey, opField) == 1 then
    redis.call('PERSIST', hashKey)
    redis.call('SADD', dirtyKey, keyId)
    redis.call('PERSIST', dirtyKey)
    return 2
  end
  if inflightKey and inflightKey ~= '' and redis.call('HEXISTS', inflightKey, opField) == 1 then
    return 2
  end
end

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
if opId ~= '' and opPayload ~= '' then
  redis.call('HSET', hashKey, '_op:' .. opId, opPayload)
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

local function parsePayload(p)
  local parts = {}
  local start = 1
  for k = 1, 7 do
    local pos = string.find(p, '|', start, true)
    if not pos then return nil end
    parts[k] = string.sub(p, start, pos - 1)
    start = pos + 1
  end
  parts[8] = string.sub(p, start)
  return {
    tonumber(parts[1]) or 0,
    tonumber(parts[2]) or 0,
    tonumber(parts[3]) or 0,
    tonumber(parts[4]) or 0,
    tonumber(parts[5]) or 0,
    tonumber(parts[6]) or 0,
    tonumber(parts[7]) or 0,
    parts[8] or ''
  }
end

local function hasUsage(p)
  return p[1] > 0 or p[2] > 0 or p[3] > 0 or p[4] > 0 or p[5] > 0 or p[6] > 0 or p[7] > 1e-9
end

local function formatPayload(p)
  return string.format(
    '%d|%d|%d|%d|%d|%d|%.17g|%s',
    math.floor(p[1] + 0.5),
    math.floor(p[2] + 0.5),
    math.floor(p[3] + 0.5),
    math.floor(p[4] + 0.5),
    math.floor(p[5] + 0.5),
    math.floor(p[6] + 0.5),
    p[7],
    p[8] or ''
  )
end

local function readHashOpsAndTotals(hashKey)
  local raw = redis.call('HGETALL', hashKey)
  local tot = {0, 0, 0, 0, 0, 0, 0, ''}
  local ops = {}
  for i = 1, #raw, 2 do
    local f = raw[i]
    local v = raw[i + 1]
    if f ~= '_lease_gen' then
      if string.sub(f, 1, 4) == '_op:' then
        local p = parsePayload(v)
        if p then
          table.insert(ops, { f, v, p })
        end
      elseif f == 'requests' then tot[1] = tonumber(v) or 0
      elseif f == 'quota_requests_used' then tot[2] = tonumber(v) or 0
      elseif f == 'tokens_in' then tot[3] = tonumber(v) or 0
      elseif f == 'tokens_out' then tot[4] = tonumber(v) or 0
      elseif f == 'cache_read_tokens' then tot[5] = tonumber(v) or 0
      elseif f == 'cache_creation_tokens' then tot[6] = tonumber(v) or 0
      elseif f == 'cost' then tot[7] = tonumber(v) or 0
      elseif f == 'last_used_at' then tot[8] = v or ''
      end
    end
  end
  local sum = {0, 0, 0, 0, 0, 0, 0}
  for _, op in ipairs(ops) do
    local p = op[3]
    for k = 1, 7 do sum[k] = sum[k] + p[k] end
  end
  local rem = {
    math.max(0, tot[1] - sum[1]),
    math.max(0, tot[2] - sum[2]),
    math.max(0, tot[3] - sum[3]),
    math.max(0, tot[4] - sum[4]),
    math.max(0, tot[5] - sum[5]),
    math.max(0, tot[6] - sum[6]),
    (tot[7] - sum[7]) > 1e-9 and (tot[7] - sum[7]) or 0,
    tot[8]
  }
  return #raw, ops, rem
end

local function mergeOpInto(dstKey, f, payload, p)
  if redis.call('HSETNX', dstKey, f, payload) == 1 then
    if p[1] ~= 0 then redis.call('HINCRBYFLOAT', dstKey, 'requests', p[1]) end
    if p[2] ~= 0 then redis.call('HINCRBYFLOAT', dstKey, 'quota_requests_used', p[2]) end
    if p[3] ~= 0 then redis.call('HINCRBYFLOAT', dstKey, 'tokens_in', p[3]) end
    if p[4] ~= 0 then redis.call('HINCRBYFLOAT', dstKey, 'tokens_out', p[4]) end
    if p[5] ~= 0 then redis.call('HINCRBYFLOAT', dstKey, 'cache_read_tokens', p[5]) end
    if p[6] ~= 0 then redis.call('HINCRBYFLOAT', dstKey, 'cache_creation_tokens', p[6]) end
    if p[7] ~= 0 then redis.call('HINCRBYFLOAT', dstKey, 'cost', p[7]) end
    if p[8] ~= '' then
      local prev = redis.call('HGET', dstKey, 'last_used_at')
      if (not prev) or (p[8] > prev) then
        redis.call('HSET', dstKey, 'last_used_at', p[8])
      end
    end
    return true
  end
  return false
end

local _, _, inflRem = readHashOpsAndTotals(inflightKey)
if hasUsage(inflRem) then
  redis.call('HSETNX', inflightKey, '_op:legacy:' .. keyId .. ':inflight:' .. tostring(nowMs), formatPayload(inflRem))
end

local deltaLen, srcOps, srcRem = readHashOpsAndTotals(deltaKey)
for _, op in ipairs(srcOps) do
  mergeOpInto(inflightKey, op[1], op[2], op[3])
end
if hasUsage(srcRem) then
  mergeOpInto(inflightKey, '_op:legacy:' .. keyId .. ':' .. leaseGen, formatPayload(srcRem), srcRem)
end
if deltaLen > 0 then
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

local function parsePayload(p)
  local parts = {}
  local start = 1
  for k = 1, 7 do
    local pos = string.find(p, '|', start, true)
    if not pos then return nil end
    parts[k] = string.sub(p, start, pos - 1)
    start = pos + 1
  end
  parts[8] = string.sub(p, start)
  return {
    tonumber(parts[1]) or 0,
    tonumber(parts[2]) or 0,
    tonumber(parts[3]) or 0,
    tonumber(parts[4]) or 0,
    tonumber(parts[5]) or 0,
    tonumber(parts[6]) or 0,
    tonumber(parts[7]) or 0,
    parts[8] or ''
  }
end

local function hasUsage(p)
  return p[1] > 0 or p[2] > 0 or p[3] > 0 or p[4] > 0 or p[5] > 0 or p[6] > 0 or p[7] > 1e-9
end

local function formatPayload(p)
  return string.format(
    '%d|%d|%d|%d|%d|%d|%.17g|%s',
    math.floor(p[1] + 0.5),
    math.floor(p[2] + 0.5),
    math.floor(p[3] + 0.5),
    math.floor(p[4] + 0.5),
    math.floor(p[5] + 0.5),
    math.floor(p[6] + 0.5),
    p[7],
    p[8] or ''
  )
end

local function readHashOpsAndTotals(hashKey)
  local raw = redis.call('HGETALL', hashKey)
  local tot = {0, 0, 0, 0, 0, 0, 0, ''}
  local ops = {}
  for i = 1, #raw, 2 do
    local f = raw[i]
    local v = raw[i + 1]
    if f ~= '_lease_gen' then
      if string.sub(f, 1, 4) == '_op:' then
        local p = parsePayload(v)
        if p then
          table.insert(ops, { f, v, p })
        end
      elseif f == 'requests' then tot[1] = tonumber(v) or 0
      elseif f == 'quota_requests_used' then tot[2] = tonumber(v) or 0
      elseif f == 'tokens_in' then tot[3] = tonumber(v) or 0
      elseif f == 'tokens_out' then tot[4] = tonumber(v) or 0
      elseif f == 'cache_read_tokens' then tot[5] = tonumber(v) or 0
      elseif f == 'cache_creation_tokens' then tot[6] = tonumber(v) or 0
      elseif f == 'cost' then tot[7] = tonumber(v) or 0
      elseif f == 'last_used_at' then tot[8] = v or ''
      end
    end
  end
  local sum = {0, 0, 0, 0, 0, 0, 0}
  for _, op in ipairs(ops) do
    local p = op[3]
    for k = 1, 7 do sum[k] = sum[k] + p[k] end
  end
  local rem = {
    math.max(0, tot[1] - sum[1]),
    math.max(0, tot[2] - sum[2]),
    math.max(0, tot[3] - sum[3]),
    math.max(0, tot[4] - sum[4]),
    math.max(0, tot[5] - sum[5]),
    math.max(0, tot[6] - sum[6]),
    (tot[7] - sum[7]) > 1e-9 and (tot[7] - sum[7]) or 0,
    tot[8]
  }
  return #raw, ops, rem
end

local function mergeOpInto(dstKey, f, payload, p)
  if redis.call('HSETNX', dstKey, f, payload) == 1 then
    if p[1] ~= 0 then redis.call('HINCRBYFLOAT', dstKey, 'requests', p[1]) end
    if p[2] ~= 0 then redis.call('HINCRBYFLOAT', dstKey, 'quota_requests_used', p[2]) end
    if p[3] ~= 0 then redis.call('HINCRBYFLOAT', dstKey, 'tokens_in', p[3]) end
    if p[4] ~= 0 then redis.call('HINCRBYFLOAT', dstKey, 'tokens_out', p[4]) end
    if p[5] ~= 0 then redis.call('HINCRBYFLOAT', dstKey, 'cache_read_tokens', p[5]) end
    if p[6] ~= 0 then redis.call('HINCRBYFLOAT', dstKey, 'cache_creation_tokens', p[6]) end
    if p[7] ~= 0 then redis.call('HINCRBYFLOAT', dstKey, 'cost', p[7]) end
    if p[8] ~= '' then
      local prev = redis.call('HGET', dstKey, 'last_used_at')
      if (not prev) or (p[8] > prev) then
        redis.call('HSET', dstKey, 'last_used_at', p[8])
      end
    end
    return true
  end
  return false
end

local _, _, deltaRem = readHashOpsAndTotals(deltaKey)
if hasUsage(deltaRem) then
  redis.call('HSETNX', deltaKey, '_op:legacy:' .. keyId .. ':delta:' .. tostring(nowMs), formatPayload(deltaRem))
end

local _, inflOps, inflRem = readHashOpsAndTotals(inflightKey)
local hasData = false
for _, op in ipairs(inflOps) do
  hasData = true
  mergeOpInto(deltaKey, op[1], op[2], op[3])
end
if hasUsage(inflRem) then
  hasData = true
  local reclaimTag = (expectedGen ~= '' and expectedGen or ('reclaim:' .. tostring(nowMs)))
  mergeOpInto(deltaKey, '_op:legacy:' .. keyId .. ':' .. reclaimTag, formatPayload(inflRem), inflRem)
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

function encodeOpPayload(d) {
  return `${Math.round(Number(d.requests) || 0)}|${Math.round(Number(d.quota_requests_used) || 0)}|${Math.round(Number(d.tokens_in) || 0)}|${Math.round(Number(d.tokens_out) || 0)}|${Math.round(Number(d.cache_read_tokens) || 0)}|${Math.round(Number(d.cache_creation_tokens) || 0)}|${Number(d.cost) || 0}|${d.last_used_at || ''}`
}

function parseOpPayload(raw) {
  if (typeof raw !== 'string') return null
  const parts = []
  let start = 0
  for (let k = 0; k < 7; k += 1) {
    const pos = raw.indexOf('|', start)
    if (pos === -1) return null
    parts.push(raw.slice(start, pos))
    start = pos + 1
  }
  parts.push(raw.slice(start))
  return {
    requests: Number(parts[0]) || 0,
    quota_requests_used: Number(parts[1]) || 0,
    tokens_in: Number(parts[2]) || 0,
    tokens_out: Number(parts[3]) || 0,
    cache_read_tokens: Number(parts[4]) || 0,
    cache_creation_tokens: Number(parts[5]) || 0,
    cost: Number(parts[6]) || 0,
    last_used_at: parts[7] || null,
  }
}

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
  if (Array.isArray(d.ops) && d.ops.length > 0) return true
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
  if (Array.isArray(addition.ops) && addition.ops.length > 0) {
    const existing = Array.isArray(target.ops) ? target.ops : (target.ops = [])
    const seen = new Set(existing.map((op) => op.opId))
    for (const op of addition.ops) {
      if (op?.opId && !seen.has(op.opId)) {
        seen.add(op.opId)
        existing.push(op)
      }
    }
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
  const ops = []
  for (const [f, v] of Object.entries(obj)) {
    if (!f.startsWith('_op:')) continue
    const parsedOp = parseOpPayload(String(v))
    if (parsedOp) {
      ops.push({ opId: f.slice(4), ...parsedOp })
    }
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
    ...(ops.length ? { ops } : {}),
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
      if (typeof this.cache.evalLuaVersioned === 'function') {
        const out = await this.cache.evalLuaVersioned(DEDUCT_BALANCE_LUA, [key], [String(delta), String(this.ttlMs)], {
          prefixes: [DOMAIN_PREFIX, BALANCE_PREFIX],
          withMeta: true,
        })
        if (out?.executed) {
          if (out.value != null) {
            const next = Number(out.value)
            if (Number.isFinite(next)) {
              if (!out.staleL1) this.cache.setL1(key, next, this.ttlMs, this.jitterMs)
              return next
            }
          }
          if (out.staleL1) return null
        } else if (out?.aborted) {
          return null
        }
      } else {
        const luaRes = await this.cache.evalLua(DEDUCT_BALANCE_LUA, [key], [String(delta), String(this.ttlMs)], {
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
    }

    if (typeof this.cache.isKeySkipped === 'function' && this.cache.isKeySkipped(key)) return null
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
        if (typeof this.cache.evalLuaVersioned === 'function') {
          const out = await this.cache.evalLuaVersioned(INCR_WINDOW_LUA, [key], [String(delta), String(ttl)], {
            prefixes,
            withMeta: true,
          })
          if (out?.executed) {
            const next = Number(out.value)
            if (out.value != null && Number.isFinite(next)) {
              if (!out.staleL1) this.cache.setL1(key, next, Math.min(ttl, 30_000))
              return next
            }
            return null
          }
          if (out?.aborted) return null
        } else {
          const res = await this.cache.evalLua(INCR_WINDOW_LUA, [key], [String(delta), String(ttl)], {
            prefixes,
          })
          if (res != null && Number.isFinite(Number(res))) {
            const next = Number(res)
            this.cache.setL1(key, next, Math.min(ttl, 30_000))
            return next
          }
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

    if (typeof this.cache.isKeySkipped === 'function' && this.cache.isKeySkipped(key)) return null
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

  _accumulateLocalDirty(keyId, delta, opId) {
    const id = String(keyId)
    const entryOp = {
      opId,
      requests: delta.requests,
      quota_requests_used: delta.quota_requests_used,
      tokens_in: delta.tokens_in,
      tokens_out: delta.tokens_out,
      cache_read_tokens: delta.cache_read_tokens,
      cache_creation_tokens: delta.cache_creation_tokens,
      cost: delta.cost,
      last_used_at: delta.last_used_at || null,
    }
    const existing = this._localDirtyUsage.get(id)
    if (existing) {
      const existingOps = Array.isArray(existing.ops) ? existing.ops : (existing.ops = [])
      if (existingOps.some((o) => o.opId === opId)) return
      mergeUsageDeltas(existing, { ...delta, ops: [entryOp] })
    } else {
      this._localDirtyUsage.set(id, { ...delta, ops: [entryOp] })
    }
  }

  /**
   * Accumulate API key usage delta into the Redis dirty set (atomic Lua HINCRBYFLOAT + SADD + `_op:` idempotency)
   * or in-process Map when Redis is unavailable.
   */
  async accumulateKeyUsage(keyId, delta = {}) {
    if (!keyId) return false
    const id = String(keyId)
    const norm = normalizeUsageDelta(delta)
    if (!isNonEmptyUsageDelta(norm)) return false
    const opId =
      (typeof delta?.op_id === 'string' && delta.op_id) ||
      (typeof delta?.opId === 'string' && delta.opId) ||
      `node:${crypto.randomUUID().replace(/-/g, '')}`
    const opPayload = encodeOpPayload(norm)

    if (this.stateCache?.hasRedis) {
      const res = await this.stateCache.evalLua(
        ACCUMULATE_KEY_USAGE_LUA,
        [`${DIRTY_HASH_PREFIX}${id}`, DIRTY_SET_KEY, `${DIRTY_INFLIGHT_PREFIX}${id}`],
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
          opId,
          opPayload,
        ],
      )
      if (res != null) return true
    }

    this._accumulateLocalDirty(id, norm, opId)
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
      if (Array.isArray(entry.ops) && entry.ops.length > 0) {
        let entryOk = true
        for (const op of entry.ops) {
          const ok = await this.accumulateKeyUsage(keyId, op)
          if (!ok) entryOk = false
        }
        if (entryOk) count += 1
      } else {
        const ok = await this.accumulateKeyUsage(keyId, entry)
        if (ok) count += 1
      }
    }
    return count
  }

  pendingLocalDirtyCount() {
    return this._localDirtyUsage.size
  }
}
