use super::AccumulatedBillingDelta;
use redis::Script;
use std::sync::OnceLock;

// Exact Lua scripts matching `src/lib/cache/billing-cache.mjs` & `concurrency-cache.mjs`.
// `ARGV[10]` (opId), `ARGV[11]` (opPayload), and optional `KEYS[3]` (inflightKey) prevent replay double-counting.
const ACCUMULATE_KEY_USAGE_LUA: &str = r#"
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
"#;

const CLAIM_KEY_USAGE_LUA: &str = r#"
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

-- Materialize any pre-existing un-op'd legacy counters on inflightKey once before merging deltaKey.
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
"#;

const ACK_KEY_USAGE_LUA: &str = r#"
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
"#;

const RECLAIM_KEY_USAGE_LUA: &str = r#"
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
"#;

const ACQUIRE_SLOT_LUA: &str = r#"
local t = redis.call('TIME')
local now = tonumber(t[1])
local ttl = tonumber(ARGV[1])
local maxSlots = tonumber(ARGV[2])
local reqId = ARGV[3]
local scope = ARGV[4]

redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', now - ttl)
local count = redis.call('ZCARD', KEYS[1])
if count < maxSlots then
  redis.call('ZADD', KEYS[1], now, reqId)
  redis.call('EXPIRE', KEYS[1], ttl + 60)
  redis.call('SADD', KEYS[2], scope)
  return 1
end
return 0
"#;

const RELEASE_SLOT_LUA: &str = r#"
redis.call('ZREM', KEYS[1], ARGV[1])
if redis.call('ZCARD', KEYS[1]) == 0 then
  redis.call('DEL', KEYS[1])
  redis.call('SREM', KEYS[2], ARGV[2])
end
return 1
"#;

const CHECK_AND_INCR_RPM_LUA: &str = r#"
-- The gateway proposes a key, but only Redis decides which minute may be charged.
-- On a boundary or clock skew return before touching the proposed key.
local now = tonumber(redis.call('TIME')[1])
if math.floor(now / tonumber(ARGV[4])) ~= tonumber(ARGV[3]) then
  return {-1, 0, now}
end
local cur = tonumber(redis.call('GET', KEYS[1]) or '0') or 0
local limit = tonumber(ARGV[1])
local ttl = tonumber(ARGV[2])
if cur >= limit then
  return {0, cur, now}
end
local next = redis.call('INCR', KEYS[1])
redis.call('EXPIRE', KEYS[1], ttl)
return {1, next, now}
"#;

pub(super) fn accumulate_key_usage_script() -> &'static Script {
    static SCRIPT: OnceLock<Script> = OnceLock::new();
    SCRIPT.get_or_init(|| Script::new(ACCUMULATE_KEY_USAGE_LUA))
}

pub(super) fn claim_key_usage_script() -> &'static Script {
    static SCRIPT: OnceLock<Script> = OnceLock::new();
    SCRIPT.get_or_init(|| Script::new(CLAIM_KEY_USAGE_LUA))
}

pub(super) fn ack_key_usage_script() -> &'static Script {
    static SCRIPT: OnceLock<Script> = OnceLock::new();
    SCRIPT.get_or_init(|| Script::new(ACK_KEY_USAGE_LUA))
}

pub(super) fn reclaim_key_usage_script() -> &'static Script {
    static SCRIPT: OnceLock<Script> = OnceLock::new();
    SCRIPT.get_or_init(|| Script::new(RECLAIM_KEY_USAGE_LUA))
}

pub(super) fn acquire_slot_script() -> &'static Script {
    static SCRIPT: OnceLock<Script> = OnceLock::new();
    SCRIPT.get_or_init(|| Script::new(ACQUIRE_SLOT_LUA))
}

pub(super) fn release_slot_script() -> &'static Script {
    static SCRIPT: OnceLock<Script> = OnceLock::new();
    SCRIPT.get_or_init(|| Script::new(RELEASE_SLOT_LUA))
}

pub(super) fn check_and_incr_rpm_script() -> &'static Script {
    static SCRIPT: OnceLock<Script> = OnceLock::new();
    SCRIPT.get_or_init(|| Script::new(CHECK_AND_INCR_RPM_LUA))
}

pub(super) fn encode_redis_op_payload(d: &AccumulatedBillingDelta) -> String {
    format!(
        "{}|{}|{}|{}|{}|{}|{:.17}|{}",
        d.requests,
        d.quota_requests_used,
        d.tokens_in,
        d.tokens_out,
        d.cache_read_tokens,
        d.cache_creation_tokens,
        d.cost_usd,
        d.last_used_at.as_deref().unwrap_or("")
    )
}

fn decode_redis_op_payload(key_id: &str, raw: &str) -> Option<AccumulatedBillingDelta> {
    let mut parts = raw.splitn(8, '|');
    let requests = parts.next()?.parse::<f64>().ok()?.round() as i64;
    let quota_requests_used = parts.next()?.parse::<f64>().ok()?.round() as i64;
    let tokens_in = parts.next()?.parse::<f64>().ok()?.round() as i64;
    let tokens_out = parts.next()?.parse::<f64>().ok()?.round() as i64;
    let cache_read_tokens = parts.next()?.parse::<f64>().ok()?.round() as i64;
    let cache_creation_tokens = parts.next()?.parse::<f64>().ok()?.round() as i64;
    let cost_usd = parts.next()?.parse::<f64>().ok()?;
    let ts = parts.next().unwrap_or("");
    Some(AccumulatedBillingDelta {
        key_id: key_id.to_string(),
        requests,
        quota_requests_used,
        tokens_in,
        tokens_out,
        cache_read_tokens,
        cache_creation_tokens,
        cost_usd,
        last_used_at: (!ts.is_empty()).then(|| ts.to_string()),
    })
}

pub(super) fn parse_redis_hash_ops(
    key_id: &str,
    lease_gen: &str,
    raw: &[String],
) -> Option<(
    AccumulatedBillingDelta,
    Vec<(String, AccumulatedBillingDelta)>,
)> {
    if raw.len() < 2 {
        return None;
    }
    let mut total = AccumulatedBillingDelta {
        key_id: key_id.to_string(),
        ..Default::default()
    };
    let mut ops: Vec<(String, AccumulatedBillingDelta)> = Vec::new();
    let mut i = 0usize;
    while i + 1 < raw.len() {
        let field = raw[i].as_str();
        let val = raw[i + 1].as_str();
        if let Some(op_id) = field.strip_prefix("_op:") {
            if let Some(op_delta) = decode_redis_op_payload(key_id, val) {
                if !op_delta.is_empty() {
                    ops.push((op_id.to_string(), op_delta));
                }
            }
        } else {
            match field {
                "requests" => total.requests = val.parse::<f64>().unwrap_or(0.0).round() as i64,
                "quota_requests_used" => {
                    total.quota_requests_used = val.parse::<f64>().unwrap_or(0.0).round() as i64;
                }
                "tokens_in" => total.tokens_in = val.parse::<f64>().unwrap_or(0.0).round() as i64,
                "tokens_out" => total.tokens_out = val.parse::<f64>().unwrap_or(0.0).round() as i64,
                "cache_read_tokens" => {
                    total.cache_read_tokens = val.parse::<f64>().unwrap_or(0.0).round() as i64;
                }
                "cache_creation_tokens" => {
                    total.cache_creation_tokens = val.parse::<f64>().unwrap_or(0.0).round() as i64;
                }
                "cost" => total.cost_usd = val.parse::<f64>().unwrap_or(0.0),
                "last_used_at" if !val.is_empty() => total.last_used_at = Some(val.to_string()),
                _ => {}
            }
        }
        i += 2;
    }

    if !ops.is_empty() {
        let mut op_sum = AccumulatedBillingDelta {
            key_id: key_id.to_string(),
            ..Default::default()
        };
        for (_, d) in &ops {
            op_sum.merge_from(d);
        }
        return Some((op_sum, ops));
    }
    if !total.is_empty() {
        ops.push((format!("legacy:{key_id}:{lease_gen}"), total.clone()));
    }
    Some((total, ops))
}
