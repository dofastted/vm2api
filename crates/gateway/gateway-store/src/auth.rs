use crate::cache::{CheckedSetOutcome, GatewayCache};
use crate::config::{
    PanelAdminConfig, PanelSessionStoreMode, resolve_panel_admin_from_env,
    resolve_panel_session_store_mode_from_env,
};
use crate::crypto::{constant_time_eq, hmac_sha256_hex, sha256_hex};
use crate::db::StoreDatabase;
use crate::error::StoreError;
use crate::models::{
    ApiKeyAuthRecord, BillingDelta, ConcurrencyPermit, KeyRecentCursor, KeyRecentRequestRow,
    KeyRecentRequestsPage, KeyUsagePeriodBucket, KeyUsagePeriodModel, KeyUsagePeriodSpec,
    RpmChargeBackend, RpmCheckResult, RpmReservation, WindowQuotaState,
};
use crate::traits::AuthStore;
use async_trait::async_trait;
use chrono::{DateTime, TimeZone, Utc};
use compact_str::CompactString;
use dashmap::DashMap;
use parking_lot::Mutex;
use redis::Script;
use scheduler_proto::PoolId;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const MASTER_API_KEY_ID: &str = "__master__";
pub const PANEL_SESSION_KEY_PREFIX: &str = "__panel:";
pub const PANEL_TOKEN_PREFIX: &str = "kin-panel-";

/// Returns `true` for synthetic non-DB authentication records (Master Key or Panel sessions)
/// that must never write billing deltas into the `api_keys` table.
pub fn is_synthetic_auth_key_id(key_id: &str) -> bool {
    key_id == MASTER_API_KEY_ID || key_id.starts_with(PANEL_SESSION_KEY_PREFIX)
}

pub const WINDOW_5H_MS: u64 = 5 * 3_600_000;
pub const WINDOW_1D_MS: u64 = 24 * 3_600_000;
pub const WINDOW_7D_MS: u64 = 7 * 24 * 3_600_000;

const APIKEY_DOMAIN_PREFIX: &str = "apikey:";
const APIKEY_AUTH_PREFIX: &str = "apikey:auth:";
const BILLING_DIRTY_SET_KEY: &str = "billing:keyusage:dirty";
const BILLING_DELTA_HASH_PREFIX: &str = "billing:keyusage:delta:";
const BILLING_INFLIGHT_PREFIX: &str = "billing:keyusage:inflight:";
const BILLING_INFLIGHT_ZSET_KEY: &str = "billing:keyusage:inflight_zset";
const CONC_SLOT_PREFIX: &str = "conc:slot:";
const CONC_ACTIVE_INDEX_KEY: &str = "conc:active:scopes";
const PANEL_SESSION_REDIS_KEY_PREFIX: &str = "session:panel:";
const RPM_KEY_PREFIX: &str = "rpm:";
const MAX_LOCAL_RPM_ENTRIES: usize = 16_384;

const DEFAULT_API_KEY_L1_TTL_MS: u64 = 15_000;
const DEFAULT_API_KEY_L2_TTL_MS: u64 = 300_000;
const DEFAULT_API_KEY_NEG_TTL_MS: u64 = 30_000;
const DEFAULT_SLOT_TTL_SEC: u64 = 300;
const DEFAULT_INFLIGHT_LEASE_MS: u64 = 30_000;
const CACHE_SCHEMA_VERSION: u32 = 1;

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
local cur = tonumber(redis.call('GET', KEYS[1]) or '0') or 0
local limit = tonumber(ARGV[1])
local ttl = tonumber(ARGV[2])
if cur >= limit then
  return {0, cur}
end
local next = redis.call('INCR', KEYS[1])
redis.call('EXPIRE', KEYS[1], ttl)
return {1, next}
"#;

struct ScopeSlotGuard(Option<Box<dyn FnOnce() + Send>>);

impl ScopeSlotGuard {
    fn new(cb: Box<dyn FnOnce() + Send>) -> Self {
        Self(Some(cb))
    }

    fn take(mut self) -> Option<Box<dyn FnOnce() + Send>> {
        self.0.take()
    }
}

impl Drop for ScopeSlotGuard {
    fn drop(&mut self) {
        if let Some(cb) = self.0.take() {
            cb();
        }
    }
}

struct PendingRedisSlotGuard {
    armed: bool,
    cache: Arc<GatewayCache>,
    conn: redis::aio::ConnectionManager,
    slot_key: String,
    active_key: String,
    token: String,
    scope: String,
    rt: Option<tokio::runtime::Handle>,
}

impl PendingRedisSlotGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingRedisSlotGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Some(rt) = self.rt.take() else {
            return;
        };
        let cache = Arc::clone(&self.cache);
        let mut conn = self.conn.clone();
        let slot_key = std::mem::take(&mut self.slot_key);
        let active_key = std::mem::take(&mut self.active_key);
        let token = std::mem::take(&mut self.token);
        let scope = std::mem::take(&mut self.scope);
        rt.spawn(async move {
            let script = release_slot_script();
            let _: Option<i32> = cache
                .state_redis_op(async {
                    script
                        .key(&slot_key)
                        .key(&active_key)
                        .arg(&token)
                        .arg(&scope)
                        .invoke_async(&mut conn)
                        .await
                })
                .await;
        });
    }
}

fn accumulate_key_usage_script() -> &'static Script {
    static SCRIPT: OnceLock<Script> = OnceLock::new();
    SCRIPT.get_or_init(|| Script::new(ACCUMULATE_KEY_USAGE_LUA))
}

fn claim_key_usage_script() -> &'static Script {
    static SCRIPT: OnceLock<Script> = OnceLock::new();
    SCRIPT.get_or_init(|| Script::new(CLAIM_KEY_USAGE_LUA))
}

fn ack_key_usage_script() -> &'static Script {
    static SCRIPT: OnceLock<Script> = OnceLock::new();
    SCRIPT.get_or_init(|| Script::new(ACK_KEY_USAGE_LUA))
}

fn reclaim_key_usage_script() -> &'static Script {
    static SCRIPT: OnceLock<Script> = OnceLock::new();
    SCRIPT.get_or_init(|| Script::new(RECLAIM_KEY_USAGE_LUA))
}

fn acquire_slot_script() -> &'static Script {
    static SCRIPT: OnceLock<Script> = OnceLock::new();
    SCRIPT.get_or_init(|| Script::new(ACQUIRE_SLOT_LUA))
}

fn release_slot_script() -> &'static Script {
    static SCRIPT: OnceLock<Script> = OnceLock::new();
    SCRIPT.get_or_init(|| Script::new(RELEASE_SLOT_LUA))
}

fn check_and_incr_rpm_script() -> &'static Script {
    static SCRIPT: OnceLock<Script> = OnceLock::new();
    SCRIPT.get_or_init(|| Script::new(CHECK_AND_INCR_RPM_LUA))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct VersionedCacheEnvelope<T> {
    v: u32,
    data: T,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClaimedBillingBatch {
    pub entries: Vec<AccumulatedBillingDelta>,
    pub redis_claims: Vec<(String, String)>,
    pub local_entries: Vec<AccumulatedBillingDelta>,
    pub reclaimed: usize,
}

struct InFlightFlushGuard {
    counter: Arc<AtomicUsize>,
    notify: Arc<tokio::sync::Notify>,
}

impl InFlightFlushGuard {
    fn acquire(counter: &Arc<AtomicUsize>, notify: &Arc<tokio::sync::Notify>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self {
            counter: Arc::clone(counter),
            notify: Arc::clone(notify),
        }
    }
}

impl Drop for InFlightFlushGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
        self.notify.notify_waiters();
    }
}

struct AppliedBillingBatch {
    refreshed: Vec<ApiKeyAuthRecord>,
    refresh_failed_ids: Vec<String>,
}

struct LocalOpsRestoreGuard {
    queue: Arc<DashMap<String, BTreeMap<String, AccumulatedBillingDelta>>>,
    dirty_seq: Arc<AtomicU64>,
    ops: Option<Vec<(String, AccumulatedBillingDelta)>>,
}

impl LocalOpsRestoreGuard {
    fn arm(
        queue: &Arc<DashMap<String, BTreeMap<String, AccumulatedBillingDelta>>>,
        dirty_seq: &Arc<AtomicU64>,
        ops: Vec<(String, AccumulatedBillingDelta)>,
    ) -> Self {
        Self {
            queue: Arc::clone(queue),
            dirty_seq: Arc::clone(dirty_seq),
            ops: Some(ops),
        }
    }

    fn disarm(&mut self) {
        self.ops = None;
    }

    fn restore_now(&mut self) {
        if let Some(ops) = self.ops.take() {
            restore_local_dirty_ops_to_map(&self.queue, &self.dirty_seq, &ops);
        }
    }
}

impl Drop for LocalOpsRestoreGuard {
    fn drop(&mut self) {
        self.restore_now();
    }
}

fn restore_local_dirty_ops_to_map(
    queue: &DashMap<String, BTreeMap<String, AccumulatedBillingDelta>>,
    dirty_seq: &AtomicU64,
    ops: &[(String, AccumulatedBillingDelta)],
) {
    if ops.is_empty() {
        return;
    }
    for (op_id, entry) in ops {
        if entry.is_empty() {
            continue;
        }
        queue
            .entry(entry.key_id.clone())
            .or_default()
            .insert(op_id.clone(), entry.clone());
    }
    dirty_seq.fetch_add(1, Ordering::AcqRel);
}

fn is_record_quota_capped(rec: &ApiKeyAuthRecord, now_ms: u64) -> bool {
    if rec.status == "quota_exhausted" {
        return true;
    }
    let usd_hit = rec
        .quota_limit
        .is_some_and(|lim| lim > 0.0 && rec.quota_used >= lim);
    let req_limit = rec.effective_quota_requests();
    let req_hit = req_limit > 0 && rec.effective_quota_requests_used() >= req_limit;
    let win_hit = [
        (&rec.window_5h, WINDOW_5H_MS),
        (&rec.window_1d, WINDOW_1D_MS),
        (&rec.window_7d, WINDOW_7D_MS),
    ]
    .iter()
    .any(|(win, ms)| {
        win.limit.is_some_and(|lim| {
            if lim <= 0.0 {
                return false;
            }
            let (open, used, _) = active_window_usage(win, *ms, now_ms);
            open && used >= lim
        })
    });
    usd_hit || req_hit || win_hit
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AccumulatedBillingDelta {
    pub key_id: String,
    pub requests: i64,
    pub quota_requests_used: i64,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cost_usd: f64,
    pub last_used_at: Option<String>,
}

impl AccumulatedBillingDelta {
    pub fn from_billing_delta(delta: &BillingDelta) -> Self {
        let last_used = if delta.now_ms > 0 {
            Some(ms_to_iso(delta.now_ms))
        } else {
            Some(now_iso())
        };
        Self {
            key_id: delta.api_key_id.to_string(),
            requests: delta.requests as i64,
            quota_requests_used: delta.requests as i64,
            tokens_in: delta.tokens_in as i64,
            tokens_out: delta.tokens_out as i64,
            cache_read_tokens: delta.cache_read as i64,
            cache_creation_tokens: delta.cache_write as i64,
            cost_usd: if delta.cost_usd.is_finite() {
                delta.cost_usd
            } else {
                0.0
            },
            last_used_at: last_used,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.requests == 0
            && self.quota_requests_used == 0
            && self.tokens_in == 0
            && self.tokens_out == 0
            && self.cache_read_tokens == 0
            && self.cache_creation_tokens == 0
            && self.cost_usd.abs() <= 1e-12
            && self.last_used_at.is_none()
    }

    pub fn merge_from(&mut self, other: &Self) {
        self.requests += other.requests;
        self.quota_requests_used += other.quota_requests_used;
        self.tokens_in += other.tokens_in;
        self.tokens_out += other.tokens_out;
        self.cache_read_tokens += other.cache_read_tokens;
        self.cache_creation_tokens += other.cache_creation_tokens;
        self.cost_usd += other.cost_usd;
        if let Some(ref ts) = other.last_used_at {
            match &self.last_used_at {
                Some(prev) if prev >= ts => {}
                _ => self.last_used_at = Some(ts.clone()),
            }
        }
    }

    pub fn subtract(&mut self, flushed: &Self) {
        self.requests = (self.requests - flushed.requests).max(0);
        self.quota_requests_used = (self.quota_requests_used - flushed.quota_requests_used).max(0);
        self.tokens_in = (self.tokens_in - flushed.tokens_in).max(0);
        self.tokens_out = (self.tokens_out - flushed.tokens_out).max(0);
        self.cache_read_tokens = (self.cache_read_tokens - flushed.cache_read_tokens).max(0);
        self.cache_creation_tokens =
            (self.cache_creation_tokens - flushed.cache_creation_tokens).max(0);
        self.cost_usd = (self.cost_usd - flushed.cost_usd).max(0.0);
    }
}

/// Deterministic ascending `key_id` ordering for PG `UNNEST` batches to prevent `40P01` deadlocks.
pub fn sort_billing_entries_by_key_id(entries: &mut [AccumulatedBillingDelta]) {
    entries.sort_by(|a, b| a.key_id.cmp(&b.key_id));
}

/// Evaluate a rolling USD spend window (`5h` / `1d` / `7d`), matching `api-keys.mjs` `rollSpendWindow`.
pub fn roll_spend_window(
    current: &WindowQuotaState,
    window_ms: u64,
    cost: f64,
    now_ms: u64,
    now_iso_str: &str,
) -> WindowQuotaState {
    let start_ms = current.window_start.as_deref().and_then(parse_iso_to_ms);
    let expired_or_unset = match start_ms {
        Some(s) => now_ms.saturating_sub(s) >= window_ms,
        None => true,
    };
    if expired_or_unset {
        WindowQuotaState {
            limit: current.limit,
            used: cost,
            window_start: Some(now_iso_str.to_string()),
        }
    } else {
        WindowQuotaState {
            limit: current.limit,
            used: current.used + cost,
            window_start: current.window_start.clone(),
        }
    }
}

/// Inspect active spend in a rolling window at `now_ms`. Closed/expired windows read `used = 0.0`.
pub fn active_window_usage(
    win: &WindowQuotaState,
    window_ms: u64,
    now_ms: u64,
) -> (bool, f64, Option<u64>) {
    let Some(start_ms) = win.window_start.as_deref().and_then(parse_iso_to_ms) else {
        return (false, 0.0, None);
    };
    if now_ms.saturating_sub(start_ms) < window_ms {
        (true, win.used, Some(start_ms + window_ms))
    } else {
        (false, 0.0, None)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum QuotaCheckVerdict {
    Allowed,
    StatusDisabled {
        status: String,
    },
    Expired {
        expires_at: String,
    },
    RequestsQuotaExhausted {
        limit: i64,
        used: i64,
    },
    UsdQuotaExhausted {
        limit: f64,
        used: f64,
    },
    WindowExceeded {
        window: &'static str,
        limit: f64,
        used: f64,
        reset_at_ms: u64,
    },
}

/// Extract `(quota_requests, quota_requests_used)` from `ApiKeyAuthRecord`.
pub fn extract_request_quota(rec: &ApiKeyAuthRecord) -> (i64, i64) {
    (
        rec.effective_quota_requests(),
        rec.effective_quota_requests_used(),
    )
}

/// Check static status, expiration, request quota, USD quota, and open 5h/1d/7d rolling spend windows.
pub fn check_api_key_quota(rec: &ApiKeyAuthRecord, now_ms: u64) -> QuotaCheckVerdict {
    let req_limit = rec.effective_quota_requests();
    let req_used = rec.effective_quota_requests_used();
    if rec.status != "active" {
        if rec.status == "quota_exhausted" {
            let has_usd_quota = rec.quota_limit.is_some_and(|l| l > 0.0);
            let usd_exhausted = has_usd_quota && rec.quota_used >= rec.quota_limit.unwrap_or(0.0);
            if !usd_exhausted && req_limit > 0 && req_used >= req_limit {
                return QuotaCheckVerdict::RequestsQuotaExhausted {
                    limit: req_limit,
                    used: req_used,
                };
            }
            return QuotaCheckVerdict::UsdQuotaExhausted {
                limit: rec.quota_limit.unwrap_or(0.0),
                used: rec.quota_used,
            };
        }
        return QuotaCheckVerdict::StatusDisabled {
            status: rec.status.to_string(),
        };
    }
    if rec.is_expired(now_ms) {
        return QuotaCheckVerdict::Expired {
            expires_at: rec.effective_expires_at().unwrap_or_default().to_owned(),
        };
    }
    if req_limit > 0 && req_used >= req_limit {
        return QuotaCheckVerdict::RequestsQuotaExhausted {
            limit: req_limit,
            used: req_used,
        };
    }
    if let Some(limit) = rec.quota_limit {
        if limit > 0.0 && rec.quota_used >= limit {
            return QuotaCheckVerdict::UsdQuotaExhausted {
                limit,
                used: rec.quota_used,
            };
        }
    }
    for (name, win, ms) in [
        ("5h", &rec.window_5h, WINDOW_5H_MS),
        ("1d", &rec.window_1d, WINDOW_1D_MS),
        ("7d", &rec.window_7d, WINDOW_7D_MS),
    ] {
        if let Some(limit) = win.limit {
            if limit > 0.0 {
                let (open, used, reset_at) = active_window_usage(win, ms, now_ms);
                if open && used >= limit {
                    return QuotaCheckVerdict::WindowExceeded {
                        window: name,
                        limit,
                        used,
                        reset_at_ms: reset_at.unwrap_or(now_ms + ms),
                    };
                }
            }
        }
    }
    QuotaCheckVerdict::Allowed
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BillingFlushReport {
    pub flushed: usize,
    pub failed: usize,
    pub reclaimed: usize,
}

#[derive(Clone, Debug)]
pub struct AuthStoreConfig {
    pub hash_secret: Option<String>,
    /// Optional explicit Master API Key override.
    /// - `None`: resolves from `VM2API_API_KEY` / `KIN_API_KEY` env vars (matching Node `config.mjs`).
    /// - `Some("")`: explicitly disables Master Key authentication.
    /// - `Some(non_empty)`: uses the provided Master Key verbatim.
    pub master_api_key: Option<String>,
    /// Path to Node's persisted panel session registry (`data/panel-sessions.json`).
    pub panel_sessions_file: Option<PathBuf>,
    /// Optional explicit panel session store mode (`None` reads `VM2API_SESSION_STORE`, default `redis`).
    pub panel_session_store_mode: Option<PanelSessionStoreMode>,
    /// Optional explicit configured env-admin metadata (`None` reads `VM2API_ADMIN_*` / `KIN_ADMIN_*`).
    pub panel_admin: Option<PanelAdminConfig>,
    pub l1_ttl: Duration,
    pub l2_ttl: Duration,
    pub neg_ttl: Duration,
    pub slot_ttl_sec: u64,
    pub inflight_lease_ms: u64,
    pub write_behind_enabled: bool,
}

impl Default for AuthStoreConfig {
    fn default() -> Self {
        Self {
            hash_secret: None,
            master_api_key: None,
            panel_sessions_file: None,
            panel_session_store_mode: None,
            panel_admin: None,
            l1_ttl: Duration::from_millis(DEFAULT_API_KEY_L1_TTL_MS),
            l2_ttl: Duration::from_millis(DEFAULT_API_KEY_L2_TTL_MS),
            neg_ttl: Duration::from_millis(DEFAULT_API_KEY_NEG_TTL_MS),
            slot_ttl_sec: DEFAULT_SLOT_TTL_SEC,
            inflight_lease_ms: DEFAULT_INFLIGHT_LEASE_MS,
            write_behind_enabled: true,
        }
    }
}

/// Resolve the Master API Key matching `src/lib/core/config.mjs` (`VM2API_API_KEY` / `KIN_API_KEY`).
pub fn resolve_master_api_key(explicit: Option<&str>) -> Option<String> {
    if let Some(s) = explicit {
        let trimmed = s.trim();
        return if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        };
    }
    for env_key in ["VM2API_API_KEY", "KIN_API_KEY"] {
        if let Ok(val) = std::env::var(env_key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

#[derive(Clone, Debug, Deserialize)]
struct PanelSessionEntry {
    #[serde(default, alias = "username")]
    user: String,
    #[serde(default)]
    role: Option<String>,
    #[serde(default, alias = "userId")]
    user_id: Option<serde_json::Value>,
    #[serde(default)]
    buyer: Option<serde_json::Value>,
    #[serde(default)]
    exp: f64,
}

fn json_id_to_non_empty_string(val: &serde_json::Value) -> Option<String> {
    match val {
        serde_json::Value::String(s) if !s.is_empty() => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

impl PanelSessionEntry {
    fn is_active_at(&self, now_ms: u64) -> bool {
        self.exp.is_finite() && self.exp > now_ms as f64
    }

    fn bound_user_id(&self) -> Option<String> {
        if let Some(uid) = self.user_id.as_ref().and_then(json_id_to_non_empty_string) {
            return Some(uid);
        }
        self.buyer
            .as_ref()
            .and_then(serde_json::Value::as_object)
            .and_then(|obj| obj.get("id"))
            .and_then(json_id_to_non_empty_string)
    }
}

#[derive(Clone, Debug)]
struct PanelUserRow {
    id: String,
    role: Option<String>,
    status: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ResolvedPanelSubject {
    user: String,
    role: String,
}

enum PanelSessionLookup {
    Hit(PanelSessionEntry),
    Expired,
    Miss,
}

/// Fail-closed validation matching `src/lib/core/security.mjs` (`resolveActivePanelSessionSubject`).
/// Rejects deleted/disabled DB users and username delete+recreate `user_id` mismatches.
/// Permits `user_row == None` only for a live configured env-admin session with no bound user id.
fn resolve_active_panel_session_subject(
    entry: &PanelSessionEntry,
    user_row: Option<&PanelUserRow>,
    configured_admin: &PanelAdminConfig,
) -> Option<ResolvedPanelSubject> {
    let user = entry.user.trim();
    if user.is_empty() {
        return None;
    }
    let entry_role = entry
        .role
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let bound_id = entry.bound_user_id();
    if let Some(rec) = user_row {
        if rec.status.as_deref() != Some("active") {
            return None;
        }
        if let Some(ref bid) = bound_id {
            if !rec.id.is_empty() && rec.id != *bid {
                return None;
            }
        }
        let role = rec
            .role
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(entry_role)
            .unwrap_or("user");
        return Some(ResolvedPanelSubject {
            user: user.to_owned(),
            role: role.to_owned(),
        });
    }
    let is_env_admin = configured_admin.password_configured
        && !configured_admin.username.is_empty()
        && user == configured_admin.username
        && entry_role.is_none_or(|r| r == "admin")
        && bound_id.is_none();
    if !is_env_admin {
        return None;
    }
    Some(ResolvedPanelSubject {
        user: user.to_owned(),
        role: "admin".to_owned(),
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileStatSig {
    len: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    mtime: i64,
    #[cfg(unix)]
    mtime_nsec: i64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
    #[cfg(not(unix))]
    modified: Option<SystemTime>,
}

impl FileStatSig {
    fn from_metadata(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                len: meta.len(),
                ino: meta.ino(),
                mtime: meta.mtime(),
                mtime_nsec: meta.mtime_nsec(),
                ctime: meta.ctime(),
                ctime_nsec: meta.ctime_nsec(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                len: meta.len(),
                modified: meta.modified().ok(),
            }
        }
    }
}

#[derive(Default)]
struct PanelSessionsCache {
    sig: Option<FileStatSig>,
    entries: HashMap<String, PanelSessionEntry>,
}

/// Resolve the HMAC-SHA256 API key hash secret matching `src/lib/admin/api-keys.mjs`.
pub fn resolve_api_key_hash_secret(explicit: Option<&str>) -> String {
    if let Some(s) = explicit.filter(|s| !s.is_empty()) {
        return s.to_string();
    }
    for env_key in [
        "VM2API_API_KEY_HASH_SECRET",
        "KIN_API_KEY_HASH_SECRET",
        "VM2API_DB_SECRET",
        "KIN_DB_SECRET",
        "VM2API_API_KEY",
        "KIN_API_KEY",
    ] {
        if let Ok(val) = std::env::var(env_key) {
            if !val.is_empty() {
                return val;
            }
        }
    }
    "kin-development-api-key-hash-secret".to_string()
}

#[derive(Clone, Debug)]
struct StagedOverlayOp {
    delta: AccumulatedBillingDelta,
    handed_off: bool,
}

/// Concrete production `AuthStore` supporting L1 (`DashMap`) + L2 Redis + PG18,
/// rolling 5h/1d/7d windows, distributed concurrency slots, two-phase Redis Lua billing
/// write-behind (routed to `redis-state` when configured), and synchronous cap-hit
/// immediate flush + invalidation.
pub struct GatewayAuthStore {
    instance_id: String,
    next_op_seq: Arc<AtomicU64>,
    db: StoreDatabase,
    cache: Arc<GatewayCache>,
    hash_secret: String,
    master_api_key: Option<String>,
    panel_sessions_file: Option<PathBuf>,
    panel_session_store_mode: PanelSessionStoreMode,
    panel_admin: PanelAdminConfig,
    panel_sessions_cache: Arc<Mutex<PanelSessionsCache>>,
    l1_ttl: Duration,
    l2_ttl: Duration,
    neg_ttl: Duration,
    slot_ttl_sec: u64,
    inflight_lease_ms: u64,
    write_behind_enabled: bool,
    /// Latest known record per `key_id` (updated on auth + local billing overlays).
    key_snapshots: Arc<DashMap<String, ApiKeyAuthRecord>>,
    /// Unflushed per-op local billing delta overlay per `key_id -> op_id` (for instant read-your-writes).
    pending_overlay: Arc<DashMap<String, BTreeMap<String, StagedOverlayOp>>>,
    /// Keys that have at least one local overlay op already handed off to Redis (`key_id -> Option<key_hash>`).
    handed_off_keys: Arc<DashMap<String, Option<String>>>,
    /// Per-op local dirty queue fallback when Redis is absent or transiently unavailable.
    local_dirty_queue: Arc<DashMap<String, BTreeMap<String, AccumulatedBillingDelta>>>,
    /// Keys whose Redis claim/reclaim needs recovery on the next pass (`key_id -> Option<lease_gen>`).
    pending_recover_keys: Arc<Mutex<HashMap<String, Option<String>>>>,
    /// In-process concurrency slots (`scope` -> `slot_token -> expires_at`).
    local_slots: Arc<DashMap<String, HashMap<String, Instant>>>,
    /// In-process fallback RPM buckets (`key:{id}:{bucket}` -> `(count, expires_at_ms)`).
    local_rpm: Arc<DashMap<String, (u32, u64)>>,
    /// Pending in-flight Redis dirty enqueue or DB billing flush operations so shutdown drain waits
    /// until ownership transfers or DB persistence completes.
    in_flight_flushes: Arc<AtomicUsize>,
    flush_notify: Arc<tokio::sync::Notify>,
    dirty_seq: Arc<AtomicU64>,
    overlay_retire_seq: Arc<AtomicU64>,
    auth_read_seq: Arc<AtomicU64>,
    l2_stale_until: Arc<DashMap<String, Instant>>,
    l2_all_stale_until: Arc<Mutex<Option<Instant>>>,
    billing_ops_table_ready: Arc<AtomicBool>,
    slot_seq: Arc<AtomicU64>,
    quota_consistency_lock: Arc<tokio::sync::RwLock<()>>,
    post_commit_cache_lock: Arc<tokio::sync::Mutex<()>>,
}

impl GatewayAuthStore {
    pub fn new(db: StoreDatabase, cache: Arc<GatewayCache>, config: AuthStoreConfig) -> Arc<Self> {
        let hash_secret = resolve_api_key_hash_secret(config.hash_secret.as_deref());
        let master_api_key = resolve_master_api_key(config.master_api_key.as_deref());
        let panel_session_store_mode = config
            .panel_session_store_mode
            .unwrap_or_else(resolve_panel_session_store_mode_from_env);
        let panel_admin = config
            .panel_admin
            .unwrap_or_else(resolve_panel_admin_from_env);
        let store = Arc::new(Self {
            instance_id: uuid::Uuid::new_v4().simple().to_string(),
            next_op_seq: Arc::new(AtomicU64::new(1)),
            db,
            cache: Arc::clone(&cache),
            hash_secret,
            master_api_key,
            panel_sessions_file: config.panel_sessions_file,
            panel_session_store_mode,
            panel_admin,
            panel_sessions_cache: Arc::new(Mutex::new(PanelSessionsCache::default())),
            l1_ttl: config.l1_ttl,
            l2_ttl: config.l2_ttl,
            neg_ttl: config.neg_ttl,
            slot_ttl_sec: config.slot_ttl_sec.max(10),
            inflight_lease_ms: config.inflight_lease_ms.max(100),
            write_behind_enabled: config.write_behind_enabled,
            key_snapshots: Arc::new(DashMap::new()),
            pending_overlay: Arc::new(DashMap::new()),
            handed_off_keys: Arc::new(DashMap::new()),
            local_dirty_queue: Arc::new(DashMap::new()),
            pending_recover_keys: Arc::new(Mutex::new(HashMap::new())),
            local_slots: Arc::new(DashMap::new()),
            local_rpm: Arc::new(DashMap::new()),
            in_flight_flushes: Arc::new(AtomicUsize::new(0)),
            flush_notify: Arc::new(tokio::sync::Notify::new()),
            dirty_seq: Arc::new(AtomicU64::new(0)),
            overlay_retire_seq: Arc::new(AtomicU64::new(0)),
            auth_read_seq: Arc::new(AtomicU64::new(0)),
            l2_stale_until: Arc::new(DashMap::new()),
            l2_all_stale_until: Arc::new(Mutex::new(None)),
            billing_ops_table_ready: Arc::new(AtomicBool::new(false)),
            slot_seq: Arc::new(AtomicU64::new(1)),
            quota_consistency_lock: Arc::new(tokio::sync::RwLock::new(())),
            post_commit_cache_lock: Arc::new(tokio::sync::Mutex::new(())),
        });

        // Wire cache invalidation listener so `apikey:` or `billing:` prefix invalidations
        // drop local snapshots immediately even without Redis.
        let snapshots = Arc::clone(&store.key_snapshots);
        let auth_read_seq = Arc::clone(&store.auth_read_seq);
        cache.register_listener(move |prefixes, _reason| {
            let hit = prefixes.iter().any(|p| {
                p == APIKEY_DOMAIN_PREFIX
                    || p == APIKEY_AUTH_PREFIX
                    || p.starts_with(APIKEY_DOMAIN_PREFIX)
                    || APIKEY_AUTH_PREFIX.starts_with(p.as_str())
                    || p.starts_with("billing:")
            });
            if hit {
                auth_read_seq.fetch_add(1, Ordering::AcqRel);
                snapshots.clear();
            }
        });

        // Propagate peer L2 bypasses and committed op retirements (foreign flushers).
        let weak_store = Arc::downgrade(&store);
        cache.register_remote_payload_listener(move |payload| {
            let Some(store) = weak_store.upgrade() else {
                return;
            };
            let mut changed = false;
            if payload.bypass_all_l2 {
                store.mark_all_l2_stale();
                changed = true;
            }
            for key in &payload.bypass_l2_keys {
                if let Some(hash) = key.strip_prefix(APIKEY_AUTH_PREFIX) {
                    store.mark_l2_stale(hash);
                    changed = true;
                }
            }
            let mut matching_ops: Vec<(String, AccumulatedBillingDelta)> = Vec::new();
            for (kid, op_id) in &payload.committed_billing_ops {
                if let Some(map) = store.pending_overlay.get(kid.as_str()) {
                    if let Some(op_entry) = map.get(op_id.as_str()) {
                        matching_ops.push((op_id.clone(), op_entry.delta.clone()));
                    }
                }
            }
            if !matching_ops.is_empty() {
                changed = true;
                if let Ok(_w) = store.quota_consistency_lock.try_write() {
                    store.retire_local_overlay_ops_locked(&matching_ops);
                } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let store_bg = Arc::clone(&store);
                    handle.spawn(async move {
                        store_bg.retire_local_overlay_ops(&matching_ops).await;
                    });
                }
            }
            if changed {
                store.auth_read_seq.fetch_add(1, Ordering::AcqRel);
                store.key_snapshots.clear();
            }
        });

        store
    }

    fn clone_handle(&self) -> Self {
        Self {
            instance_id: self.instance_id.clone(),
            next_op_seq: Arc::clone(&self.next_op_seq),
            db: self.db.clone(),
            cache: Arc::clone(&self.cache),
            hash_secret: self.hash_secret.clone(),
            master_api_key: self.master_api_key.clone(),
            panel_sessions_file: self.panel_sessions_file.clone(),
            panel_session_store_mode: self.panel_session_store_mode,
            panel_admin: self.panel_admin.clone(),
            panel_sessions_cache: Arc::clone(&self.panel_sessions_cache),
            l1_ttl: self.l1_ttl,
            l2_ttl: self.l2_ttl,
            neg_ttl: self.neg_ttl,
            slot_ttl_sec: self.slot_ttl_sec,
            inflight_lease_ms: self.inflight_lease_ms,
            write_behind_enabled: self.write_behind_enabled,
            key_snapshots: Arc::clone(&self.key_snapshots),
            pending_overlay: Arc::clone(&self.pending_overlay),
            handed_off_keys: Arc::clone(&self.handed_off_keys),
            local_dirty_queue: Arc::clone(&self.local_dirty_queue),
            pending_recover_keys: Arc::clone(&self.pending_recover_keys),
            local_slots: Arc::clone(&self.local_slots),
            local_rpm: Arc::clone(&self.local_rpm),
            in_flight_flushes: Arc::clone(&self.in_flight_flushes),
            flush_notify: Arc::clone(&self.flush_notify),
            dirty_seq: Arc::clone(&self.dirty_seq),
            overlay_retire_seq: Arc::clone(&self.overlay_retire_seq),
            auth_read_seq: Arc::clone(&self.auth_read_seq),
            l2_stale_until: Arc::clone(&self.l2_stale_until),
            l2_all_stale_until: Arc::clone(&self.l2_all_stale_until),
            billing_ops_table_ready: Arc::clone(&self.billing_ops_table_ready),
            slot_seq: Arc::clone(&self.slot_seq),
            quota_consistency_lock: Arc::clone(&self.quota_consistency_lock),
            post_commit_cache_lock: Arc::clone(&self.post_commit_cache_lock),
        }
    }

    fn next_billing_op_id(&self) -> String {
        let seq = self.next_op_seq.fetch_add(1, Ordering::Relaxed);
        format!("{}:{}:{}", self.instance_id, current_time_ms(), seq)
    }

    fn mark_l2_stale(&self, key_hash: &str) {
        if !key_hash.is_empty() && self.cache.is_redis_configured() {
            self.l2_stale_until
                .insert(key_hash.to_string(), Instant::now() + self.l2_ttl);
        }
    }

    fn mark_all_l2_stale(&self) {
        if self.cache.is_redis_configured() {
            *self.l2_all_stale_until.lock() = Some(Instant::now() + self.l2_ttl);
        }
    }

    fn is_l2_bypassed(&self, key_hash: &str) -> bool {
        let now = Instant::now();
        {
            let mut global = self.l2_all_stale_until.lock();
            if let Some(exp) = *global {
                if exp > now {
                    return true;
                }
                *global = None;
            }
        }
        if let Some(exp) = self.l2_stale_until.get(key_hash) {
            if *exp > now {
                return true;
            }
            drop(exp);
            self.l2_stale_until.remove(key_hash);
        }
        false
    }

    pub fn hash_api_key(&self, raw_key: &str) -> String {
        hmac_sha256_hex(self.hash_secret.as_bytes(), raw_key.as_bytes())
    }

    fn verify_master_api_key(&self, raw_key: &str) -> Option<ApiKeyAuthRecord> {
        let expected = self.master_api_key.as_deref()?;
        if expected.is_empty() || !constant_time_eq(expected, raw_key) {
            return None;
        }
        Some(ApiKeyAuthRecord {
            id: CompactString::const_new(MASTER_API_KEY_ID),
            key_hash: CompactString::from(sha256_hex(raw_key.as_bytes())),
            owner_id: None,
            role: CompactString::const_new("master"),
            status: CompactString::const_new("active"),
            rate_multiplier: 1.0,
            ..ApiKeyAuthRecord::default()
        })
    }

    fn lookup_legacy_panel_session_file(
        &self,
        token_hash: &str,
        now_ms: u64,
    ) -> Option<PanelSessionEntry> {
        let path = self.panel_sessions_file.as_ref()?;
        let mut cache = self.panel_sessions_cache.lock();
        match std::fs::metadata(path) {
            Ok(meta) => {
                let sig = FileStatSig::from_metadata(&meta);
                if cache.sig != Some(sig) {
                    if let Ok(content) = std::fs::read_to_string(path) {
                        if let Ok(raw_map) = serde_json::from_str::<
                            serde_json::Map<String, serde_json::Value>,
                        >(&content)
                        {
                            let mut next = HashMap::with_capacity(raw_map.len());
                            for (stored_key, val) in raw_map {
                                if let Ok(entry) = serde_json::from_value::<PanelSessionEntry>(val)
                                {
                                    if !entry.user.trim().is_empty() && entry.is_active_at(now_ms) {
                                        let key = if stored_key.starts_with(PANEL_TOKEN_PREFIX) {
                                            sha256_hex(stored_key.as_bytes())
                                        } else {
                                            stored_key
                                        };
                                        next.insert(key, entry);
                                    }
                                }
                            }
                            cache.entries = next;
                            cache.sig = Some(sig);
                        }
                    }
                }
            }
            Err(_) => {
                cache.entries.clear();
                cache.sig = None;
                return None;
            }
        }
        let entry = cache.entries.get(token_hash)?.clone();
        if !entry.is_active_at(now_ms) {
            cache.entries.remove(token_hash);
            return None;
        }
        Some(entry)
    }

    async fn read_panel_session_from_redis(
        &self,
        token_hash: &str,
        now_ms: u64,
    ) -> PanelSessionLookup {
        // Strictly routed to `redis-state` (aliases primary only in single-Redis mode).
        let Some(mut conn) = self.cache.state_redis_connection() else {
            return PanelSessionLookup::Miss;
        };
        let key = self
            .cache
            .redis_key(&format!("{PANEL_SESSION_REDIS_KEY_PREFIX}{token_hash}"));
        let raw: Option<Option<String>> = self
            .cache
            .state_redis_op(async { redis::cmd("GET").arg(&key).query_async(&mut conn).await })
            .await;
        let Some(Some(payload)) = raw else {
            return PanelSessionLookup::Miss;
        };
        match serde_json::from_str::<PanelSessionEntry>(&payload) {
            Ok(entry) if !entry.user.trim().is_empty() && entry.exp.is_finite() => {
                if entry.is_active_at(now_ms) {
                    PanelSessionLookup::Hit(entry)
                } else {
                    PanelSessionLookup::Expired
                }
            }
            Ok(_) => {
                tracing::warn!("ignoring malformed panel session entry in redis-state");
                PanelSessionLookup::Miss
            }
            Err(err) => {
                tracing::warn!(error = %err, "failed to decode panel session JSON from redis-state");
                PanelSessionLookup::Miss
            }
        }
    }

    async fn read_panel_session_from_pg(
        &self,
        token_hash: &str,
        now_ms: u64,
    ) -> PanelSessionLookup {
        let client = match self.db.pool().get().await {
            Ok(c) => c,
            Err(err) => {
                tracing::warn!(error = %err, "panel session PG fallback pool error");
                return PanelSessionLookup::Miss;
            }
        };
        let row = match client
            .query_opt(
                "SELECT username, role, user_id, buyer_json, \
                        ROUND(EXTRACT(EPOCH FROM expires_at) * 1000)::BIGINT AS exp_ms, \
                        (expires_at > NOW()) AS active \
                 FROM panel_sessions \
                 WHERE token_hash = $1",
                &[&token_hash],
            )
            .await
        {
            Ok(r) => r,
            Err(err) => {
                if err.code().map(|c| c.code()) != Some("42P01") {
                    tracing::warn!(error = %err, "panel session PG fallback query failed");
                }
                return PanelSessionLookup::Miss;
            }
        };
        let Some(row) = row else {
            return PanelSessionLookup::Miss;
        };
        let exp_ms: i64 = row.get(4);
        let active: bool = row.get(5);
        if !active || exp_ms <= 0 || (exp_ms as u64) <= now_ms {
            return PanelSessionLookup::Expired;
        }
        let user: String = row.get(0);
        if user.trim().is_empty() {
            return PanelSessionLookup::Miss;
        }
        let role: Option<String> = row.get(1);
        let user_id: Option<String> = row.get(2);
        let buyer_json: Option<String> = row.get(3);
        let buyer = buyer_json.as_deref().and_then(|raw| {
            if raw.is_empty() {
                None
            } else {
                serde_json::from_str::<serde_json::Value>(raw).ok()
            }
        });
        PanelSessionLookup::Hit(PanelSessionEntry {
            user,
            role,
            user_id: user_id.map(serde_json::Value::String),
            buyer,
            exp: exp_ms as f64,
        })
    }

    async fn load_panel_user_from_pg(
        &self,
        username: &str,
    ) -> Result<Option<PanelUserRow>, StoreError> {
        let client = self
            .db
            .pool()
            .get()
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        let row = client
            .query_opt(
                "SELECT id, role, status \
                 FROM users \
                 WHERE LOWER(username) = LOWER($1) AND deleted_at IS NULL \
                 LIMIT 1",
                &[&username],
            )
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        Ok(row.map(|r| PanelUserRow {
            id: r.get(0),
            role: r.get(1),
            status: r.get(2),
        }))
    }

    async fn verify_panel_session(&self, raw_token: &str, now_ms: u64) -> Option<ApiKeyAuthRecord> {
        if !raw_token.starts_with(PANEL_TOKEN_PREFIX) {
            return None;
        }
        let token_hash = sha256_hex(raw_token.as_bytes());
        let entry = match self.panel_session_store_mode {
            PanelSessionStoreMode::File => {
                self.lookup_legacy_panel_session_file(&token_hash, now_ms)?
            }
            PanelSessionStoreMode::Redis => {
                match self
                    .read_panel_session_from_redis(&token_hash, now_ms)
                    .await
                {
                    PanelSessionLookup::Hit(e) => e,
                    PanelSessionLookup::Expired => return None,
                    PanelSessionLookup::Miss => {
                        match self.read_panel_session_from_pg(&token_hash, now_ms).await {
                            PanelSessionLookup::Hit(e) => e,
                            PanelSessionLookup::Expired => return None,
                            PanelSessionLookup::Miss => {
                                self.lookup_legacy_panel_session_file(&token_hash, now_ms)?
                            }
                        }
                    }
                }
            }
        };
        let user_trimmed = entry.user.trim();
        if user_trimmed.is_empty() {
            return None;
        }
        // Fail-closed active user verification (F01 parity with `server.mjs` `requireAuthAsync`).
        let user_row = match self.load_panel_user_from_pg(user_trimmed).await {
            Ok(row) => row,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    user = user_trimmed,
                    "panel session active-user check failed; rejecting fail-closed"
                );
                return None;
            }
        };
        let subject =
            resolve_active_panel_session_subject(&entry, user_row.as_ref(), &self.panel_admin)?;
        let role = if subject.role.eq_ignore_ascii_case("admin")
            || subject.role.eq_ignore_ascii_case("super")
        {
            CompactString::const_new("master")
        } else {
            CompactString::const_new("panel_user")
        };
        Some(ApiKeyAuthRecord {
            id: CompactString::from(format!("{PANEL_SESSION_KEY_PREFIX}{}__", subject.user)),
            key_hash: CompactString::from(token_hash),
            owner_id: Some(CompactString::from(subject.user)),
            role,
            status: CompactString::const_new("active"),
            rate_multiplier: 1.0,
            ..ApiKeyAuthRecord::default()
        })
    }

    pub fn pending_local_dirty_count(&self) -> usize {
        self.local_dirty_queue.len()
    }

    /// Number of API keys with pending unflushed billing deltas in this process.
    pub fn pending_billing_count(&self) -> usize {
        self.local_dirty_queue.len().max(self.pending_overlay.len())
    }

    pub fn active_local_concurrency(&self, key_id: &str) -> usize {
        self.count_local_scope_slots(&format!("key:{key_id}"))
            .max(self.count_local_scope_slots(key_id))
    }

    fn count_local_scope_slots(&self, scope: &str) -> usize {
        let now = Instant::now();
        if let Some(mut entry) = self.local_slots.get_mut(scope) {
            entry.retain(|_, exp| *exp > now);
            entry.len()
        } else {
            0
        }
    }

    async fn count_scope_slots(&self, scope: &str) -> usize {
        if let Some(mut conn) = self.cache.state_redis_connection() {
            let slot_key = self
                .cache
                .redis_key(&format!("{}{}", CONC_SLOT_PREFIX, scope));
            let res: Option<i64> = self
                .cache
                .state_redis_op(async {
                    let now_pair: (i64, i64) = redis::cmd("TIME").query_async(&mut conn).await?;
                    let cutoff = now_pair.0.saturating_sub(self.slot_ttl_sec as i64);
                    let _: i64 = redis::cmd("ZREMRANGEBYSCORE")
                        .arg(&slot_key)
                        .arg("-inf")
                        .arg(cutoff)
                        .query_async(&mut conn)
                        .await?;
                    redis::cmd("ZCARD")
                        .arg(&slot_key)
                        .query_async(&mut conn)
                        .await
                })
                .await;
            if let Some(c) = res {
                return c.max(0) as usize;
            }
        }
        self.count_local_scope_slots(scope)
    }

    async fn acquire_scope_slot(
        &self,
        scope: &str,
        token: &str,
        max: u32,
    ) -> Result<Box<dyn FnOnce() + Send>, ()> {
        if let Some(mut conn) = self.cache.state_redis_connection() {
            let slot_key = self
                .cache
                .redis_key(&format!("{}{}", CONC_SLOT_PREFIX, scope));
            let active_key = self.cache.redis_key(CONC_ACTIVE_INDEX_KEY);
            let script = acquire_slot_script();
            let mut pending_guard = PendingRedisSlotGuard {
                armed: true,
                cache: Arc::clone(&self.cache),
                conn: conn.clone(),
                slot_key: slot_key.clone(),
                active_key: active_key.clone(),
                token: token.to_string(),
                scope: scope.to_string(),
                rt: tokio::runtime::Handle::try_current().ok(),
            };
            let res: Option<i32> = self
                .cache
                .state_redis_op(async {
                    script
                        .key(&slot_key)
                        .key(&active_key)
                        .arg(self.slot_ttl_sec.to_string())
                        .arg(max.to_string())
                        .arg(token)
                        .arg(scope)
                        .invoke_async(&mut conn)
                        .await
                })
                .await;
            match res {
                Some(1) => {
                    pending_guard.disarm();
                    let release_cache = Arc::clone(&self.cache);
                    let release_conn = conn.clone();
                    let release_token = token.to_string();
                    let release_scope = scope.to_string();
                    let release_slot_key = slot_key.clone();
                    let release_active_key = active_key.clone();
                    let handle = tokio::runtime::Handle::try_current().ok();
                    let on_drop: Box<dyn FnOnce() + Send> = Box::new(move || {
                        if let Some(rt) = handle {
                            rt.spawn(async move {
                                let mut c = release_conn;
                                let script = release_slot_script();
                                let _: Option<i32> = release_cache
                                    .state_redis_op(async {
                                        script
                                            .key(&release_slot_key)
                                            .key(&release_active_key)
                                            .arg(&release_token)
                                            .arg(&release_scope)
                                            .invoke_async(&mut c)
                                            .await
                                    })
                                    .await;
                            });
                        }
                    });
                    return Ok(on_drop);
                }
                Some(_) => {
                    pending_guard.disarm();
                    return Err(());
                }
                None => {
                    // `pending_guard` stays armed on drop in case Redis committed before timeout/circuit trip.
                    // Fail-open to local concurrency tracker if Redis timed out / tripped circuit.
                }
            }
        }

        let now = Instant::now();
        let expires = now + Duration::from_secs(self.slot_ttl_sec);
        let mut entry = self.local_slots.entry(scope.to_string()).or_default();
        entry.retain(|_, exp| *exp > now);
        if entry.len() >= max as usize {
            return Err(());
        }
        entry.insert(token.to_string(), expires);
        drop(entry);

        let slots = Arc::clone(&self.local_slots);
        let drop_scope = scope.to_string();
        let drop_token = token.to_string();
        let on_drop: Box<dyn FnOnce() + Send> = Box::new(move || {
            let mut remove_scope = false;
            if let Some(mut map) = slots.get_mut(&drop_scope) {
                map.remove(&drop_token);
                if map.is_empty() {
                    remove_scope = true;
                }
            }
            if remove_scope {
                slots.remove_if(&drop_scope, |_, m| m.is_empty());
            }
        });
        Ok(on_drop)
    }

    #[allow(clippy::type_complexity)]
    async fn acquire_key_and_user_concurrency_inner(
        &self,
        key_id: &str,
        key_max: u32,
        user_id: Option<&str>,
        user_max: u32,
        #[cfg(test)] pause_before_user: Option<(&tokio::sync::Notify, &tokio::sync::Notify)>,
    ) -> Result<ConcurrencyPermit, StoreError> {
        let seq = self.slot_seq.fetch_add(1, Ordering::Relaxed);
        let token = format!("{}:{}:{seq}", std::process::id(), current_time_ms());

        let key_guard = if key_max > 0 {
            let scope = format!("key:{key_id}");
            match self.acquire_scope_slot(&scope, &token, key_max).await {
                Ok(cb) => Some(ScopeSlotGuard::new(cb)),
                Err(()) => {
                    return Err(StoreError::ConcurrencyLimitExceeded {
                        key_id: key_id.to_string(),
                        max: key_max,
                    });
                }
            }
        } else {
            None
        };

        #[cfg(test)]
        if let Some((entered, gate)) = pause_before_user {
            entered.notify_waiters();
            gate.notified().await;
        }

        let user_guard = if user_max > 0 {
            if let Some(uid) = user_id.map(str::trim).filter(|s| !s.is_empty()) {
                let scope = format!("user:{uid}");
                match self.acquire_scope_slot(&scope, &token, user_max).await {
                    Ok(cb) => Some(ScopeSlotGuard::new(cb)),
                    Err(()) => {
                        drop(key_guard);
                        return Err(StoreError::UserConcurrencyLimitExceeded {
                            user_id: uid.to_string(),
                            max: user_max,
                        });
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        let on_drop: Option<Box<dyn FnOnce() + Send>> = match (
            key_guard.and_then(ScopeSlotGuard::take),
            user_guard.and_then(ScopeSlotGuard::take),
        ) {
            (None, None) => None,
            (Some(k), None) => Some(k),
            (None, Some(u)) => Some(u),
            (Some(k), Some(u)) => Some(Box::new(move || {
                k();
                u();
            })),
        };
        Ok(ConcurrencyPermit::new(key_id, token, on_drop))
    }

    fn prune_local_rpm(&self, now_ms: u64) {
        if self.local_rpm.len() < MAX_LOCAL_RPM_ENTRIES {
            return;
        }
        self.local_rpm.retain(|_, (_, exp)| *exp > now_ms);
    }

    async fn rollback_redis_rpm_bucket(&self, key_id: &str, bucket: u64) -> bool {
        let Some(mut conn) = self.cache.state_redis_connection() else {
            return false;
        };
        let rkey = self
            .cache
            .redis_key(&format!("{RPM_KEY_PREFIX}key:{key_id}:{bucket}"));
        let rolled: Option<i64> = self
            .cache
            .state_redis_op(async {
                redis::Script::new(
                    "local v = tonumber(redis.call('GET', KEYS[1]) or '0') or 0; \
                     if v > 0 then return redis.call('DECR', KEYS[1]) end; \
                     return 0",
                )
                .key(&rkey)
                .invoke_async(&mut conn)
                .await
            })
            .await;
        rolled.is_some()
    }

    fn rollback_local_rpm_bucket(&self, key_id: &str, bucket: u64) {
        let local_key = format!("key:{key_id}:{bucket}");
        if let Some(mut entry) = self.local_rpm.get_mut(&local_key) {
            entry.0 = entry.0.saturating_sub(1);
        }
    }

    async fn redis_now_sec(&self) -> Option<u64> {
        let mut conn = self.cache.state_redis_connection()?;
        let sec: Option<i64> = self
            .cache
            .state_redis_op(async {
                let pair: (i64, i64) = redis::cmd("TIME").query_async(&mut conn).await?;
                Ok(pair.0)
            })
            .await;
        sec.filter(|&s| s > 0).map(|s| s as u64)
    }

    /// Spawn a background tokio task that periodically flushes dirty billing deltas.
    pub fn spawn_billing_flusher(
        self: &Arc<Self>,
        interval: Duration,
        batch_size: usize,
    ) -> tokio::task::JoinHandle<()> {
        let (_tx, rx) = tokio::sync::watch::channel(false);
        self.spawn_billing_flusher_with_shutdown(interval, batch_size, rx)
    }

    /// Spawn a background billing flusher task that exits cleanly when `shutdown` becomes `true`.
    pub fn spawn_billing_flusher_with_shutdown(
        self: &Arc<Self>,
        interval: Duration,
        batch_size: usize,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        let store = Arc::clone(self);
        let tick = interval.max(Duration::from_millis(50));
        let batch = batch_size.max(1);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + tick, tick);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        if *shutdown.borrow() {
                            break;
                        }
                        if let Err(err) = store.flush_pending_billing(batch).await {
                            tracing::warn!(error = %err, "billing write-behind flush tick failed");
                        }
                    }
                    res = shutdown.changed() => {
                        if res.is_err() || *shutdown.borrow() {
                            break;
                        }
                    }
                }
            }
        })
    }

    fn apply_accumulated_delta_to_record(
        mut rec: ApiKeyAuthRecord,
        acc: &AccumulatedBillingDelta,
        now_ms: u64,
    ) -> ApiKeyAuthRecord {
        let now_iso_str = acc
            .last_used_at
            .clone()
            .unwrap_or_else(|| ms_to_iso(now_ms));
        rec.quota_used += acc.cost_usd;
        rec.quota_requests_used = rec.effective_quota_requests_used() + acc.quota_requests_used;
        rec.window_5h = roll_spend_window(
            &rec.window_5h,
            WINDOW_5H_MS,
            acc.cost_usd,
            now_ms,
            &now_iso_str,
        );
        rec.window_1d = roll_spend_window(
            &rec.window_1d,
            WINDOW_1D_MS,
            acc.cost_usd,
            now_ms,
            &now_iso_str,
        );
        rec.window_7d = roll_spend_window(
            &rec.window_7d,
            WINDOW_7D_MS,
            acc.cost_usd,
            now_ms,
            &now_iso_str,
        );
        if rec.status == "active" {
            let usd_hit = rec
                .quota_limit
                .is_some_and(|limit| limit > 0.0 && rec.quota_used >= limit);
            let req_limit = rec.effective_quota_requests();
            let req_hit = req_limit > 0 && rec.quota_requests_used >= req_limit;
            if usd_hit || req_hit {
                rec.status = CompactString::const_new("quota_exhausted");
            }
        }
        rec
    }

    fn apply_overlay_to_record(&self, rec: ApiKeyAuthRecord, now_ms: u64) -> ApiKeyAuthRecord {
        self.apply_overlay_excluding(rec, &std::collections::HashSet::new(), now_ms)
    }

    fn apply_overlay_excluding(
        &self,
        rec: ApiKeyAuthRecord,
        excluded_ops: &std::collections::HashSet<&str>,
        now_ms: u64,
    ) -> ApiKeyAuthRecord {
        let Some(overlay_map) = self.pending_overlay.get(rec.id.as_str()) else {
            return rec;
        };
        if overlay_map.is_empty() {
            return rec;
        }
        let mut combined: Option<AccumulatedBillingDelta> = None;
        for (op_id, entry) in overlay_map.iter() {
            if excluded_ops.contains(op_id.as_str()) {
                continue;
            }
            match combined.as_mut() {
                Some(c) => c.merge_from(&entry.delta),
                None => combined = Some(entry.delta.clone()),
            }
        }
        match combined {
            Some(acc) => Self::apply_accumulated_delta_to_record(rec, &acc, now_ms),
            None => rec,
        }
    }

    fn has_handed_off_ops_for_hash(&self, hash: &str) -> bool {
        self.handed_off_keys
            .iter()
            .any(|e| e.value().as_deref().is_none_or(|h| h == hash))
    }

    async fn authenticate_with_mvcc_reconcile(
        &self,
        hash: &str,
        cache_key: &str,
        now_ms: u64,
    ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
        let (effective, to_retire) = {
            let _r = self.quota_consistency_lock.read().await;
            let Some((rec, applied_op_ids)) = self.load_key_by_hash_with_applied_ops(hash).await?
            else {
                self.cache.set_neg_cached(hash.to_string(), self.neg_ttl);
                return Ok(None);
            };
            self.cache.delete_neg_cached(hash);
            let applied_set: std::collections::HashSet<&str> =
                applied_op_ids.iter().map(String::as_str).collect();
            let to_retire: Vec<(String, AccumulatedBillingDelta)> = self
                .pending_overlay
                .get(rec.id.as_str())
                .map(|map| {
                    applied_op_ids
                        .iter()
                        .filter_map(|op_id| {
                            map.get(op_id)
                                .map(|entry| (op_id.clone(), entry.delta.clone()))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let remaining_handed_off =
                self.pending_overlay
                    .get(rec.id.as_str())
                    .is_some_and(|map| {
                        map.iter().any(|(op_id, entry)| {
                            entry.handed_off && !applied_set.contains(op_id.as_str())
                        })
                    });
            if remaining_handed_off && !rec.key_hash.is_empty() {
                self.handed_off_keys
                    .entry(rec.id.to_string())
                    .and_modify(|v| {
                        if v.is_none() {
                            *v = Some(rec.key_hash.to_string());
                        }
                    });
            }
            let effective = self.apply_overlay_excluding(rec, &applied_set, now_ms);
            self.key_snapshots
                .insert(effective.id.to_string(), effective.clone());
            (effective, to_retire)
        };
        if !to_retire.is_empty() {
            self.cache.delete_l1(cache_key);
            self.retire_local_overlay_ops(&to_retire).await;
        }
        Ok(Some(effective))
    }

    async fn load_key_by_hash_with_applied_ops(
        &self,
        key_hash: &str,
    ) -> Result<Option<(ApiKeyAuthRecord, Vec<String>)>, StoreError> {
        match &self.db {
            StoreDatabase::Postgres(pool) => {
                let mut client = pool
                    .get()
                    .await
                    .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
                ensure_billing_ops_table_pg(&client, &self.billing_ops_table_ready).await?;
                let tx = client
                    .build_transaction()
                    .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
                    .read_only(true)
                    .start()
                    .await
                    .map_err(|e| StoreError::Database(e.to_string()))?;
                let Some(rec) = load_api_key_pg_with_client(&tx, key_hash, false).await? else {
                    let _ = tx.commit().await;
                    return Ok(None);
                };
                let pending_op_ids: Vec<String> = self
                    .pending_overlay
                    .get(rec.id.as_str())
                    .map(|map| map.keys().cloned().collect())
                    .unwrap_or_default();
                let applied_op_ids: Vec<String> = if pending_op_ids.is_empty() {
                    Vec::new()
                } else {
                    tx.query(
                        "SELECT op_id FROM billing_applied_ops WHERE op_id = ANY($1::text[])",
                        &[&pending_op_ids],
                    )
                    .await
                    .map_err(|e| StoreError::Database(e.to_string()))?
                    .into_iter()
                    .map(|r| r.get::<_, String>(0))
                    .collect()
                };
                tx.commit()
                    .await
                    .map_err(|e| StoreError::Database(e.to_string()))?;
                Ok(Some((rec, applied_op_ids)))
            }
        }
    }

    async fn load_key_by_hash_from_db(
        &self,
        key_hash: &str,
    ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
        match &self.db {
            StoreDatabase::Postgres(pool) => load_api_key_pg(pool, key_hash, false).await,
        }
    }

    async fn load_key_by_id_from_db(
        &self,
        key_id: &str,
    ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
        match &self.db {
            StoreDatabase::Postgres(pool) => load_api_key_pg(pool, key_id, true).await,
        }
    }

    #[cfg(test)]
    async fn accumulate_dirty_usage_with_op(&self, op_id: &str, entry: &AccumulatedBillingDelta) {
        if entry.is_empty() {
            return;
        }
        if let Some(mut conn) = self.cache.state_redis_connection() {
            let hash_key = self
                .cache
                .redis_key(&format!("{}{}", BILLING_DELTA_HASH_PREFIX, entry.key_id));
            let dirty_key = self.cache.redis_key(BILLING_DIRTY_SET_KEY);
            let inflight_key = self
                .cache
                .redis_key(&format!("{}{}", BILLING_INFLIGHT_PREFIX, entry.key_id));
            let script = accumulate_key_usage_script();
            let op_payload = if op_id.is_empty() {
                String::new()
            } else {
                encode_redis_op_payload(entry)
            };
            let res: Option<i32> = self
                .cache
                .state_redis_op(async {
                    script
                        .key(&hash_key)
                        .key(&dirty_key)
                        .key(&inflight_key)
                        .arg(entry.requests.to_string())
                        .arg(entry.quota_requests_used.to_string())
                        .arg(entry.tokens_in.to_string())
                        .arg(entry.tokens_out.to_string())
                        .arg(entry.cache_read_tokens.to_string())
                        .arg(entry.cache_creation_tokens.to_string())
                        .arg(entry.cost_usd.to_string())
                        .arg(entry.last_used_at.as_deref().unwrap_or(""))
                        .arg(&entry.key_id)
                        .arg(op_id)
                        .arg(&op_payload)
                        .invoke_async(&mut conn)
                        .await
                })
                .await;
            if res.is_some() {
                self.dirty_seq.fetch_add(1, Ordering::AcqRel);
                return;
            }
        }
        self.accumulate_local_dirty_with_op(op_id, entry);
    }

    fn accumulate_local_dirty_with_op(&self, op_id: &str, entry: &AccumulatedBillingDelta) {
        if entry.is_empty() {
            return;
        }
        let oid = if op_id.is_empty() {
            self.next_billing_op_id()
        } else {
            op_id.to_string()
        };
        self.local_dirty_queue
            .entry(entry.key_id.clone())
            .or_default()
            .insert(oid, entry.clone());
        self.dirty_seq.fetch_add(1, Ordering::AcqRel);
    }

    fn restore_local_dirty_ops(&self, ops: &[(String, AccumulatedBillingDelta)]) {
        restore_local_dirty_ops_to_map(&self.local_dirty_queue, &self.dirty_seq, ops);
    }

    async fn reclaim_redis_inflight_items(
        &self,
        items: &[(String, Option<String>)],
        now_ms: u64,
    ) -> usize {
        if items.is_empty() {
            return 0;
        }
        let Some(mut conn) = self.cache.state_redis_connection() else {
            return 0;
        };
        let dirty_key = self.cache.redis_key(BILLING_DIRTY_SET_KEY);
        let zset_key = self.cache.redis_key(BILLING_INFLIGHT_ZSET_KEY);
        let script = reclaim_key_usage_script();
        let mut reclaimed = 0usize;
        for (key_id, expected_gen) in items {
            if self.cache.is_state_redis_circuit_open() {
                break;
            }
            let delta_key = self
                .cache
                .redis_key(&format!("{}{}", BILLING_DELTA_HASH_PREFIX, key_id));
            let inflight_key = self
                .cache
                .redis_key(&format!("{}{}", BILLING_INFLIGHT_PREFIX, key_id));
            let expected_arg = expected_gen.as_deref().unwrap_or("");
            let now_arg = if expected_gen.is_some() {
                "0".to_string()
            } else {
                now_ms.to_string()
            };
            let res: Option<i32> = self
                .cache
                .state_redis_op(async {
                    script
                        .key(&delta_key)
                        .key(&inflight_key)
                        .key(&dirty_key)
                        .key(&zset_key)
                        .arg(key_id)
                        .arg(expected_arg)
                        .arg(&now_arg)
                        .invoke_async(&mut conn)
                        .await
                })
                .await;
            if let Some(v) = res {
                let mut guard = self.pending_recover_keys.lock();
                let should_clear = match (guard.get(key_id), expected_gen.as_ref()) {
                    (Some(Some(stored)), Some(used)) => stored == used,
                    (Some(_), None) => true,
                    (Some(None), Some(_)) => true,
                    (None, _) => false,
                };
                if should_clear {
                    guard.remove(key_id);
                }
                if v > 0 {
                    reclaimed += 1;
                }
            }
        }
        reclaimed
    }

    /// Claim up to `batch_size` dirty billing deltas using F05 lease-generation Redis Lua
    /// (`RECLAIM` expired 30s ZSET leases -> `SRANDMEMBER` -> `CLAIM` with `_lease_gen`) plus local fallback.
    /// Does NOT delete Redis `inflight` keys until the caller explicitly invokes
    /// [`ack_claimed_billing_entries`] after PG18 persistence succeeds (or [`reclaim_claimed_billing_entries`] on failure).
    pub async fn claim_dirty_billing_entries(&self, batch_size: usize) -> ClaimedBillingBatch {
        let (batch, _, _) = self.claim_dirty_billing_ops_internal(batch_size).await;
        batch
    }

    async fn claim_dirty_billing_ops_internal(
        &self,
        batch_size: usize,
    ) -> (
        ClaimedBillingBatch,
        Vec<(String, AccumulatedBillingDelta)>,
        Vec<(String, AccumulatedBillingDelta)>,
    ) {
        let limit = batch_size.clamp(1, 5_000);
        let mut merged: BTreeMap<String, AccumulatedBillingDelta> = BTreeMap::new();
        let mut redis_claims: Vec<(String, String)> = Vec::new();
        let mut local_entries: Vec<AccumulatedBillingDelta> = Vec::new();
        let mut redis_ops: Vec<(String, AccumulatedBillingDelta)> = Vec::new();
        let mut local_ops: Vec<(String, AccumulatedBillingDelta)> = Vec::new();
        let mut reclaimed_count = 0usize;

        if let Some(mut conn) = self.cache.state_redis_connection() {
            let dirty_key = self.cache.redis_key(BILLING_DIRTY_SET_KEY);
            let zset_key = self.cache.redis_key(BILLING_INFLIGHT_ZSET_KEY);
            let now_ms = current_time_ms();

            // Step A: Reclaim pending recovery keys (with lease_gen) + lease-expired inflight keys.
            let mut to_reclaim: BTreeMap<String, Option<String>> = {
                let guard = self.pending_recover_keys.lock();
                guard.iter().map(|(k, g)| (k.clone(), g.clone())).collect()
            };
            let expired: Option<Vec<String>> = self
                .cache
                .state_redis_op(async {
                    redis::cmd("ZRANGEBYSCORE")
                        .arg(&zset_key)
                        .arg("-inf")
                        .arg(now_ms as f64)
                        .arg("LIMIT")
                        .arg(0)
                        .arg(limit as isize)
                        .query_async(&mut conn)
                        .await
                })
                .await;
            if let Some(list) = expired {
                for id in list {
                    if !id.is_empty() {
                        to_reclaim.entry(id).or_insert(None);
                    }
                }
            }
            if !to_reclaim.is_empty() && !self.cache.is_state_redis_circuit_open() {
                let items: Vec<(String, Option<String>)> = to_reclaim.into_iter().collect();
                reclaimed_count += self.reclaim_redis_inflight_items(&items, now_ms).await;
            }

            // Step B: Peek candidate dirty keyIds via SRANDMEMBER and move them to inflight under a unique `_lease_gen`.
            if !self.cache.is_state_redis_circuit_open() {
                let picked: Option<Vec<String>> = self
                    .cache
                    .state_redis_op(async {
                        redis::cmd("SRANDMEMBER")
                            .arg(&dirty_key)
                            .arg(limit as isize)
                            .query_async(&mut conn)
                            .await
                    })
                    .await;
                if let Some(key_ids) = picked {
                    if !key_ids.is_empty() {
                        let lease_until = now_ms + self.inflight_lease_ms;
                        let claim_script = claim_key_usage_script();
                        let mut seen = std::collections::HashSet::with_capacity(key_ids.len());
                        let mut failed_items: Vec<(String, Option<String>)> = Vec::new();
                        let mut empty_claims: Vec<(String, String)> = Vec::new();

                        for key_id in key_ids {
                            if !seen.insert(key_id.clone()) {
                                continue;
                            }
                            if self.cache.is_state_redis_circuit_open() {
                                break;
                            }
                            let lease_gen = uuid::Uuid::new_v4().simple().to_string();
                            let delta_key = self
                                .cache
                                .redis_key(&format!("{}{}", BILLING_DELTA_HASH_PREFIX, key_id));
                            let inflight_key = self
                                .cache
                                .redis_key(&format!("{}{}", BILLING_INFLIGHT_PREFIX, key_id));
                            let res: Option<Vec<String>> = self
                                .cache
                                .state_redis_op(async {
                                    claim_script
                                        .key(&delta_key)
                                        .key(&inflight_key)
                                        .key(&dirty_key)
                                        .key(&zset_key)
                                        .arg(&key_id)
                                        .arg(now_ms.to_string())
                                        .arg(lease_until.to_string())
                                        .arg(&lease_gen)
                                        .invoke_async(&mut conn)
                                        .await
                                })
                                .await;
                            match res {
                                Some(raw) => {
                                    if raw.is_empty() {
                                        continue;
                                    }
                                    if let Some((total, ops)) =
                                        parse_redis_hash_ops(&key_id, &lease_gen, &raw)
                                    {
                                        if !total.is_empty() {
                                            merged.insert(key_id.clone(), total);
                                            redis_claims.push((key_id, lease_gen));
                                            redis_ops.extend(ops);
                                        } else {
                                            empty_claims.push((key_id, lease_gen));
                                        }
                                    } else {
                                        empty_claims.push((key_id, lease_gen));
                                    }
                                }
                                None => {
                                    failed_items.push((key_id, Some(lease_gen)));
                                }
                            }
                        }

                        if !empty_claims.is_empty() && !self.cache.is_state_redis_circuit_open() {
                            let _ = self.ack_claimed_billing_entries(&empty_claims).await;
                        }

                        if !failed_items.is_empty() {
                            {
                                let mut guard = self.pending_recover_keys.lock();
                                for (id, gen_opt) in &failed_items {
                                    guard.insert(id.clone(), gen_opt.clone());
                                }
                            }
                            let _ = self
                                .reclaim_redis_inflight_items(&failed_items, now_ms)
                                .await;
                        }
                    }
                }
            }
        }

        // Step C: Drain locally buffered dirty entries (no-Redis mode or transient fallback).
        if !self.local_dirty_queue.is_empty() && merged.len() < limit {
            let candidate_keys: Vec<String> = self
                .local_dirty_queue
                .iter()
                .take(limit)
                .map(|e| e.key().clone())
                .collect();
            for key_id in candidate_keys {
                if merged.len() >= limit && !merged.contains_key(&key_id) {
                    break;
                }
                if let Some((_, op_map)) = self.local_dirty_queue.remove(&key_id) {
                    let mut summed: Option<AccumulatedBillingDelta> = None;
                    for (op_id, delta) in op_map {
                        if delta.is_empty() {
                            continue;
                        }
                        local_ops.push((op_id, delta.clone()));
                        match summed.as_mut() {
                            Some(s) => s.merge_from(&delta),
                            None => summed = Some(delta),
                        }
                    }
                    if let Some(delta) = summed {
                        local_entries.push(delta.clone());
                        merged
                            .entry(key_id)
                            .and_modify(|e| e.merge_from(&delta))
                            .or_insert(delta);
                    }
                }
            }
        }

        // BTreeMap guarantees deterministic key_id ascending order; also run explicit helper.
        let mut entries: Vec<AccumulatedBillingDelta> = merged.into_values().collect();
        sort_billing_entries_by_key_id(&mut entries);
        let batch = ClaimedBillingBatch {
            entries,
            redis_claims,
            local_entries,
            reclaimed: reclaimed_count,
        };
        (batch, redis_ops, local_ops)
    }

    /// Post-commit ACK of claimed Redis `inflight` hashes guarded by `_lease_gen` (`ACK_KEY_USAGE_LUA`).
    /// Stale callers with an outdated `lease_gen` return `0` without deleting another worker's lease.
    pub async fn ack_claimed_billing_entries(&self, claims: &[(String, String)]) -> usize {
        if claims.is_empty() {
            return 0;
        }
        let Some(mut conn) = self.cache.state_redis_connection() else {
            tracing::warn!(
                claim_count = claims.len(),
                "state redis unavailable during post-commit billing ACK; leases will expire naturally"
            );
            return 0;
        };
        let zset_key = self.cache.redis_key(BILLING_INFLIGHT_ZSET_KEY);
        let ack_script = ack_key_usage_script();
        let mut acked = 0usize;
        for (key_id, lease_gen) in claims {
            if self.cache.is_state_redis_circuit_open() {
                tracing::warn!(
                    key_id = %key_id,
                    "state redis circuit open during post-commit billing ACK; lease left for expiry recovery"
                );
                break;
            }
            let inflight_key = self
                .cache
                .redis_key(&format!("{}{}", BILLING_INFLIGHT_PREFIX, key_id));
            let res: Option<i32> = self
                .cache
                .state_redis_op(async {
                    ack_script
                        .key(&inflight_key)
                        .key(&zset_key)
                        .arg(key_id)
                        .arg(lease_gen)
                        .invoke_async(&mut conn)
                        .await
                })
                .await;
            match res {
                Some(v) if v > 0 => acked += 1,
                Some(_) => {
                    tracing::debug!(
                        key_id = %key_id,
                        "post-commit billing ACK skipped due to superseded or missing lease generation"
                    );
                }
                None => {
                    tracing::warn!(
                        key_id = %key_id,
                        "post-commit billing ACK failed transiently against state redis"
                    );
                }
            }
        }
        acked
    }

    /// Reclaim unacknowledged Redis `inflight` deltas back into live `delta` + `dirty` on DB failure,
    /// guarded by `_lease_gen` (`RECLAIM_KEY_USAGE_LUA`). Queues `(key_id, Some(lease_gen))` for
    /// next-pass recovery if Redis itself is transiently unreachable.
    pub async fn reclaim_claimed_billing_entries(&self, claims: &[(String, String)]) -> usize {
        if claims.is_empty() {
            return 0;
        }
        {
            let mut guard = self.pending_recover_keys.lock();
            for (key_id, lease_gen) in claims {
                guard.insert(key_id.clone(), Some(lease_gen.clone()));
            }
        }
        let items: Vec<(String, Option<String>)> = claims
            .iter()
            .map(|(k, g)| (k.clone(), Some(g.clone())))
            .collect();
        self.reclaim_redis_inflight_items(&items, 0).await
    }

    /// Compatibility helper: pop and immediately ACK dirty billing deltas.
    /// Production write-behind flusher uses [`claim_dirty_billing_entries`] + post-commit [`ack_claimed_billing_entries`].
    pub async fn pop_dirty_billing_entries(
        &self,
        batch_size: usize,
    ) -> (Vec<AccumulatedBillingDelta>, usize) {
        let batch = self.claim_dirty_billing_entries(batch_size).await;
        if !batch.redis_claims.is_empty() {
            let _ = self.ack_claimed_billing_entries(&batch.redis_claims).await;
        }
        (batch.entries, batch.reclaimed)
    }

    fn retire_local_overlay_ops_locked(&self, ops: &[(String, AccumulatedBillingDelta)]) {
        if ops.is_empty() {
            return;
        }
        let mut by_key: HashMap<&str, Vec<&str>> = HashMap::new();
        for (op_id, delta) in ops {
            by_key
                .entry(delta.key_id.as_str())
                .or_default()
                .push(op_id.as_str());
        }
        self.overlay_retire_seq.fetch_add(1, Ordering::AcqRel);
        for (key_id, op_ids) in by_key {
            let mut has_remaining_handed_off = false;
            self.pending_overlay.remove_if_mut(key_id, |_, map| {
                for op_id in &op_ids {
                    map.remove(*op_id);
                }
                has_remaining_handed_off = map.values().any(|entry| entry.handed_off);
                map.is_empty()
            });
            if !has_remaining_handed_off {
                self.handed_off_keys.remove(key_id);
            }
        }
        self.overlay_retire_seq.fetch_add(1, Ordering::AcqRel);
        self.auth_read_seq.fetch_add(1, Ordering::AcqRel);
    }

    async fn retire_local_overlay_ops(&self, ops: &[(String, AccumulatedBillingDelta)]) {
        if ops.is_empty() {
            return;
        }
        let _w = self.quota_consistency_lock.write().await;
        self.retire_local_overlay_ops_locked(ops);
    }

    /// Mark staged overlay operations as in-flight before PG commit or Redis handoff so any
    /// concurrent `authenticate_api_key` enters MVCC reconciliation and never double-counts them.
    fn mark_ops_in_flight_for_commit(&self, ops: &[(String, AccumulatedBillingDelta)]) {
        if ops.is_empty() {
            return;
        }
        let mut marked_any = false;
        for (op_id, acc) in ops {
            if op_id.is_empty() || acc.key_id.is_empty() {
                continue;
            }
            if let Some(mut map) = self.pending_overlay.get_mut(&acc.key_id) {
                if let Some(op_entry) = map.get_mut(op_id) {
                    op_entry.handed_off = true;
                    let key_hash = self
                        .key_snapshots
                        .get(acc.key_id.as_str())
                        .map(|r| r.key_hash.to_string())
                        .filter(|h| !h.is_empty());
                    self.handed_off_keys
                        .entry(acc.key_id.clone())
                        .and_modify(|v| {
                            if v.is_none() {
                                *v = key_hash.clone();
                            }
                        })
                        .or_insert(key_hash);
                    marked_any = true;
                }
            }
        }
        if marked_any {
            self.auth_read_seq.fetch_add(1, Ordering::AcqRel);
        }
    }

    async fn claim_single_key_ops_from_redis(
        &self,
        key_id: &str,
        now_ms: u64,
    ) -> Option<(Vec<(String, AccumulatedBillingDelta)>, String)> {
        let mut conn = self.cache.state_redis_connection()?;
        if self.cache.is_state_redis_circuit_open() {
            return None;
        }
        let dirty_key = self.cache.redis_key(BILLING_DIRTY_SET_KEY);
        let zset_key = self.cache.redis_key(BILLING_INFLIGHT_ZSET_KEY);
        let delta_key = self
            .cache
            .redis_key(&format!("{}{}", BILLING_DELTA_HASH_PREFIX, key_id));
        let inflight_key = self
            .cache
            .redis_key(&format!("{}{}", BILLING_INFLIGHT_PREFIX, key_id));
        let lease_until = now_ms + self.inflight_lease_ms;
        let lease_gen = uuid::Uuid::new_v4().simple().to_string();
        let claim_script = claim_key_usage_script();
        let res: Option<Vec<String>> = self
            .cache
            .state_redis_op(async {
                claim_script
                    .key(&delta_key)
                    .key(&inflight_key)
                    .key(&dirty_key)
                    .key(&zset_key)
                    .arg(key_id)
                    .arg(now_ms.to_string())
                    .arg(lease_until.to_string())
                    .arg(&lease_gen)
                    .invoke_async(&mut conn)
                    .await
            })
            .await;
        match res {
            Some(raw) => {
                if raw.is_empty() {
                    return None;
                }
                if let Some((total, ops)) = parse_redis_hash_ops(key_id, &lease_gen, &raw) {
                    if !total.is_empty() && !ops.is_empty() {
                        return Some((ops, lease_gen));
                    }
                }
                let _ = self
                    .ack_claimed_billing_entries(&[(key_id.to_string(), lease_gen)])
                    .await;
                None
            }
            None => {
                {
                    let mut guard = self.pending_recover_keys.lock();
                    guard.insert(key_id.to_string(), Some(lease_gen.clone()));
                }
                let _ = self
                    .reclaim_redis_inflight_items(&[(key_id.to_string(), Some(lease_gen))], now_ms)
                    .await;
                None
            }
        }
    }

    async fn commit_billing_ops_to_db(
        &self,
        ops: &[(String, AccumulatedBillingDelta)],
        now_iso_str: &str,
        strong_commit: bool,
    ) -> Result<Vec<String>, StoreError> {
        if ops.is_empty() {
            return Ok(Vec::new());
        }
        match &self.db {
            StoreDatabase::Postgres(pool) => {
                commit_billing_ops_pg(
                    pool,
                    ops,
                    now_iso_str,
                    strong_commit,
                    &self.billing_ops_table_ready,
                )
                .await
            }
        }
    }

    async fn refresh_api_keys_by_ids(&self, key_ids: &[String]) -> AppliedBillingBatch {
        if key_ids.is_empty() {
            return AppliedBillingBatch {
                refreshed: Vec::new(),
                refresh_failed_ids: Vec::new(),
            };
        }
        match &self.db {
            StoreDatabase::Postgres(pool) => refresh_api_keys_pg(pool, key_ids).await,
        }
    }

    async fn apply_cache_and_retire_after_commit(
        &self,
        committed_key_ids: &[String],
        committed_ops: &[(String, AccumulatedBillingDelta)],
        now_ms: u64,
        _invalidate_all_committed: bool,
    ) -> AppliedBillingBatch {
        let _cache_guard = self.post_commit_cache_lock.lock().await;
        // Bump read sequence BEFORE touching L1/L2 so any concurrent `authenticate_api_key`
        // straddling commit->cache->retire discards stale baselines and never backfills L1/L2.
        self.auth_read_seq.fetch_add(1, Ordering::AcqRel);

        let applied = self.refresh_api_keys_by_ids(committed_key_ids).await;
        let mut invalidated_cache_keys = Vec::new();
        let mut bypass_l2_keys = Vec::new();
        let mut need_prefix_fallback = false;
        let mut refreshed_ids = std::collections::HashSet::with_capacity(applied.refreshed.len());

        for row in &applied.refreshed {
            refreshed_ids.insert(row.id.as_str());
            if row.key_hash.is_empty() {
                need_prefix_fallback = true;
                continue;
            }
            if self.handed_off_keys.contains_key(row.id.as_str()) {
                self.handed_off_keys
                    .insert(row.id.to_string(), Some(row.key_hash.to_string()));
            }
            let cache_key = format!("{}{}", APIKEY_AUTH_PREFIX, row.key_hash);
            // Always invalidate L1 and L2 on commit (never overwrite cache with potentially older baseline).
            let l2_ok = self
                .cache
                .invalidate_key_checked(&cache_key, &[APIKEY_DOMAIN_PREFIX, APIKEY_AUTH_PREFIX])
                .await;
            self.cache.delete_l1(&cache_key);
            if !l2_ok {
                self.mark_l2_stale(row.key_hash.as_str());
                bypass_l2_keys.push(cache_key.clone());
            }
            invalidated_cache_keys.push(cache_key);
        }

        // Also handle committed key IDs whose post-commit refresh failed (or returned no row).
        for failed_id in &applied.refresh_failed_ids {
            if let Some(hash) = self
                .key_snapshots
                .get(failed_id.as_str())
                .map(|r| r.key_hash.to_string())
                .filter(|h| !h.is_empty())
            {
                let cache_key = format!("{}{}", APIKEY_AUTH_PREFIX, hash);
                let l2_ok = self
                    .cache
                    .invalidate_key_checked(&cache_key, &[APIKEY_DOMAIN_PREFIX, APIKEY_AUTH_PREFIX])
                    .await;
                self.cache.delete_l1(&cache_key);
                if !l2_ok {
                    self.mark_l2_stale(&hash);
                    bypass_l2_keys.push(cache_key.clone());
                }
                invalidated_cache_keys.push(cache_key);
            } else {
                need_prefix_fallback = true;
            }
        }
        // Also cover any requested key_id missing from both refreshed and failed lists.
        for key_id in committed_key_ids {
            if !refreshed_ids.contains(key_id.as_str())
                && !applied.refresh_failed_ids.contains(key_id)
            {
                if let Some(hash) = self
                    .key_snapshots
                    .get(key_id.as_str())
                    .map(|r| r.key_hash.to_string())
                    .filter(|h| !h.is_empty())
                {
                    let cache_key = format!("{}{}", APIKEY_AUTH_PREFIX, hash);
                    let l2_ok = self
                        .cache
                        .invalidate_key_checked(
                            &cache_key,
                            &[APIKEY_DOMAIN_PREFIX, APIKEY_AUTH_PREFIX],
                        )
                        .await;
                    self.cache.delete_l1(&cache_key);
                    if !l2_ok {
                        self.mark_l2_stale(&hash);
                        bypass_l2_keys.push(cache_key.clone());
                    }
                    invalidated_cache_keys.push(cache_key);
                } else {
                    need_prefix_fallback = true;
                }
            }
        }

        let mut bypass_all_l2 = false;
        let mut publish_prefixes = vec![
            APIKEY_DOMAIN_PREFIX.to_string(),
            APIKEY_AUTH_PREFIX.to_string(),
        ];
        if need_prefix_fallback {
            let (_removed, l2_ok) = self
                .cache
                .invalidate_prefixes_async_checked(
                    &[APIKEY_AUTH_PREFIX.to_string()],
                    Some("billing_refresh_fallback"),
                )
                .await;
            if !l2_ok {
                self.mark_all_l2_stale();
                bypass_all_l2 = true;
            }
        } else if invalidated_cache_keys.is_empty() && !committed_ops.is_empty() {
            publish_prefixes.clear();
        }

        let committed_billing_ops: Vec<(String, String)> = committed_ops
            .iter()
            .filter(|(op_id, d)| !op_id.is_empty() && !d.key_id.is_empty())
            .map(|(op_id, d)| (d.key_id.clone(), op_id.clone()))
            .collect();

        if need_prefix_fallback
            || !invalidated_cache_keys.is_empty()
            || bypass_all_l2
            || !bypass_l2_keys.is_empty()
            || !committed_billing_ops.is_empty()
        {
            self.cache
                .publish_invalidation_payload(
                    &invalidated_cache_keys,
                    &publish_prefixes,
                    &bypass_l2_keys,
                    bypass_all_l2,
                    &committed_billing_ops,
                    Some(&self.db),
                )
                .await;
        }

        // Step 2 (AFTER L1/L2 invalidation): retire committed op_ids under seqlock.
        self.retire_local_overlay_ops(committed_ops).await;

        // Step 3: refresh local snapshots with remaining un-retired overlay ops.
        for failed_id in &applied.refresh_failed_ids {
            self.key_snapshots.remove(failed_id.as_str());
        }
        for row in &applied.refreshed {
            let merged = self.apply_overlay_to_record(row.clone(), now_ms);
            self.key_snapshots.insert(merged.id.to_string(), merged);
        }
        applied
    }

    /// Flush up to `batch_size` dirty billing deltas to PG18 (sorted `UNNEST`) inside an
    /// uncancellable background task so caller timeouts/aborts never lose claimed local deltas.
    pub async fn flush_pending_billing(
        &self,
        batch_size: usize,
    ) -> Result<BillingFlushReport, StoreError> {
        let store = self.clone_handle();
        let jh = tokio::spawn(async move { store.flush_pending_billing_inner(batch_size).await });
        jh.await
            .map_err(|e| StoreError::Database(format!("billing flush task failed: {e}")))?
    }

    async fn flush_pending_billing_inner(
        &self,
        batch_size: usize,
    ) -> Result<BillingFlushReport, StoreError> {
        let _inflight_guard =
            InFlightFlushGuard::acquire(&self.in_flight_flushes, &self.flush_notify);
        let (batch, redis_ops, local_ops) = self.claim_dirty_billing_ops_internal(batch_size).await;
        if redis_ops.is_empty() && local_ops.is_empty() {
            return Ok(BillingFlushReport {
                flushed: 0,
                failed: 0,
                reclaimed: batch.reclaimed,
            });
        }
        let mut restore_guard =
            LocalOpsRestoreGuard::arm(&self.local_dirty_queue, &self.dirty_seq, local_ops);
        let mut all_ops = redis_ops;
        if let Some(ref locals) = restore_guard.ops {
            all_ops.extend(locals.iter().cloned());
        }

        self.mark_ops_in_flight_for_commit(&all_ops);
        let now_ms = current_time_ms();
        let now_iso_str = ms_to_iso(now_ms);
        match self
            .commit_billing_ops_to_db(&all_ops, &now_iso_str, false)
            .await
        {
            Ok(committed_key_ids) => {
                // PG commit succeeded — disarm restore guard BEFORE ACK or post-commit refresh.
                restore_guard.disarm();
                if !batch.redis_claims.is_empty() {
                    let _ = self.ack_claimed_billing_entries(&batch.redis_claims).await;
                }
                let mut affected_set = std::collections::BTreeSet::new();
                for id in committed_key_ids {
                    affected_set.insert(id);
                }
                for (_, delta) in &all_ops {
                    if !delta.key_id.is_empty() {
                        affected_set.insert(delta.key_id.clone());
                    }
                }
                let refresh_ids: Vec<String> = affected_set.into_iter().collect();
                let _ = self
                    .apply_cache_and_retire_after_commit(&refresh_ids, &all_ops, now_ms, false)
                    .await;

                Ok(BillingFlushReport {
                    flushed: batch.entries.len(),
                    failed: 0,
                    reclaimed: batch.reclaimed,
                })
            }
            Err(err) => {
                if !batch.redis_claims.is_empty() {
                    let _ = self
                        .reclaim_claimed_billing_entries(&batch.redis_claims)
                        .await;
                }
                restore_guard.restore_now();
                Err(err)
            }
        }
    }

    /// Flush all pending dirty billing entries (e.g. during graceful shutdown / handover).
    pub async fn drain_billing(&self) -> Result<usize, StoreError> {
        self.drain_billing_with_timeout(Duration::from_secs(15))
            .await
    }

    /// Flush all pending dirty billing entries within `timeout` (graceful handover / shutdown).
    /// Retries transient DB errors and waits for in-flight flushes/handoffs until `timeout` expires.
    pub async fn drain_billing_with_timeout(&self, timeout: Duration) -> Result<usize, StoreError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut total = 0usize;
        let mut last_err: Option<StoreError> = None;

        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                if let Some(err) = last_err {
                    return Err(err);
                }
                return Err(StoreError::Timeout(
                    "drain_billing_with_timeout exceeded deadline".to_string(),
                ));
            }
            let seq_before = self.dirty_seq.load(Ordering::Acquire);
            match tokio::time::timeout(left, self.flush_pending_billing(200)).await {
                Ok(Ok(report)) => {
                    last_err = None;
                    total += report.flushed;
                    if report.flushed > 0 {
                        continue;
                    }
                    if self.in_flight_flushes.load(Ordering::Acquire) > 0 {
                        while self.in_flight_flushes.load(Ordering::Acquire) > 0 {
                            let notified = self.flush_notify.notified();
                            tokio::pin!(notified);
                            notified.as_mut().enable();
                            if self.in_flight_flushes.load(Ordering::Acquire) == 0 {
                                break;
                            }
                            let wait_left =
                                deadline.saturating_duration_since(tokio::time::Instant::now());
                            if wait_left.is_zero() {
                                return Err(StoreError::Timeout(
                                    "drain_billing_with_timeout timed out waiting for in-flight flush"
                                        .to_string(),
                                ));
                            }
                            if tokio::time::timeout(wait_left, notified).await.is_err() {
                                return Err(StoreError::Timeout(
                                    "drain_billing_with_timeout timed out waiting for in-flight flush"
                                        .to_string(),
                                ));
                            }
                        }
                        continue;
                    }
                    if self.local_dirty_queue.is_empty()
                        && self.in_flight_flushes.load(Ordering::Acquire) == 0
                        && self.dirty_seq.load(Ordering::Acquire) == seq_before
                    {
                        break;
                    }
                }
                Ok(Err(err)) => {
                    last_err = Some(err);
                    let wait = Duration::from_millis(50)
                        .min(deadline.saturating_duration_since(tokio::time::Instant::now()));
                    if wait.is_zero() {
                        return Err(last_err.unwrap());
                    }
                    tokio::time::sleep(wait).await;
                }
                Err(_) => {
                    return Err(StoreError::Timeout(
                        "drain_billing_with_timeout timed out during batch flush".to_string(),
                    ));
                }
            }
        }
        Ok(total)
    }

    async fn flush_single_key_immediately(
        &self,
        key_id: &str,
        now_ms: u64,
        now_iso_str: &str,
    ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
        let store = self.clone_handle();
        let key_owned = key_id.to_string();
        let iso_owned = now_iso_str.to_string();
        let jh = tokio::spawn(async move {
            store
                .flush_single_key_immediately_inner(&key_owned, now_ms, &iso_owned)
                .await
        });
        jh.await
            .map_err(|e| StoreError::Database(format!("sync billing flush task failed: {e}")))?
    }

    async fn flush_single_key_immediately_inner(
        &self,
        key_id: &str,
        now_ms: u64,
        now_iso_str: &str,
    ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
        let _inflight_guard =
            InFlightFlushGuard::acquire(&self.in_flight_flushes, &self.flush_notify);

        // Claim local ops FIRST under restore guard, then Redis ops, so any abort/panic/DB failure
        // restores local ops losslessly and duplicate op_ids deduplicate cleanly at PG commit.
        let mut local_ops: Vec<(String, AccumulatedBillingDelta)> = Vec::new();
        if let Some((_, op_map)) = self.local_dirty_queue.remove(key_id) {
            for (op_id, d) in op_map {
                if !d.is_empty() {
                    local_ops.push((op_id, d));
                }
            }
        }
        let mut restore_guard =
            LocalOpsRestoreGuard::arm(&self.local_dirty_queue, &self.dirty_seq, local_ops);
        let redis_claim = self.claim_single_key_ops_from_redis(key_id, now_ms).await;

        let mut all_ops: Vec<(String, AccumulatedBillingDelta)> = Vec::new();
        if let Some((ref rops, _)) = redis_claim {
            all_ops.extend(rops.iter().cloned());
        }
        if let Some(ref locals) = restore_guard.ops {
            all_ops.extend(locals.iter().cloned());
        }
        if all_ops.is_empty() {
            restore_guard.disarm();
            return Ok(None);
        }

        self.mark_ops_in_flight_for_commit(&all_ops);
        // Cap-hit / `force_sync_flush` enforces strong durability (`SET LOCAL synchronous_commit = on`).
        let committed_key_ids = match self
            .commit_billing_ops_to_db(&all_ops, now_iso_str, true)
            .await
        {
            Ok(ids) => ids,
            Err(err) => {
                if let Some((_, lease_gen)) = redis_claim {
                    let _ = self
                        .reclaim_claimed_billing_entries(&[(key_id.to_string(), lease_gen)])
                        .await;
                }
                restore_guard.restore_now();
                return Err(err);
            }
        };

        restore_guard.disarm();
        if let Some((_, lease_gen)) = redis_claim {
            let _ = self
                .ack_claimed_billing_entries(&[(key_id.to_string(), lease_gen)])
                .await;
        }

        let mut affected_set = std::collections::BTreeSet::new();
        for id in committed_key_ids {
            affected_set.insert(id);
        }
        affected_set.insert(key_id.to_string());
        let target_ids: Vec<String> = affected_set.into_iter().collect();
        let applied = self
            .apply_cache_and_retire_after_commit(&target_ids, &all_ops, now_ms, true)
            .await;

        if let Some(rec) = applied.refreshed.into_iter().next() {
            let merged = self.apply_overlay_to_record(rec, now_ms);
            return Ok(Some(merged));
        }
        Ok(None)
    }
}

#[async_trait]
impl AuthStore for GatewayAuthStore {
    async fn authenticate_api_key(
        &self,
        raw_key: &str,
    ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
        if raw_key.is_empty() {
            return Ok(None);
        }
        let now_ms = current_time_ms();

        // 0. Synthetic auth parity (`src/server.mjs` `requireAuthAsync`):
        //    Panel session tokens (`kin-panel-*` from `redis-state` -> PG `panel_sessions` ->
        //    legacy `data/panel-sessions.json`, validated fail-closed against `users` / env-admin)
        //    and Master env API key (`VM2API_API_KEY` / `KIN_API_KEY`) bypass `api_keys` cache.
        if raw_key.starts_with(PANEL_TOKEN_PREFIX) {
            if let Some(panel_rec) = self.verify_panel_session(raw_key, now_ms).await {
                return Ok(Some(panel_rec));
            }
            return Ok(self.verify_master_api_key(raw_key));
        }
        if let Some(master_rec) = self.verify_master_api_key(raw_key) {
            return Ok(Some(master_rec));
        }

        let hash = self.hash_api_key(raw_key);
        let cache_key = format!("{}{}", APIKEY_AUTH_PREFIX, hash);

        if self.has_handed_off_ops_for_hash(&hash) {
            return self
                .authenticate_with_mvcc_reconcile(&hash, &cache_key, now_ms)
                .await;
        }

        for _attempt in 0..4usize {
            let ret_before = self.overlay_retire_seq.load(Ordering::Acquire);
            let auth_before = self.auth_read_seq.load(Ordering::Acquire);
            let l1_ep_before = self.cache.invalidate_epoch();
            if (ret_before & 1) == 1 {
                tokio::task::yield_now().await;
                continue;
            }
            let bypass_l2 = self.is_l2_bypassed(&hash);
            let force_db = _attempt >= 2 || bypass_l2;
            let mut baseline_opt: Option<ApiKeyAuthRecord> = None;
            let mut from_db = false;

            if !force_db {
                // 1. Positive L1 cache
                if let Some(raw_json) = self.cache.get_l1_raw(&cache_key) {
                    if let Some(rec) = decode_cached_api_key(&raw_json) {
                        baseline_opt = Some(rec);
                    } else {
                        self.cache.delete_l1(&cache_key);
                    }
                }
                // 2. Bounded L1 negative cache
                if baseline_opt.is_none() && self.cache.is_neg_cached(&hash) {
                    if (self.overlay_retire_seq.load(Ordering::Acquire) & 1) == 0
                        && self.overlay_retire_seq.load(Ordering::Acquire) == ret_before
                        && self.auth_read_seq.load(Ordering::Acquire) == auth_before
                    {
                        return Ok(None);
                    }
                    tokio::task::yield_now().await;
                    continue;
                }
                // 3. L2 Redis (skipped when L2 invalidation failed and is marked stale)
                if baseline_opt.is_none() && self.cache.has_redis() && !bypass_l2 {
                    if let Some(val) = self
                        .cache
                        .get::<serde_json::Value>(
                            &cache_key,
                            &[APIKEY_DOMAIN_PREFIX, APIKEY_AUTH_PREFIX],
                            self.l1_ttl,
                        )
                        .await
                    {
                        if let Some(rec) = decode_cached_api_key_value(&val) {
                            baseline_opt = Some(rec);
                        } else {
                            let _ = self
                                .cache
                                .invalidate_key_checked(
                                    &cache_key,
                                    &[APIKEY_DOMAIN_PREFIX, APIKEY_AUTH_PREFIX],
                                )
                                .await;
                        }
                    }
                }
            }

            // 4. Authoritative DB lookup (PG18 pool)
            let mut l2_ver_before = None;
            let baseline = match baseline_opt {
                Some(rec) => rec,
                None => {
                    from_db = true;
                    l2_ver_before = self
                        .cache
                        .read_key_version(&cache_key, &[APIKEY_DOMAIN_PREFIX, APIKEY_AUTH_PREFIX])
                        .await;
                    let Some(rec) = self.load_key_by_hash_from_db(&hash).await? else {
                        self.cache.set_neg_cached(hash, self.neg_ttl);
                        return Ok(None);
                    };
                    self.cache.delete_neg_cached(&hash);
                    rec
                }
            };

            let effective = self.apply_overlay_to_record(baseline.clone(), now_ms);
            let ret_after = self.overlay_retire_seq.load(Ordering::Acquire);
            let auth_after = self.auth_read_seq.load(Ordering::Acquire);
            let consistent =
                (ret_after & 1) == 0 && ret_after == ret_before && auth_after == auth_before;

            if self.has_handed_off_ops_for_hash(&hash) {
                return self
                    .authenticate_with_mvcc_reconcile(&hash, &cache_key, now_ms)
                    .await;
            }
            if consistent {
                if from_db {
                    let wrapped = VersionedCacheEnvelope {
                        v: CACHE_SCHEMA_VERSION,
                        data: baseline,
                    };
                    match self
                        .cache
                        .set_checked_if_epoch_and_gen(
                            &cache_key,
                            &wrapped,
                            self.l1_ttl,
                            self.l2_ttl,
                            &[APIKEY_DOMAIN_PREFIX, APIKEY_AUTH_PREFIX],
                            l1_ep_before,
                            l2_ver_before.as_ref(),
                        )
                        .await
                    {
                        CheckedSetOutcome::Written => {
                            if self.overlay_retire_seq.load(Ordering::Acquire) == ret_before
                                && self.auth_read_seq.load(Ordering::Acquire) == auth_before
                            {
                                self.l2_stale_until.remove(&hash);
                            } else {
                                let l2_ok = self
                                    .cache
                                    .invalidate_key_checked(
                                        &cache_key,
                                        &[APIKEY_DOMAIN_PREFIX, APIKEY_AUTH_PREFIX],
                                    )
                                    .await;
                                if !l2_ok {
                                    self.mark_l2_stale(&hash);
                                    self.cache
                                        .publish_invalidation_payload(
                                            std::slice::from_ref(&cache_key),
                                            &[],
                                            std::slice::from_ref(&cache_key),
                                            false,
                                            &[],
                                            Some(&self.db),
                                        )
                                        .await;
                                }
                            }
                        }
                        CheckedSetOutcome::StaleGeneration => {}
                        CheckedSetOutcome::RedisUnavailable => {
                            self.mark_l2_stale(&hash);
                        }
                    }
                }
                self.key_snapshots
                    .insert(effective.id.to_string(), effective.clone());
                return Ok(Some(effective));
            }
            tokio::task::yield_now().await;
        }

        // All lock-free attempts raced with concurrent overlay retirement or cache invalidation:
        // reconcile against an authoritative REPEATABLE READ PG snapshot with pending_overlay op_ids.
        return self
            .authenticate_with_mvcc_reconcile(&hash, &cache_key, now_ms)
            .await;
    }

    async fn acquire_concurrency(
        &self,
        key_id: &str,
        max: u32,
    ) -> Result<ConcurrencyPermit, StoreError> {
        self.acquire_key_and_user_concurrency(key_id, max, None, 0)
            .await
    }

    async fn acquire_key_and_user_concurrency(
        &self,
        key_id: &str,
        key_max: u32,
        user_id: Option<&str>,
        user_max: u32,
    ) -> Result<ConcurrencyPermit, StoreError> {
        #[cfg(test)]
        {
            self.acquire_key_and_user_concurrency_inner(key_id, key_max, user_id, user_max, None)
                .await
        }
        #[cfg(not(test))]
        {
            self.acquire_key_and_user_concurrency_inner(key_id, key_max, user_id, user_max)
                .await
        }
    }

    async fn check_and_incr_rpm(
        &self,
        key_id: &str,
        limit: u32,
        now_ms: u64,
    ) -> Result<RpmCheckResult, StoreError> {
        if limit == 0 || key_id.is_empty() {
            return Ok(RpmCheckResult::allowed_unlimited(now_ms));
        }
        const WIN_SEC: u64 = 60;
        if let Some(now_sec) = self.redis_now_sec().await {
            if let Some(mut conn) = self.cache.state_redis_connection() {
                let bucket = now_sec / WIN_SEC;
                let reset_sec = (bucket + 1) * WIN_SEC;
                let retry_after_sec = reset_sec.saturating_sub(now_sec).max(1);
                let rkey = self
                    .cache
                    .redis_key(&format!("{RPM_KEY_PREFIX}key:{key_id}:{bucket}"));
                let script = check_and_incr_rpm_script();
                let res: Option<(i32, i64)> = self
                    .cache
                    .state_redis_op(async {
                        script
                            .key(&rkey)
                            .arg(limit as i64)
                            .arg((WIN_SEC * 2) as i64)
                            .invoke_async(&mut conn)
                            .await
                    })
                    .await;
                if let Some((allowed_flag, raw_count)) = res {
                    let count = raw_count.max(0) as u32;
                    if allowed_flag == 0 {
                        return Ok(RpmCheckResult {
                            allowed: false,
                            current: limit.max(count),
                            limit,
                            retry_after_sec,
                            reset_at_ms: reset_sec * 1_000,
                            reservation: None,
                        });
                    }
                    return Ok(RpmCheckResult {
                        allowed: true,
                        current: count,
                        limit,
                        retry_after_sec: 0,
                        reset_at_ms: reset_sec * 1_000,
                        reservation: Some(RpmReservation {
                            backend: RpmChargeBackend::Redis,
                            bucket,
                            reset_at_ms: reset_sec * 1_000,
                        }),
                    });
                }
            }
        }

        // Local fixed-window bucket fallback matching `ConcurrencyCache.checkAndIncrRpm`.
        let now_sec = now_ms / 1_000;
        let bucket = now_sec / WIN_SEC;
        let reset_sec = (bucket + 1) * WIN_SEC;
        let retry_after_sec = reset_sec.saturating_sub(now_sec).max(1);
        let local_key = format!("key:{key_id}:{bucket}");
        self.prune_local_rpm(now_ms);
        let expires_at_ms = (reset_sec + WIN_SEC) * 1_000;
        let mut entry = self
            .local_rpm
            .entry(local_key)
            .or_insert((0, expires_at_ms));
        if entry.1 <= now_ms {
            *entry = (0, expires_at_ms);
        }
        if entry.0 >= limit {
            return Ok(RpmCheckResult {
                allowed: false,
                current: entry.0,
                limit,
                retry_after_sec,
                reset_at_ms: reset_sec * 1_000,
                reservation: None,
            });
        }
        entry.0 += 1;
        Ok(RpmCheckResult {
            allowed: true,
            current: entry.0,
            limit,
            retry_after_sec: 0,
            reset_at_ms: reset_sec * 1_000,
            reservation: Some(RpmReservation {
                backend: RpmChargeBackend::Local,
                bucket,
                reset_at_ms: reset_sec * 1_000,
            }),
        })
    }

    async fn peek_rpm_count(&self, key_id: &str, now_ms: u64) -> u32 {
        if key_id.is_empty() {
            return 0;
        }
        const WIN_SEC: u64 = 60;
        if let Some(now_sec) = self.redis_now_sec().await {
            if let Some(mut conn) = self.cache.state_redis_connection() {
                let bucket = now_sec / WIN_SEC;
                let rkey = self
                    .cache
                    .redis_key(&format!("{RPM_KEY_PREFIX}key:{key_id}:{bucket}"));
                let val: Option<Option<String>> = self
                    .cache
                    .state_redis_op(async {
                        redis::cmd("GET").arg(&rkey).query_async(&mut conn).await
                    })
                    .await;
                if let Some(raw_opt) = val {
                    return raw_opt
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0)
                        .max(0) as u32;
                }
            }
        }
        let bucket = (now_ms / 1_000) / WIN_SEC;
        let local_key = format!("key:{key_id}:{bucket}");
        self.local_rpm
            .get(&local_key)
            .filter(|e| e.1 > now_ms)
            .map(|e| e.0)
            .unwrap_or(0)
    }

    async fn check_rpm_peek(
        &self,
        key_id: &str,
        limit: u32,
        now_ms: u64,
    ) -> Result<RpmCheckResult, StoreError> {
        if limit == 0 || key_id.is_empty() {
            return Ok(RpmCheckResult::allowed_unlimited(now_ms));
        }
        const WIN_SEC: u64 = 60;
        if let Some(now_sec) = self.redis_now_sec().await {
            if let Some(mut conn) = self.cache.state_redis_connection() {
                let bucket = now_sec / WIN_SEC;
                let reset_sec = (bucket + 1) * WIN_SEC;
                let retry_after_sec = reset_sec.saturating_sub(now_sec).max(1);
                let rkey = self
                    .cache
                    .redis_key(&format!("{RPM_KEY_PREFIX}key:{key_id}:{bucket}"));
                let val: Option<Option<String>> = self
                    .cache
                    .state_redis_op(async {
                        redis::cmd("GET").arg(&rkey).query_async(&mut conn).await
                    })
                    .await;
                if let Some(raw_opt) = val {
                    let count = raw_opt
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0)
                        .max(0) as u32;
                    if count >= limit {
                        return Ok(RpmCheckResult {
                            allowed: false,
                            current: count,
                            limit,
                            retry_after_sec,
                            reset_at_ms: reset_sec * 1_000,
                            reservation: None,
                        });
                    }
                    return Ok(RpmCheckResult {
                        allowed: true,
                        current: count,
                        limit,
                        retry_after_sec: 0,
                        reset_at_ms: reset_sec * 1_000,
                        reservation: None,
                    });
                }
            }
        }

        let now_sec = now_ms / 1_000;
        let bucket = now_sec / WIN_SEC;
        let reset_sec = (bucket + 1) * WIN_SEC;
        let retry_after_sec = reset_sec.saturating_sub(now_sec).max(1);
        let local_key = format!("key:{key_id}:{bucket}");
        let count = self
            .local_rpm
            .get(&local_key)
            .filter(|e| e.1 > now_ms)
            .map(|e| e.0)
            .unwrap_or(0);
        if count >= limit {
            return Ok(RpmCheckResult {
                allowed: false,
                current: count,
                limit,
                retry_after_sec,
                reset_at_ms: reset_sec * 1_000,
                reservation: None,
            });
        }
        Ok(RpmCheckResult {
            allowed: true,
            current: count,
            limit,
            retry_after_sec: 0,
            reset_at_ms: reset_sec * 1_000,
            reservation: None,
        })
    }

    async fn rollback_rpm(&self, key_id: &str, reset_at_ms: u64) {
        const WIN_SEC: u64 = 60;
        if key_id.is_empty() || reset_at_ms < WIN_SEC * 1_000 {
            return;
        }
        let bucket = (reset_at_ms / 1_000 / WIN_SEC).saturating_sub(1);
        if self.rollback_redis_rpm_bucket(key_id, bucket).await {
            return;
        }
        self.rollback_local_rpm_bucket(key_id, bucket);
    }

    async fn rollback_rpm_reservation(&self, key_id: &str, reservation: RpmReservation) {
        if key_id.is_empty() {
            return;
        }
        match reservation.backend {
            RpmChargeBackend::Redis => {
                let _ = self
                    .rollback_redis_rpm_bucket(key_id, reservation.bucket)
                    .await;
            }
            RpmChargeBackend::Local => {
                self.rollback_local_rpm_bucket(key_id, reservation.bucket);
            }
            RpmChargeBackend::None => {}
        }
    }

    async fn active_concurrency_counts(
        &self,
        key_id: &str,
        user_id: Option<&str>,
    ) -> (usize, usize) {
        let key_cnt = self.count_scope_slots(&format!("key:{key_id}")).await;
        let user_cnt = match user_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(uid) => self.count_scope_slots(&format!("user:{uid}")).await,
            None => 0,
        };
        (key_cnt, user_cnt)
    }

    async fn key_usage_periods(
        &self,
        key_id: &str,
        periods: &[KeyUsagePeriodSpec],
    ) -> Result<BTreeMap<String, KeyUsagePeriodBucket>, StoreError> {
        let mut sorted: Vec<KeyUsagePeriodSpec> = periods.to_vec();
        sorted.sort_by(|a, b| b.since.cmp(&a.since));
        if key_id.is_empty() || sorted.is_empty() {
            return Ok(BTreeMap::new());
        }
        let raw_rows = match &self.db {
            StoreDatabase::Postgres(pool) => {
                query_key_usage_periods_pg(pool, key_id, &sorted).await?
            }
        };
        Ok(fold_key_period_rows(&sorted, &raw_rows))
    }

    async fn key_recent_requests(
        &self,
        key_id: &str,
        limit: usize,
        before: Option<&KeyRecentCursor>,
    ) -> Result<KeyRecentRequestsPage, StoreError> {
        if key_id.is_empty() {
            return Ok(KeyRecentRequestsPage::default());
        }
        let n = limit.clamp(1, KEY_SELF_RECENT_MAX);
        match &self.db {
            StoreDatabase::Postgres(pool) => {
                query_key_recent_requests_pg(pool, key_id, n, before).await
            }
        }
    }

    async fn read_setting_json(&self, key: &str) -> Result<Option<serde_json::Value>, StoreError> {
        let key_s = key.trim();
        if key_s.is_empty() {
            return Ok(None);
        }
        match &self.db {
            StoreDatabase::Postgres(pool) => {
                let client = pool
                    .get()
                    .await
                    .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
                let row = client
                    .query_opt(
                        "SELECT value FROM settings WHERE key = $1::text LIMIT 1",
                        &[&key_s],
                    )
                    .await
                    .map_err(|e| StoreError::Database(e.to_string()))?;
                Ok(row.and_then(|r| {
                    let s: String = r.get(0);
                    serde_json::from_str::<serde_json::Value>(&s).ok()
                }))
            }
        }
    }

    async fn load_account_extra_json(
        &self,
        account_id: Option<&str>,
        vm_id: Option<&str>,
    ) -> Result<Option<serde_json::Value>, StoreError> {
        let aid = account_id.map(str::trim).filter(|s| !s.is_empty());
        let vid = vm_id.map(str::trim).filter(|s| !s.is_empty());
        if aid.is_none() && vid.is_none() {
            return Ok(None);
        }
        match &self.db {
            StoreDatabase::Postgres(pool) => {
                let client = pool
                    .get()
                    .await
                    .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
                let row = if let Some(a) = aid {
                    client
                        .query_opt(
                            "SELECT extra FROM accounts WHERE id = $1::text AND deleted_at IS NULL LIMIT 1",
                            &[&a],
                        )
                        .await
                        .map_err(|e| StoreError::Database(e.to_string()))?
                } else {
                    None
                };
                let row = match row {
                    Some(r) => Some(r),
                    None => {
                        if let Some(v) = vid {
                            client
                                .query_opt(
                                    "SELECT extra FROM accounts WHERE vm_id = $1::text AND deleted_at IS NULL LIMIT 1",
                                    &[&v],
                                )
                                .await
                                .map_err(|e| StoreError::Database(e.to_string()))?
                        } else {
                            None
                        }
                    }
                };
                Ok(row.and_then(|r| {
                    let s: String = r.get(0);
                    serde_json::from_str::<serde_json::Value>(&s).ok()
                }))
            }
        }
    }

    fn stage_billing_overlay(&self, delta: &BillingDelta) -> bool {
        if delta.api_key_id.is_empty() || is_synthetic_auth_key_id(delta.api_key_id.as_str()) {
            return false;
        }
        let now_ms = if delta.now_ms > 0 {
            delta.now_ms
        } else {
            current_time_ms()
        };
        let now_iso_str = ms_to_iso(now_ms);
        let mut acc = AccumulatedBillingDelta::from_billing_delta(delta);
        acc.last_used_at = Some(now_iso_str);
        if acc.is_empty() {
            return false;
        }
        let op_id = self.next_billing_op_id();

        self.pending_overlay
            .entry(delta.api_key_id.to_string())
            .or_default()
            .insert(
                op_id.clone(),
                StagedOverlayOp {
                    delta: acc.clone(),
                    handed_off: false,
                },
            );
        // Synchronously enqueue into durable `local_dirty_queue` before HTTP response returns so
        // shutdown `drain_billing_with_timeout` never loses the delta even if `wait_inflight_drain`
        // times out while `record_billing_delta_with_stage` is still blocked in cold DB lookup.
        self.accumulate_local_dirty_with_op(&op_id, &acc);

        if let Some(mut snap_entry) = self.key_snapshots.get_mut(delta.api_key_id.as_str()) {
            let next = Self::apply_accumulated_delta_to_record(snap_entry.clone(), &acc, now_ms);
            *snap_entry = next;
        }
        true
    }

    async fn record_billing_delta(&self, delta: BillingDelta) -> Result<(), StoreError> {
        let staged = self.stage_billing_overlay(&delta);
        self.record_billing_delta_with_stage(delta, staged).await
    }

    async fn record_billing_delta_with_stage(
        &self,
        delta: BillingDelta,
        already_staged: bool,
    ) -> Result<(), StoreError> {
        if delta.api_key_id.is_empty() || is_synthetic_auth_key_id(delta.api_key_id.as_str()) {
            return Ok(());
        }
        if !already_staged {
            let _ = self.stage_billing_overlay(&delta);
        }
        let now_ms = if delta.now_ms > 0 {
            delta.now_ms
        } else {
            current_time_ms()
        };
        let now_iso_str = ms_to_iso(now_ms);

        // Inspect latest snapshot (or load DB baseline + apply pending_overlay) to detect cap hits.
        // `stage_billing_overlay` already updated `pending_overlay`, `local_dirty_queue`, and
        // `key_snapshots` (if present), so never merge/enqueue `delta` a second time.
        let effective_rec = match self.key_snapshots.get(delta.api_key_id.as_str()) {
            Some(r) => Some(r.clone()),
            None => match self.load_key_by_id_from_db(delta.api_key_id.as_str()).await {
                Ok(Some(db_rec)) => {
                    let merged = self.apply_overlay_to_record(db_rec, now_ms);
                    self.key_snapshots
                        .insert(merged.id.to_string(), merged.clone());
                    Some(merged)
                }
                Ok(None) => None,
                Err(err) => {
                    // `stage_billing_overlay` already placed the delta in `local_dirty_queue`.
                    return Err(err);
                }
            },
        };

        let mut hit_cap = delta.force_sync_flush || !self.write_behind_enabled;
        if let Some(rec) = effective_rec {
            if is_record_quota_capped(&rec, now_ms) {
                hit_cap = true;
            }
        }

        if hit_cap {
            self.flush_single_key_immediately(delta.api_key_id.as_str(), now_ms, &now_iso_str)
                .await?;
            return Ok(());
        }

        // If state-Redis write-behind is configured, move locally staged ops to Redis inside an
        // uncancellable task preserving identical `op_id`s; if a flush/drain already claimed them,
        // do nothing so we never double-charge.
        if self.cache.state_redis_connection().is_some() {
            let store = self.clone_handle();
            let key_owned = delta.api_key_id.to_string();
            let _ = tokio::spawn(async move {
                store.handoff_local_ops_to_redis_inner(&key_owned).await;
            })
            .await;
        }
        Ok(())
    }
}

impl GatewayAuthStore {
    async fn handoff_local_ops_to_redis_inner(&self, key_id: &str) {
        let _inflight_guard =
            InFlightFlushGuard::acquire(&self.in_flight_flushes, &self.flush_notify);
        let Some((_, op_map)) = self.local_dirty_queue.remove(key_id) else {
            return;
        };
        let ops: Vec<(String, AccumulatedBillingDelta)> =
            op_map.into_iter().filter(|(_, d)| !d.is_empty()).collect();
        if ops.is_empty() {
            return;
        }
        let mut restore_guard =
            LocalOpsRestoreGuard::arm(&self.local_dirty_queue, &self.dirty_seq, ops.clone());
        let mut failed = Vec::new();
        for (op_id, acc) in ops {
            let pushed = if let Some(mut conn) = self.cache.state_redis_connection() {
                self.mark_ops_in_flight_for_commit(&[(op_id.clone(), acc.clone())]);
                let hash_key = self
                    .cache
                    .redis_key(&format!("{}{}", BILLING_DELTA_HASH_PREFIX, acc.key_id));
                let dirty_key = self.cache.redis_key(BILLING_DIRTY_SET_KEY);
                let inflight_key = self
                    .cache
                    .redis_key(&format!("{}{}", BILLING_INFLIGHT_PREFIX, acc.key_id));
                let script = accumulate_key_usage_script();
                let op_payload = encode_redis_op_payload(&acc);
                let res: Option<i32> = self
                    .cache
                    .state_redis_op(async {
                        script
                            .key(&hash_key)
                            .key(&dirty_key)
                            .key(&inflight_key)
                            .arg(acc.requests.to_string())
                            .arg(acc.quota_requests_used.to_string())
                            .arg(acc.tokens_in.to_string())
                            .arg(acc.tokens_out.to_string())
                            .arg(acc.cache_read_tokens.to_string())
                            .arg(acc.cache_creation_tokens.to_string())
                            .arg(acc.cost_usd.to_string())
                            .arg(acc.last_used_at.as_deref().unwrap_or(""))
                            .arg(&acc.key_id)
                            .arg(&op_id)
                            .arg(&op_payload)
                            .invoke_async(&mut conn)
                            .await
                    })
                    .await;
                res.is_some()
            } else {
                false
            };
            if pushed {
                self.dirty_seq.fetch_add(1, Ordering::AcqRel);
            } else {
                failed.push((op_id, acc));
            }
        }
        restore_guard.disarm();
        if !failed.is_empty() {
            self.restore_local_dirty_ops(&failed);
        }
    }
}

fn encode_redis_op_payload(d: &AccumulatedBillingDelta) -> String {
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

fn parse_redis_hash_ops(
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

#[allow(dead_code)]
fn parse_redis_hash_reply(key_id: &str, raw: &[String]) -> Option<AccumulatedBillingDelta> {
    parse_redis_hash_ops(key_id, "legacy", raw).map(|(total, _)| total)
}

fn decode_cached_api_key(raw_json: &str) -> Option<ApiKeyAuthRecord> {
    let val: serde_json::Value = serde_json::from_str(raw_json).ok()?;
    decode_cached_api_key_value(&val)
}

fn decode_cached_api_key_value(val: &serde_json::Value) -> Option<ApiKeyAuthRecord> {
    if let Some(obj) = val.as_object() {
        if let (Some(v), Some(data)) = (obj.get("v"), obj.get("data")) {
            if v.as_u64() != Some(CACHE_SCHEMA_VERSION as u64) {
                return None;
            }
            return serde_json::from_value::<ApiKeyAuthRecord>(data.clone()).ok();
        }
    }
    serde_json::from_value::<ApiKeyAuthRecord>(val.clone()).ok()
}

fn parse_string_list(raw: Option<&str>) -> Vec<CompactString> {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    if text.starts_with('[') {
        if let Ok(arr) = serde_json::from_str::<Vec<String>>(text) {
            return arr
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .map(CompactString::from)
                .collect();
        }
    }
    text.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(CompactString::from)
        .collect()
}

fn positive_limit(v: f64) -> Option<f64> {
    if v.is_finite() && v > 0.0 {
        Some(v)
    } else {
        None
    }
}

const LOAD_API_KEY_PG_BY_HASH_SQL: &str = r#"SELECT
    k.id,
    COALESCE(k.key_hash, ''),
    k.user_id,
    COALESCE(k.status, 'active'),
    COALESCE(k.allowed_vms, '[]'),
    k.vm_pool_id,
    COALESCE(k.allowed_models, '[]'),
    COALESCE(k.quota, 0.0)::double precision,
    COALESCE(k.quota_used, 0.0)::double precision,
    COALESCE(k.rate_limit_5h, 0.0)::double precision,
    COALESCE(k.usage_5h, 0.0)::double precision,
    k.window_5h_start,
    COALESCE(k.rate_limit_1d, 0.0)::double precision,
    COALESCE(k.usage_1d, 0.0)::double precision,
    k.window_1d_start,
    COALESCE(k.rate_limit_7d, 0.0)::double precision,
    COALESCE(k.usage_7d, 0.0)::double precision,
    k.window_7d_start,
    COALESCE(k.max_concurrency, 0)::integer,
    COALESCE(k.category, 'oauth'),
    COALESCE(k.group_type, 'all'),
    COALESCE(k.group_id, 1)::bigint,
    k.expires_at,
    COALESCE(k.quota_requests, 0)::bigint,
    COALESCE(k.quota_requests_used, 0)::bigint,
    COALESCE(k.rpm, 0)::integer,
    u.status AS owner_status,
    u.role AS owner_role,
    COALESCE(g.rate_multiplier, 1.0)::double precision AS group_rate_multiplier,
    k.owner_id,
    COALESCE(k.permission_tier, 'platform'),
    k.default_pool_id,
    COALESCE(k.pool_binding_mode, 'legacy_scope'),
    COALESCE(k.allowed_endpoints, '[]'),
    COALESCE(k.allowed_gemini_envs, '[]'),
    k.api_endpoint_id,
    COALESCE(u.concurrency, 0)::integer,
    k.name,
    k.key_prefix,
    k.key_suffix,
    k.created_at,
    k.last_used_at,
    COALESCE(to_jsonb(k) ->> 'device_id_trust', 'trusted')
 FROM api_keys k
 LEFT JOIN users u ON u.id = k.user_id AND u.deleted_at IS NULL
 LEFT JOIN groups g ON g.id = COALESCE(k.group_id, 1) AND g.deleted_at IS NULL
 WHERE k.key_hash = $1 AND k.deleted_at IS NULL
 LIMIT 1"#;

const LOAD_API_KEY_PG_BY_ID_SQL: &str = r#"SELECT
    k.id,
    COALESCE(k.key_hash, ''),
    k.user_id,
    COALESCE(k.status, 'active'),
    COALESCE(k.allowed_vms, '[]'),
    k.vm_pool_id,
    COALESCE(k.allowed_models, '[]'),
    COALESCE(k.quota, 0.0)::double precision,
    COALESCE(k.quota_used, 0.0)::double precision,
    COALESCE(k.rate_limit_5h, 0.0)::double precision,
    COALESCE(k.usage_5h, 0.0)::double precision,
    k.window_5h_start,
    COALESCE(k.rate_limit_1d, 0.0)::double precision,
    COALESCE(k.usage_1d, 0.0)::double precision,
    k.window_1d_start,
    COALESCE(k.rate_limit_7d, 0.0)::double precision,
    COALESCE(k.usage_7d, 0.0)::double precision,
    k.window_7d_start,
    COALESCE(k.max_concurrency, 0)::integer,
    COALESCE(k.category, 'oauth'),
    COALESCE(k.group_type, 'all'),
    COALESCE(k.group_id, 1)::bigint,
    k.expires_at,
    COALESCE(k.quota_requests, 0)::bigint,
    COALESCE(k.quota_requests_used, 0)::bigint,
    COALESCE(k.rpm, 0)::integer,
    u.status AS owner_status,
    u.role AS owner_role,
    COALESCE(g.rate_multiplier, 1.0)::double precision AS group_rate_multiplier,
    k.owner_id,
    COALESCE(k.permission_tier, 'platform'),
    k.default_pool_id,
    COALESCE(k.pool_binding_mode, 'legacy_scope'),
    COALESCE(k.allowed_endpoints, '[]'),
    COALESCE(k.allowed_gemini_envs, '[]'),
    k.api_endpoint_id,
    COALESCE(u.concurrency, 0)::integer,
    k.name,
    k.key_prefix,
    k.key_suffix,
    k.created_at,
    k.last_used_at,
    COALESCE(to_jsonb(k) ->> 'device_id_trust', 'trusted')
 FROM api_keys k
 LEFT JOIN users u ON u.id = k.user_id AND u.deleted_at IS NULL
 LEFT JOIN groups g ON g.id = COALESCE(k.group_id, 1) AND g.deleted_at IS NULL
 WHERE k.id = $1 AND k.deleted_at IS NULL
 LIMIT 1"#;

const LOAD_API_KEY_POOLS_PG_SQL: &str = "SELECT pool_id, COALESCE(is_default, 0)::integer FROM api_key_pool_bindings WHERE api_key_id = $1 ORDER BY is_default DESC, pool_id";
const LOAD_SCHEDULER_POOL_JEV_PROFILES_PG_SQL: &str =
    "SELECT id, jev_profile FROM scheduler_pools WHERE id = ANY($1)";

async fn load_api_key_pg(
    pool: &deadpool_postgres::Pool,
    lookup: &str,
    by_id: bool,
) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
    let client = pool
        .get()
        .await
        .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
    load_api_key_pg_with_client(&client, lookup, by_id).await
}

async fn load_api_key_pg_with_client(
    client: &impl deadpool_postgres::GenericClient,
    lookup: &str,
    by_id: bool,
) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
    let sql = if by_id {
        LOAD_API_KEY_PG_BY_ID_SQL
    } else {
        LOAD_API_KEY_PG_BY_HASH_SQL
    };
    let stmt = client
        .prepare_cached(sql)
        .await
        .map_err(|e| StoreError::Database(e.to_string()))?;

    let row = client
        .query_opt(&stmt, &[&lookup])
        .await
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let Some(row) = row else {
        return Ok(None);
    };

    let user_id: Option<String> = row.get(2);
    let owner_status: Option<String> = row.get(26);
    if user_id.is_some() && owner_status.as_deref() != Some("active") {
        return Ok(None);
    }

    let id: String = row.get(0);
    let key_hash: String = row.get(1);
    let status: String = row.get(3);
    let allowed_vms_raw: String = row.get(4);
    let vm_pool_id: Option<String> = row.get(5);
    let allowed_models_raw: String = row.get(6);
    let quota: f64 = row.get(7);
    let quota_used: f64 = row.get(8);
    let rate_limit_5h: f64 = row.get(9);
    let usage_5h: f64 = row.get(10);
    let window_5h_start: Option<String> = row.get(11);
    let rate_limit_1d: f64 = row.get(12);
    let usage_1d: f64 = row.get(13);
    let window_1d_start: Option<String> = row.get(14);
    let rate_limit_7d: f64 = row.get(15);
    let usage_7d: f64 = row.get(16);
    let window_7d_start: Option<String> = row.get(17);
    let max_concurrency_raw: i32 = row.get(18);
    let category: String = row.get(19);
    let group_type: String = row.get(20);
    let group_id: i64 = row.get(21);
    let expires_at: Option<String> = row.get(22);
    let quota_requests: i64 = row.get(23);
    let quota_requests_used: i64 = row.get(24);
    let rpm: i32 = row.get(25);
    let owner_role: Option<String> = row.get(27);
    let rate_multiplier: f64 = row.get(28);
    let key_owner_id: Option<String> = row
        .get::<_, Option<String>>(29)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let raw_permission_tier: String = row.get(30);
    let permission_tier = if key_owner_id.is_some() && raw_permission_tier == "platform" {
        "tenant".to_owned()
    } else {
        raw_permission_tier
    };
    let db_default_pool_id: Option<String> = row
        .get::<_, Option<String>>(31)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let pool_binding_mode: String = row.get(32);
    let allowed_endpoints_raw: String = row.get(33);
    let allowed_gemini_envs_raw: String = row.get(34);
    let api_endpoint_id: Option<String> = row
        .get::<_, Option<String>>(35)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let owner_conc_raw: i32 = row.get(36);
    let key_name: Option<CompactString> = row
        .get::<_, Option<String>>(37)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(CompactString::from);
    let key_prefix: Option<CompactString> = row
        .get::<_, Option<String>>(38)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(CompactString::from);
    let key_suffix: Option<CompactString> = row
        .get::<_, Option<String>>(39)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(CompactString::from);
    let created_at: Option<String> = row
        .get::<_, Option<String>>(40)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let last_used_at: Option<String> = row
        .get::<_, Option<String>>(41)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    // Read through `to_jsonb` so a gateway that starts before migration 036 has run
    // (blue-green / rolling mount) still authenticates and treats every key as trusted.
    let device_id_trust: String = row
        .get::<_, Option<String>>(42)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| s == "untrusted")
        .unwrap_or_else(|| "trusted".to_owned());

    let mut allowed_pool_ids: Vec<PoolId> = Vec::new();
    let mut default_binding_pool_id: Option<String> = None;
    if let Ok(pool_stmt) = client.prepare_cached(LOAD_API_KEY_POOLS_PG_SQL).await {
        if let Ok(pool_rows) = client.query(&pool_stmt, &[&id]).await {
            for pr in pool_rows {
                let pid: String = pr.get(0);
                let is_def: i32 = pr.get(1);
                if !pid.is_empty() {
                    if is_def != 0 && default_binding_pool_id.is_none() {
                        default_binding_pool_id = Some(pid.clone());
                    }
                    allowed_pool_ids.push(CompactString::from(pid));
                }
            }
        }
    }
    let effective_vm_pool_id = if group_type.trim().eq_ignore_ascii_case("gemini") {
        None
    } else {
        vm_pool_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    if allowed_pool_ids.is_empty() {
        if let Some(pid) = &effective_vm_pool_id {
            allowed_pool_ids.push(CompactString::from(pid.as_str()));
        }
    }
    let default_pool_id = db_default_pool_id
        .or(default_binding_pool_id)
        .or(effective_vm_pool_id);

    let mut candidate_pool_ids: Vec<String> = Vec::new();
    if let Some(def_pid) = &default_pool_id {
        if !def_pid.is_empty() {
            candidate_pool_ids.push(def_pid.clone());
        }
    }
    for pid in &allowed_pool_ids {
        if !pid.is_empty() && !candidate_pool_ids.iter().any(|c| c == pid.as_str()) {
            candidate_pool_ids.push(pid.to_string());
        }
    }
    let mut pool_jev_profiles = serde_json::Map::new();
    if !candidate_pool_ids.is_empty() {
        if let Ok(sp_stmt) = client
            .prepare_cached(LOAD_SCHEDULER_POOL_JEV_PROFILES_PG_SQL)
            .await
        {
            if let Ok(sp_rows) = client.query(&sp_stmt, &[&candidate_pool_ids]).await {
                for sr in sp_rows {
                    let pid: String = sr.get(0);
                    let prof: Option<String> = sr.get(1);
                    let pid_trimmed = pid.trim();
                    if let Some(norm) = prof
                        .as_deref()
                        .map(|s| s.trim().to_ascii_lowercase())
                        .filter(|s| {
                            matches!(
                                s.as_str(),
                                "inherit_global" | "enforce" | "downgrade_only" | "bypass_trusted"
                            )
                        })
                    {
                        if !pid_trimmed.is_empty() {
                            pool_jev_profiles
                                .insert(pid_trimmed.to_owned(), serde_json::Value::String(norm));
                        }
                    }
                }
            }
        }
    }
    let default_jev_profile: Option<String> = default_pool_id
        .as_deref()
        .and_then(|pid| pool_jev_profiles.get(pid))
        .and_then(|v| v.as_str())
        .map(str::to_owned);

    let tier_policy = serde_json::json!({
        "category": category,
        "group_type": group_type,
        "group_id": group_id,
        "expires_at": expires_at,
        "quota_requests": quota_requests,
        "quota_requests_used": quota_requests_used,
        "rpm": rpm,
        "owner_id": key_owner_id,
        "permission_tier": permission_tier,
        "pool_binding_mode": pool_binding_mode,
        "default_pool_id": default_pool_id,
        "jev_profile": default_jev_profile,
        "pool_jev_profiles": pool_jev_profiles,
        "api_endpoint_id": api_endpoint_id,
        "allowed_endpoints": parse_string_list(Some(&allowed_endpoints_raw)),
        "allowed_gemini_envs": parse_string_list(Some(&allowed_gemini_envs_raw)),
        "device_id_trust": device_id_trust,
    });

    let resolved_role = owner_role.unwrap_or_else(|| "user".to_string());
    let owner_max_concurrency = if user_id.is_some()
        && !resolved_role.eq_ignore_ascii_case("admin")
        && !resolved_role.eq_ignore_ascii_case("master")
        && !resolved_role.eq_ignore_ascii_case("super")
        && owner_conc_raw > 0
    {
        Some(owner_conc_raw as u32)
    } else {
        None
    };

    Ok(Some(ApiKeyAuthRecord {
        id: CompactString::from(id),
        key_hash: CompactString::from(key_hash),
        owner_id: user_id.map(CompactString::from),
        role: CompactString::from(resolved_role),
        status: CompactString::from(status),
        allowed_vms: parse_string_list(Some(&allowed_vms_raw)),
        allowed_pool_ids,
        allowed_models: parse_string_list(Some(&allowed_models_raw)),
        tier_policy: Some(tier_policy),
        rate_multiplier,
        quota_limit: positive_limit(quota),
        quota_used,
        window_5h: WindowQuotaState {
            limit: positive_limit(rate_limit_5h),
            used: usage_5h,
            window_start: window_5h_start,
        },
        window_1d: WindowQuotaState {
            limit: positive_limit(rate_limit_1d),
            used: usage_1d,
            window_start: window_1d_start,
        },
        window_7d: WindowQuotaState {
            limit: positive_limit(rate_limit_7d),
            used: usage_7d,
            window_start: window_7d_start,
        },
        max_concurrency: if max_concurrency_raw > 0 {
            Some(max_concurrency_raw as u32)
        } else {
            None
        },
        expires_at,
        quota_requests: quota_requests.max(0),
        quota_requests_used: quota_requests_used.max(0),
        rpm: rpm.max(0) as u32,
        owner_max_concurrency,
        key_name,
        key_prefix,
        key_suffix,
        created_at,
        last_used_at,
    }))
}

// 1:1 parity with `src/lib/admin/api-keys.mjs` `_applyUsageBatchToPg`, hardened with per-op
// idempotent ledger deduplication (`billing_applied_ops`) so duplicate Redis fallback/lease replay
// never double-charges PostgreSQL.
const APPLY_BILLING_OPS_PG_SQL: &str = r#"
  WITH incoming AS (
    SELECT * FROM UNNEST(
      $2::text[],
      $3::text[],
      $4::bigint[],
      $5::bigint[],
      $6::bigint[],
      $7::bigint[],
      $8::bigint[],
      $9::bigint[],
      $10::double precision[],
      $11::text[]
    ) AS t(op_id, key_id, requests, quota_requests_used, tokens_in, tokens_out, cache_read_tokens, cache_creation_tokens, cost, last_used_at)
  ),
  claimed AS (
    INSERT INTO billing_applied_ops (op_id, api_key_id, applied_at)
    SELECT i.op_id, i.key_id, $1::text
    FROM incoming i
    JOIN api_keys k ON k.id = i.key_id AND k.deleted_at IS NULL
    ORDER BY i.op_id ASC
    ON CONFLICT (op_id) DO NOTHING
    RETURNING op_id
  ),
  agg AS (
    SELECT
      i.key_id AS id,
      SUM(i.requests)::bigint AS requests,
      SUM(i.quota_requests_used)::bigint AS quota_requests_used,
      SUM(i.tokens_in)::bigint AS tokens_in,
      SUM(i.tokens_out)::bigint AS tokens_out,
      SUM(i.cache_read_tokens)::bigint AS cache_read_tokens,
      SUM(i.cache_creation_tokens)::bigint AS cache_creation_tokens,
      SUM(i.cost)::double precision AS cost,
      MAX(NULLIF(i.last_used_at, '')) AS last_used_at
    FROM incoming i
    JOIN claimed c ON c.op_id = i.op_id
    GROUP BY i.key_id
    ORDER BY i.key_id ASC
  )
  UPDATE api_keys AS k
  SET
    requests = COALESCE(k.requests, 0) + v.requests,
    quota_requests_used = COALESCE(k.quota_requests_used, 0) + v.quota_requests_used,
    tokens_in = COALESCE(k.tokens_in, 0) + v.tokens_in,
    tokens_out = COALESCE(k.tokens_out, 0) + v.tokens_out,
    cache_read_tokens = COALESCE(k.cache_read_tokens, 0) + v.cache_read_tokens,
    cache_creation_tokens = COALESCE(k.cache_creation_tokens, 0) + v.cache_creation_tokens,
    quota_used = COALESCE(k.quota_used, 0) + v.cost,
    usage_5h = CASE
      WHEN k.window_5h_start IS NULL OR k.window_5h_start = ''
        OR (EXTRACT(EPOCH FROM (($1::text)::timestamptz - NULLIF(k.window_5h_start, '')::timestamptz)) * 1000) >= 18000000
      THEN v.cost
      ELSE COALESCE(k.usage_5h, 0) + v.cost
    END,
    window_5h_start = CASE
      WHEN k.window_5h_start IS NULL OR k.window_5h_start = ''
        OR (EXTRACT(EPOCH FROM (($1::text)::timestamptz - NULLIF(k.window_5h_start, '')::timestamptz)) * 1000) >= 18000000
      THEN $1::text
      ELSE k.window_5h_start
    END,
    usage_1d = CASE
      WHEN k.window_1d_start IS NULL OR k.window_1d_start = ''
        OR (EXTRACT(EPOCH FROM (($1::text)::timestamptz - NULLIF(k.window_1d_start, '')::timestamptz)) * 1000) >= 86400000
      THEN v.cost
      ELSE COALESCE(k.usage_1d, 0) + v.cost
    END,
    window_1d_start = CASE
      WHEN k.window_1d_start IS NULL OR k.window_1d_start = ''
        OR (EXTRACT(EPOCH FROM (($1::text)::timestamptz - NULLIF(k.window_1d_start, '')::timestamptz)) * 1000) >= 86400000
      THEN $1::text
      ELSE k.window_1d_start
    END,
    usage_7d = CASE
      WHEN k.window_7d_start IS NULL OR k.window_7d_start = ''
        OR (EXTRACT(EPOCH FROM (($1::text)::timestamptz - NULLIF(k.window_7d_start, '')::timestamptz)) * 1000) >= 604800000
      THEN v.cost
      ELSE COALESCE(k.usage_7d, 0) + v.cost
    END,
    window_7d_start = CASE
      WHEN k.window_7d_start IS NULL OR k.window_7d_start = ''
        OR (EXTRACT(EPOCH FROM (($1::text)::timestamptz - NULLIF(k.window_7d_start, '')::timestamptz)) * 1000) >= 604800000
      THEN $1::text
      ELSE k.window_7d_start
    END,
    status = CASE
      WHEN k.status = 'active' AND (
        (COALESCE(k.quota, 0) > 0 AND (COALESCE(k.quota_used, 0) + v.cost) >= k.quota)
        OR (COALESCE(k.quota_requests, 0) > 0 AND (COALESCE(k.quota_requests_used, 0) + v.quota_requests_used) >= k.quota_requests)
      )
      THEN 'quota_exhausted'
      ELSE k.status
    END,
    last_used_at = CASE
      WHEN v.last_used_at IS NOT NULL AND v.last_used_at <> '' AND (k.last_used_at IS NULL OR v.last_used_at > k.last_used_at)
      THEN v.last_used_at
      ELSE COALESCE(k.last_used_at, $1::text)
    END,
    updated_at = $1::text
  FROM agg AS v
  WHERE k.id = v.id AND k.deleted_at IS NULL
  RETURNING k.id
"#;

async fn ensure_billing_ops_table_pg(
    client: &deadpool_postgres::Client,
    ready: &AtomicBool,
) -> Result<(), StoreError> {
    if ready.load(Ordering::Acquire) {
        return Ok(());
    }
    client
        .batch_execute(
            "DO $$
             BEGIN
               CREATE TABLE IF NOT EXISTS billing_applied_ops (
                 op_id TEXT PRIMARY KEY,
                 api_key_id TEXT NOT NULL,
                 applied_at TEXT NOT NULL
               );
             EXCEPTION
               WHEN duplicate_table OR unique_violation THEN NULL;
             END $$;",
        )
        .await
        .map_err(|e| StoreError::Database(e.to_string()))?;
    ready.store(true, Ordering::Release);
    Ok(())
}

async fn commit_billing_ops_pg(
    pool: &deadpool_postgres::Pool,
    ops: &[(String, AccumulatedBillingDelta)],
    now_iso_str: &str,
    strong_commit: bool,
    table_ready: &AtomicBool,
) -> Result<Vec<String>, StoreError> {
    if ops.is_empty() {
        return Ok(Vec::new());
    }
    // Deduplicate by op_id in sorted order so each op_id appears at most once in `incoming`
    // and `billing_applied_ops` row locks are acquired deterministically.
    let mut deduped: BTreeMap<String, AccumulatedBillingDelta> = BTreeMap::new();
    for (op_id, entry) in ops {
        if entry.is_empty() {
            continue;
        }
        deduped
            .entry(op_id.clone())
            .or_insert_with(|| entry.clone());
    }
    if deduped.is_empty() {
        return Ok(Vec::new());
    }

    let mut client = pool
        .get()
        .await
        .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
    ensure_billing_ops_table_pg(&client, table_ready).await?;

    let n = deduped.len();
    let mut op_ids = Vec::with_capacity(n);
    let mut ids = Vec::with_capacity(n);
    let mut requests = Vec::with_capacity(n);
    let mut quota_requests_used = Vec::with_capacity(n);
    let mut tokens_in = Vec::with_capacity(n);
    let mut tokens_out = Vec::with_capacity(n);
    let mut cache_read_tokens = Vec::with_capacity(n);
    let mut cache_creation_tokens = Vec::with_capacity(n);
    let mut costs = Vec::with_capacity(n);
    let mut last_used_ats = Vec::with_capacity(n);

    for (op_id, entry) in deduped {
        op_ids.push(op_id);
        ids.push(entry.key_id);
        requests.push(entry.requests);
        quota_requests_used.push(entry.quota_requests_used);
        tokens_in.push(entry.tokens_in);
        tokens_out.push(entry.tokens_out);
        cache_read_tokens.push(entry.cache_read_tokens);
        cache_creation_tokens.push(entry.cache_creation_tokens);
        costs.push(entry.cost_usd);
        last_used_ats.push(
            entry
                .last_used_at
                .unwrap_or_else(|| now_iso_str.to_string()),
        );
    }

    let rows = if strong_commit {
        let tx = client
            .transaction()
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        tx.batch_execute("SET LOCAL synchronous_commit = on")
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        let stmt = tx
            .prepare_cached(APPLY_BILLING_OPS_PG_SQL)
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        let rows = tx
            .query(
                &stmt,
                &[
                    &now_iso_str,
                    &op_ids,
                    &ids,
                    &requests,
                    &quota_requests_used,
                    &tokens_in,
                    &tokens_out,
                    &cache_read_tokens,
                    &cache_creation_tokens,
                    &costs,
                    &last_used_ats,
                ],
            )
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        tx.commit()
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        rows
    } else {
        let stmt = client
            .prepare_cached(APPLY_BILLING_OPS_PG_SQL)
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        client
            .query(
                &stmt,
                &[
                    &now_iso_str,
                    &op_ids,
                    &ids,
                    &requests,
                    &quota_requests_used,
                    &tokens_in,
                    &tokens_out,
                    &cache_read_tokens,
                    &cache_creation_tokens,
                    &costs,
                    &last_used_ats,
                ],
            )
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?
    };

    Ok(rows.into_iter().map(|r| r.get::<_, String>(0)).collect())
}

async fn refresh_api_keys_pg(
    pool: &deadpool_postgres::Pool,
    key_ids: &[String],
) -> AppliedBillingBatch {
    let mut refreshed = Vec::with_capacity(key_ids.len());
    let mut refresh_failed_ids = Vec::new();
    let client = match pool.get().await {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!(
                error = %err,
                "post-commit api_key pool checkout failed; billing batch already committed"
            );
            return AppliedBillingBatch {
                refreshed,
                refresh_failed_ids: key_ids.to_vec(),
            };
        }
    };
    let mut seen = std::collections::HashSet::with_capacity(key_ids.len());
    for id in key_ids {
        if !seen.insert(id.as_str()) {
            continue;
        }
        match load_api_key_pg_with_client(&client, id, true).await {
            Ok(Some(rec)) => refreshed.push(rec),
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(
                    key_id = %id,
                    error = %err,
                    "post-commit api_key refresh failed; billing batch already committed"
                );
                refresh_failed_ids.push(id.clone());
            }
        }
    }
    AppliedBillingBatch {
        refreshed,
        refresh_failed_ids,
    }
}

pub(crate) fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub(crate) fn ms_to_iso(ms: u64) -> String {
    Utc.timestamp_millis_opt(ms as i64)
        .single()
        .unwrap_or_else(Utc::now)
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub(crate) fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub(crate) fn parse_iso_to_ms(s: &str) -> Option<u64> {
    let trimmed = s.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.timestamp_millis().max(0) as u64);
    }
    if let Ok(ndt) = chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S") {
        return Some(ndt.and_utc().timestamp_millis().max(0) as u64);
    }
    if let Ok(nd) = chrono::NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        if let Some(ndt) = nd.and_hms_opt(0, 0, 0) {
            return Some(ndt.and_utc().timestamp_millis().max(0) as u64);
        }
    }
    None
}

#[cfg(test)]
mod master_panel_auth_tests {
    use super::*;
    use crate::cache::{GatewayCache, GatewayCacheConfig};
    use crate::db::build_pg_pool;
    use crate::db::test_pg::IsolatedPgSchema;

    #[tokio::test]
    async fn master_key_and_panel_session_auth_parity() {
        let dir = std::env::temp_dir().join(format!(
            "gw-auth-master-panel-{}-{}",
            std::process::id(),
            current_time_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sessions_path = dir.join("panel-sessions.json");

        let admin_tok = "kin-panel-admin-secret-token";
        let user_tok = "kin-panel-user-secret-token";
        let expired_tok = "kin-panel-expired-token";
        let now_ms = current_time_ms();
        let sessions_json = serde_json::json!({
            sha256_hex(admin_tok.as_bytes()): { "user": "alice", "role": "admin", "exp": now_ms + 3_600_000 },
            sha256_hex(user_tok.as_bytes()): { "user": "bob", "role": "user", "exp": now_ms + 3_600_000 },
            sha256_hex(expired_tok.as_bytes()): { "user": "charlie", "role": "admin", "exp": now_ms.saturating_sub(1_000) }
        });
        std::fs::write(
            &sessions_path,
            serde_json::to_string(&sessions_json).unwrap(),
        )
        .unwrap();

        let pg = IsolatedPgSchema::open("auth_mp", 4).await;
        let db = if let Some(ref schema) = pg {
            let client = schema.pool.get().await.unwrap();
            client
                .batch_execute(
                    "CREATE TABLE users (id TEXT PRIMARY KEY, username TEXT NOT NULL, role TEXT, status TEXT, concurrency INTEGER DEFAULT 0, deleted_at TEXT);
                     INSERT INTO users (id, username, role, status) VALUES ('u_alice', 'alice', 'admin', 'active');
                     INSERT INTO users (id, username, role, status) VALUES ('u_bob', 'bob', 'user', 'active');
                     CREATE TABLE groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                     CREATE TABLE api_keys (id TEXT PRIMARY KEY, name TEXT, key TEXT, key_hash TEXT, key_prefix TEXT, key_suffix TEXT, status TEXT, user_id TEXT, group_id BIGINT, max_concurrency BIGINT, quota DOUBLE PRECISION, quota_used DOUBLE PRECISION, rate_limit_5h DOUBLE PRECISION, rate_limit_1d DOUBLE PRECISION, rate_limit_7d DOUBLE PRECISION, usage_5h DOUBLE PRECISION, usage_1d DOUBLE PRECISION, usage_7d DOUBLE PRECISION, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests BIGINT, quota_requests_used BIGINT, rpm BIGINT, owner_id TEXT, permission_tier TEXT, pool_binding_mode TEXT, default_pool_id TEXT, api_endpoint_id TEXT, allowed_endpoints TEXT, allowed_gemini_envs TEXT, created_at TEXT, last_used_at TEXT);
                     CREATE TABLE api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);",
                )
                .await
                .unwrap();
            schema.db()
        } else {
            StoreDatabase::Postgres(
                build_pg_pool("postgresql://vm2api:test@127.0.0.1:1/vm2api", 2).unwrap(),
            )
        };
        let cache = Arc::new(GatewayCache::connect(GatewayCacheConfig::default()).await);
        let auth = GatewayAuthStore::new(
            db,
            cache,
            AuthStoreConfig {
                master_api_key: Some("sk-master-super-secret".to_owned()),
                panel_sessions_file: Some(sessions_path.clone()),
                panel_admin: Some(PanelAdminConfig {
                    username: "envadmin".to_owned(),
                    password_configured: false,
                }),
                ..AuthStoreConfig::default()
            },
        );

        // 1) Master key constant-time verification (synthetic, zero DB hit)
        let master = auth
            .authenticate_api_key("sk-master-super-secret")
            .await
            .unwrap()
            .expect("master key must authenticate");
        assert_eq!(master.id.as_str(), MASTER_API_KEY_ID);
        assert_eq!(master.role.as_str(), "master");
        assert_eq!(master.status.as_str(), "active");

        // 2) Pure offline checks: legacy file dual-read + F01 resolve_active_panel_session_subject
        let alice_entry = auth
            .lookup_legacy_panel_session_file(&sha256_hex(admin_tok.as_bytes()), now_ms)
            .expect("legacy file lookup must load active hashed entry");
        assert_eq!(alice_entry.user, "alice");
        assert!(
            auth.lookup_legacy_panel_session_file(&sha256_hex(expired_tok.as_bytes()), now_ms)
                .is_none()
        );
        let no_env_admin = PanelAdminConfig {
            username: "admin".to_owned(),
            password_configured: false,
        };
        let live_env_admin = PanelAdminConfig {
            username: "admin".to_owned(),
            password_configured: true,
        };
        // Deleted user (rec=None) fails closed unless matching live env-admin without bound id.
        assert!(
            resolve_active_panel_session_subject(&alice_entry, None, &live_env_admin).is_none()
        );
        let env_entry = PanelSessionEntry {
            user: "admin".to_owned(),
            role: Some("admin".to_owned()),
            user_id: None,
            buyer: None,
            exp: (now_ms + 60_000) as f64,
        };
        assert!(resolve_active_panel_session_subject(&env_entry, None, &no_env_admin).is_none());
        assert_eq!(
            resolve_active_panel_session_subject(&env_entry, None, &live_env_admin),
            Some(ResolvedPanelSubject {
                user: "admin".to_owned(),
                role: "admin".to_owned(),
            })
        );
        // Bound user_id blocks env-admin fallback AND blocks recreated user with different id.
        let bound_env = PanelSessionEntry {
            user_id: Some(serde_json::json!("u_old")),
            ..env_entry.clone()
        };
        assert!(resolve_active_panel_session_subject(&bound_env, None, &live_env_admin).is_none());
        let recreated = PanelUserRow {
            id: "u_new".to_owned(),
            role: Some("admin".to_owned()),
            status: Some("active".to_owned()),
        };
        assert!(
            resolve_active_panel_session_subject(&bound_env, Some(&recreated), &live_env_admin)
                .is_none()
        );
        // Disabled DB user is rejected even when username matches configured env-admin.
        let disabled_admin = PanelUserRow {
            id: "u_admin".to_owned(),
            role: Some("admin".to_owned()),
            status: Some("disabled".to_owned()),
        };
        assert!(
            resolve_active_panel_session_subject(
                &env_entry,
                Some(&disabled_admin),
                &live_env_admin
            )
            .is_none()
        );
        // Authoritative DB role overrides stale session role (demoted admin -> user).
        let demoted = PanelUserRow {
            id: "u_alice".to_owned(),
            role: Some("user".to_owned()),
            status: Some("active".to_owned()),
        };
        assert_eq!(
            resolve_active_panel_session_subject(&alice_entry, Some(&demoted), &no_env_admin),
            Some(ResolvedPanelSubject {
                user: "alice".to_owned(),
                role: "user".to_owned(),
            })
        );
        // buyer.id acts as bound_id when user_id is absent.
        let buyer_entry = PanelSessionEntry {
            user: "bob".to_owned(),
            role: Some("user".to_owned()),
            user_id: None,
            buyer: Some(serde_json::json!({ "id": "u_bob_old" })),
            exp: (now_ms + 60_000) as f64,
        };
        let bob_recreated = PanelUserRow {
            id: "u_bob_new".to_owned(),
            role: Some("user".to_owned()),
            status: Some("active".to_owned()),
        };
        assert!(
            resolve_active_panel_session_subject(&buyer_entry, Some(&bob_recreated), &no_env_admin)
                .is_none()
        );

        // 3) Full async authenticate_api_key against live PG (when TEST_PG_URL is set)
        if pg.is_some() {
            let panel_admin = auth
                .authenticate_api_key(admin_tok)
                .await
                .unwrap()
                .expect("admin panel token must authenticate");
            assert_eq!(panel_admin.id.as_str(), "__panel:alice__");
            assert_eq!(panel_admin.role.as_str(), "master");
            assert_eq!(panel_admin.owner_id.as_deref(), Some("alice"));

            let panel_user = auth
                .authenticate_api_key(user_tok)
                .await
                .unwrap()
                .expect("user panel token must authenticate");
            assert_eq!(panel_user.id.as_str(), "__panel:bob__");
            assert_eq!(panel_user.role.as_str(), "panel_user");

            assert!(
                auth.verify_panel_session(expired_tok, now_ms)
                    .await
                    .is_none()
            );
            assert!(
                auth.authenticate_api_key("sk-wrong-key")
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                auth.authenticate_api_key(expired_tok)
                    .await
                    .unwrap()
                    .is_none()
            );

            auth.record_billing_delta(BillingDelta {
                api_key_id: panel_admin.id.clone(),
                requests: 1,
                cost_usd: 1.0,
                ..BillingDelta::default()
            })
            .await
            .unwrap();
        }

        // 4) Synthetic keys must never enqueue billing deltas into api_keys table
        auth.record_billing_delta(BillingDelta {
            api_key_id: master.id.clone(),
            requests: 1,
            cost_usd: 1.0,
            ..BillingDelta::default()
        })
        .await
        .unwrap();
        assert_eq!(auth.pending_billing_count(), 0);

        if let Some(schema) = pg {
            schema.cleanup().await;
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod atomic_window_tests {
    use super::*;
    use crate::cache::GatewayCacheConfig;
    use crate::db::build_pg_pool;
    use crate::db::test_pg::IsolatedPgSchema;
    use crate::traits::AuthStore;

    #[tokio::test]
    async fn redisless_dual_process_concurrent_pg_billing_preserves_every_cent_and_rolls_windows_atomically()
     {
        let Some(pg) = IsolatedPgSchema::open("auth_atomic", 8).await else {
            return;
        };
        {
            let client = pg.pool.get().await.unwrap();
            client
                .batch_execute(
                    "CREATE TABLE users (id TEXT PRIMARY KEY, role TEXT, status TEXT, concurrency INTEGER DEFAULT 0, deleted_at TEXT);
                     CREATE TABLE groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                     CREATE TABLE api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);
                     CREATE TABLE api_keys (
                        id TEXT PRIMARY KEY,
                        name TEXT,
                        key_hash TEXT,
                        key_prefix TEXT,
                        key_suffix TEXT,
                        user_id TEXT,
                        status TEXT DEFAULT 'active',
                        allowed_vms TEXT DEFAULT '[]',
                        vm_pool_id TEXT,
                        allowed_models TEXT DEFAULT '[]',
                        quota DOUBLE PRECISION DEFAULT 0,
                        quota_used DOUBLE PRECISION DEFAULT 0,
                        rate_limit_5h DOUBLE PRECISION DEFAULT 0,
                        usage_5h DOUBLE PRECISION DEFAULT 0,
                        window_5h_start TEXT,
                        rate_limit_1d DOUBLE PRECISION DEFAULT 0,
                        usage_1d DOUBLE PRECISION DEFAULT 0,
                        window_1d_start TEXT,
                        rate_limit_7d DOUBLE PRECISION DEFAULT 0,
                        usage_7d DOUBLE PRECISION DEFAULT 0,
                        window_7d_start TEXT,
                        max_concurrency BIGINT DEFAULT 0,
                        category TEXT DEFAULT 'oauth',
                        group_type TEXT DEFAULT 'all',
                        group_id BIGINT,
                        expires_at TEXT,
                        quota_requests BIGINT DEFAULT 0,
                        quota_requests_used BIGINT DEFAULT 0,
                        requests BIGINT DEFAULT 0,
                        tokens_in BIGINT DEFAULT 0,
                        tokens_out BIGINT DEFAULT 0,
                        cache_read_tokens BIGINT DEFAULT 0,
                        cache_creation_tokens BIGINT DEFAULT 0,
                        rpm BIGINT DEFAULT 0,
                        owner_id TEXT,
                        permission_tier TEXT,
                        pool_binding_mode TEXT,
                        default_pool_id TEXT,
                        api_endpoint_id TEXT,
                        allowed_endpoints TEXT,
                        allowed_gemini_envs TEXT,
                        created_at TEXT,
                        last_used_at TEXT,
                        updated_at TEXT,
                        deleted_at TEXT
                    );
                    INSERT INTO api_keys (id, key_hash, status, quota)
                    VALUES ('k-race-1', 'hash-race-1', 'active', 100.0);",
                )
                .await
                .unwrap();
        }

        // Two completely independent GatewayAuthStore instances without Redis (simulating Rust + sibling writer)
        let db_a = pg.db();
        let pool_b = build_pg_pool(&pg.url, 8).unwrap();
        let db_b = StoreDatabase::Postgres(pool_b.clone());
        let store_a = GatewayAuthStore::new(
            db_a.clone(),
            Arc::new(GatewayCache::new(GatewayCacheConfig::default())),
            AuthStoreConfig {
                write_behind_enabled: false,
                ..AuthStoreConfig::default()
            },
        );
        let store_b = GatewayAuthStore::new(
            db_b,
            Arc::new(GatewayCache::new(GatewayCacheConfig::default())),
            AuthStoreConfig {
                write_behind_enabled: false,
                ..AuthStoreConfig::default()
            },
        );

        let base_ms: u64 = 1_796_601_600_000; // 2026-12-07T00:00:00.000Z
        let mut handles = Vec::new();
        for i in 0..40u64 {
            let st = if i % 2 == 0 {
                Arc::clone(&store_a)
            } else {
                Arc::clone(&store_b)
            };
            handles.push(tokio::spawn(async move {
                st.record_billing_delta(BillingDelta {
                    api_key_id: CompactString::const_new("k-race-1"),
                    requests: 1,
                    tokens_in: 100,
                    tokens_out: 50,
                    cache_read: 20,
                    cache_write: 10,
                    cost_usd: 0.25,
                    now_ms: base_ms + (i * 10),
                    force_sync_flush: true,
                })
                .await
                .unwrap();
            }));
        }
        for h in handles {
            h.await.unwrap();
        }

        // Verify 40 concurrent dual-instance writes produced ZERO lost updates!
        let check_row = |pool: deadpool_postgres::Pool| async move {
            let client = pool.get().await.unwrap();
            let r = client
                .query_one(
                    "SELECT requests, quota_requests_used, tokens_in, tokens_out,
                            quota_used, usage_5h, window_5h_start, usage_1d, usage_7d
                     FROM api_keys WHERE id = 'k-race-1'",
                    &[],
                )
                .await
                .unwrap();
            (
                r.get::<_, i64>(0),
                r.get::<_, i64>(1),
                r.get::<_, i64>(2),
                r.get::<_, i64>(3),
                r.get::<_, f64>(4),
                r.get::<_, f64>(5),
                r.get::<_, Option<String>>(6),
                r.get::<_, f64>(7),
                r.get::<_, f64>(8),
            )
        };

        let (reqs, q_reqs, t_in, t_out, q_used, u5h, w5_start, u1d, u7d) =
            check_row(pg.pool.clone()).await;
        assert_eq!(reqs, 40);
        assert_eq!(q_reqs, 40);
        assert_eq!(t_in, 4_000);
        assert_eq!(t_out, 2_000);
        assert!((q_used - 10.0).abs() < 1e-9);
        assert!((u5h - 10.0).abs() < 1e-9);
        assert!((u1d - 10.0).abs() < 1e-9);
        assert!((u7d - 10.0).abs() < 1e-9);
        let initial_w5_ms = parse_iso_to_ms(w5_start.as_deref().unwrap()).unwrap();

        // 1ms BEFORE 5h window expiry -> still accumulates into `usage_5h`!
        let before_5h_iso = ms_to_iso(initial_w5_ms + WINDOW_5H_MS - 1);
        let tbl_ready_before = AtomicBool::new(false);
        commit_billing_ops_pg(
            &pg.pool,
            &[(
                "op-before-5h-1".to_string(),
                AccumulatedBillingDelta {
                    key_id: "k-race-1".to_string(),
                    requests: 1,
                    quota_requests_used: 1,
                    cost_usd: 1.5,
                    last_used_at: Some(before_5h_iso.clone()),
                    ..Default::default()
                },
            )],
            &before_5h_iso,
            true,
            &tbl_ready_before,
        )
        .await
        .unwrap();
        let (_, _, _, _, _, u5h_before, w5_before, u1d_before, _) =
            check_row(pg.pool.clone()).await;
        assert!((u5h_before - 11.5).abs() < 1e-9);
        assert_eq!(w5_before, w5_start);
        assert!((u1d_before - 11.5).abs() < 1e-9);

        // Exact 5h boundary (`+18_000_000 ms`) -> `usage_5h` resets to `2.0`, while `usage_1d` & `usage_7d` accumulate to `13.5`!
        let at_5h_iso = ms_to_iso(initial_w5_ms + WINDOW_5H_MS);
        let at_5h_expected = at_5h_iso.clone();
        let tbl_ready = AtomicBool::new(false);
        commit_billing_ops_pg(
            &pg.pool,
            &[(
                "op-5h-boundary-1".to_string(),
                AccumulatedBillingDelta {
                    key_id: "k-race-1".to_string(),
                    requests: 1,
                    quota_requests_used: 1,
                    cost_usd: 2.0,
                    last_used_at: Some(at_5h_iso.clone()),
                    ..Default::default()
                },
            )],
            &at_5h_iso,
            true,
            &tbl_ready,
        )
        .await
        .unwrap();
        let (_, _, _, _, q_after, u5h_after, w5_after, u1d_after, u7d_after) =
            check_row(pg.pool.clone()).await;
        assert!((q_after - 13.5).abs() < 1e-9);
        assert!((u5h_after - 2.0).abs() < 1e-9);
        assert_eq!(w5_after.as_deref(), Some(at_5h_expected.as_str()));
        assert!((u1d_after - 13.5).abs() < 1e-9);
        assert!((u7d_after - 13.5).abs() < 1e-9);

        pool_b.close();
        pg.cleanup().await;
    }

    #[tokio::test]
    async fn p2_key_gate_expires_requests_rpm_and_user_concurrency_parity() {
        let Some(pg) = IsolatedPgSchema::open("auth_p2_gate", 8).await else {
            return;
        };
        let base_ms: u64 = 1_800_000_000_000;
        let past_iso = ms_to_iso(base_ms - 1_000);
        let future_iso = ms_to_iso(base_ms + 3_600_000);

        {
            let client = pg.pool.get().await.unwrap();
            client
                .batch_execute(
                    "CREATE TABLE IF NOT EXISTS users (id TEXT PRIMARY KEY, role TEXT, status TEXT, concurrency INTEGER DEFAULT 5, deleted_at TEXT);
                     CREATE TABLE IF NOT EXISTS groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                     CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY, name TEXT, key TEXT, key_hash TEXT, key_prefix TEXT, key_suffix TEXT, status TEXT, user_id TEXT, group_id BIGINT, max_concurrency INTEGER, quota DOUBLE PRECISION, quota_used DOUBLE PRECISION, rate_limit_5h DOUBLE PRECISION, rate_limit_1d DOUBLE PRECISION, rate_limit_7d DOUBLE PRECISION, usage_5h DOUBLE PRECISION, usage_1d DOUBLE PRECISION, usage_7d DOUBLE PRECISION, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests BIGINT, quota_requests_used BIGINT, rpm INTEGER, requests BIGINT DEFAULT 0, tokens_in BIGINT DEFAULT 0, tokens_out BIGINT DEFAULT 0, cache_read_tokens BIGINT DEFAULT 0, cache_creation_tokens BIGINT DEFAULT 0, owner_id TEXT, permission_tier TEXT, pool_binding_mode TEXT, default_pool_id TEXT, api_endpoint_id TEXT, allowed_endpoints TEXT, allowed_gemini_envs TEXT, created_at TEXT, updated_at TEXT, last_used_at TEXT);
                     CREATE TABLE IF NOT EXISTS api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);
                     INSERT INTO users (id, role, status, concurrency) VALUES ('u_tenant', 'user', 'active', 1), ('u_admin', 'admin', 'active', 1);",
                )
                .await
                .unwrap();
            let secret = resolve_api_key_hash_secret(None);
            let h_exp = hmac_sha256_hex(secret.as_bytes(), b"sk-p2-expired");
            let h_req = hmac_sha256_hex(secret.as_bytes(), b"sk-p2-req");
            let h_u2 = hmac_sha256_hex(secret.as_bytes(), b"sk-p2-user2");
            let h_adm = hmac_sha256_hex(secret.as_bytes(), b"sk-p2-admin");
            client
                .execute(
                    "INSERT INTO api_keys (id, name, key_hash, key_prefix, key_suffix, status, user_id, group_id, max_concurrency, expires_at, quota_requests, quota_requests_used, rpm)
                     VALUES ($1, 'exp-key', $2, 'sk-vm-aa', '1111', 'active', 'u_tenant', 1, 4, $3, 0, 0, 0),
                            ($4, 'req-key', $5, 'sk-vm-bb', '2222', 'active', 'u_tenant', 1, 4, $6, 2, 1, 2),
                            ($7, 'user2-key', $8, 'sk-vm-cc', '3333', 'active', 'u_tenant', 1, 4, NULL, 0, 0, 0),
                            ($9, 'admin-key', $10, 'sk-vm-dd', '4444', 'active', 'u_admin', 1, 4, NULL, 0, 0, 0)",
                    &[
                        &"ak_exp", &h_exp, &past_iso,
                        &"ak_req", &h_req, &future_iso,
                        &"ak_u2", &h_u2,
                        &"ak_adm", &h_adm,
                    ],
                )
                .await
                .unwrap();
        }

        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let auth = GatewayAuthStore::new(pg.db(), cache, AuthStoreConfig::default());

        // 1. Expired key check
        let rec_exp = auth
            .authenticate_api_key("sk-p2-expired")
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            check_api_key_quota(&rec_exp, base_ms),
            QuotaCheckVerdict::Expired { .. }
        ));
        assert_eq!(rec_exp.effective_owner_max_concurrency(), 1);
        assert_eq!(rec_exp.key_prefix.as_deref(), Some("sk-vm-aa"));

        // 2. Admin owner is never capped by `users.concurrency`
        let rec_adm = auth
            .authenticate_api_key("sk-p2-admin")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rec_adm.effective_owner_max_concurrency(), 0);

        // 3. Request quota tracking & cap hit flip to `quota_exhausted`
        let rec_req = auth
            .authenticate_api_key("sk-p2-req")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            check_api_key_quota(&rec_req, base_ms),
            QuotaCheckVerdict::Allowed
        );
        assert_eq!(rec_req.effective_rpm(), 2);
        auth.record_billing_delta(BillingDelta {
            api_key_id: CompactString::const_new("ak_req"),
            requests: 1,
            cost_usd: 0.0,
            now_ms: base_ms,
            force_sync_flush: false,
            ..Default::default()
        })
        .await
        .unwrap();
        let rec_req_after = auth
            .authenticate_api_key("sk-p2-req")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rec_req_after.status.as_str(), "quota_exhausted");
        assert!(matches!(
            check_api_key_quota(&rec_req_after, base_ms),
            QuotaCheckVerdict::RequestsQuotaExhausted { limit: 2, used: 2 }
        ));

        // 4. RPM sliding/minute bucket check without inflating rejected counter
        let r1 = auth.check_and_incr_rpm("ak_req", 2, base_ms).await.unwrap();
        assert!(r1.allowed && r1.current == 1);
        let r2 = auth
            .check_and_incr_rpm("ak_req", 2, base_ms + 1_000)
            .await
            .unwrap();
        assert!(r2.allowed && r2.current == 2);
        let r3 = auth
            .check_and_incr_rpm("ak_req", 2, base_ms + 2_000)
            .await
            .unwrap();
        assert!(!r3.allowed && r3.current == 2 && r3.retry_after_sec >= 1);
        assert_eq!(auth.peek_rpm_count("ak_req", base_ms + 2_000).await, 2);
        let peek_full = auth
            .check_rpm_peek("ak_req", 2, base_ms + 2_000)
            .await
            .unwrap();
        assert!(!peek_full.allowed && peek_full.current == 2 && peek_full.retry_after_sec >= 1);
        auth.rollback_rpm("ak_req", r2.reset_at_ms).await;
        let peek_after_rb = auth
            .check_rpm_peek("ak_req", 2, base_ms + 2_000)
            .await
            .unwrap();
        assert!(peek_after_rb.allowed && peek_after_rb.current == 1);
        assert_eq!(auth.peek_rpm_count("ak_req", base_ms + 2_000).await, 1);
        let r4 = auth
            .check_and_incr_rpm("ak_req", 2, base_ms + 60_000)
            .await
            .unwrap();
        assert!(r4.allowed && r4.current == 1);

        // 5. User concurrency cap shared across two keys + key-slot rollback on user-cap hit
        let p1 = auth
            .acquire_key_and_user_concurrency("ak_req", 4, Some("u_tenant"), 1)
            .await
            .unwrap();
        let err = auth
            .acquire_key_and_user_concurrency("ak_u2", 4, Some("u_tenant"), 1)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            StoreError::UserConcurrencyLimitExceeded { max: 1, .. }
        ));
        assert_eq!(
            auth.active_concurrency_counts("ak_u2", Some("u_tenant"))
                .await,
            (0, 1)
        );
        drop(p1);
        let _p2 = auth
            .acquire_key_and_user_concurrency("ak_u2", 4, Some("u_tenant"), 1)
            .await
            .unwrap();

        pg.cleanup().await;
    }

    #[tokio::test]
    async fn p2_key_usage_periods_and_recent_requests_cursor_pagination_parity() {
        let Some(pg) = IsolatedPgSchema::open("auth_p2_self", 4).await else {
            return;
        };
        {
            let client = pg.pool.get().await.unwrap();
            client
                .batch_execute(
                    r#"
                    CREATE TABLE usage_logs (
                      id TEXT PRIMARY KEY,
                      request_id TEXT,
                      created_at TEXT NOT NULL,
                      model TEXT,
                      requested_model TEXT,
                      upstream_model TEXT,
                      status BIGINT,
                      error_code TEXT,
                      api_key_id TEXT,
                      input_tokens BIGINT DEFAULT 0,
                      output_tokens BIGINT DEFAULT 0,
                      cache_read_tokens BIGINT DEFAULT 0,
                      cache_creation_tokens BIGINT DEFAULT 0,
                      actual_cost DOUBLE PRECISION,
                      duration_ms BIGINT
                    );
                    INSERT INTO usage_logs (id, request_id, created_at, model, requested_model, status, error_code, api_key_id, input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, actual_cost, duration_ms)
                    VALUES
                      ('log-1', 'req-1', '2026-12-01T10:00:00.000Z', 'claude-sonnet-4-5', 'claude-sonnet-4-5', 200, NULL, 'ak_1', 100, 50, 0, 0, 0.01, 120),
                      ('log-2', 'req-2', '2026-12-07T08:00:00.000Z', NULL, 'claude-opus-4-6', 200, NULL, 'ak_1', 200, 100, 50, 10, 0.05, 250),
                      ('log-3', 'req-3', '2026-12-07T09:00:00.000Z', 'claude-sonnet-4-5', 'claude-sonnet-4-5', 429, 'rate_limited', 'ak_1', 10, 0, 0, 0, 0.0, 15);
                    "#,
                )
                .await
                .unwrap();
        }

        let cache = Arc::new(GatewayCache::connect(GatewayCacheConfig::default()).await);
        let auth = GatewayAuthStore::new(pg.db(), cache, AuthStoreConfig::default());
        let periods = vec![
            KeyUsagePeriodSpec {
                name: "today".to_owned(),
                since: "2026-12-07T00:00:00.000Z".to_owned(),
            },
            KeyUsagePeriodSpec {
                name: "30d".to_owned(),
                since: "2026-11-08T00:00:00.000Z".to_owned(),
            },
        ];
        let buckets = auth.key_usage_periods("ak_1", &periods).await.unwrap();
        assert_eq!(buckets["today"].requests, 2);
        assert_eq!(buckets["today"].total_tokens, 370);
        assert_eq!(buckets["30d"].requests, 3);
        assert_eq!(
            buckets["30d"].models[0].model.as_deref(),
            Some("claude-opus-4-6")
        );

        let page1 = auth.key_recent_requests("ak_1", 2, None).await.unwrap();
        assert!(page1.has_more);
        assert_eq!(page1.items.len(), 2);
        assert_eq!(page1.items[0].id, "log-3");
        assert_eq!(page1.items[1].id, "log-2");
        assert_eq!(page1.items[1].model.as_deref(), Some("claude-opus-4-6"));

        let page2 = auth
            .key_recent_requests("ak_1", 2, page1.next.as_ref())
            .await
            .unwrap();
        assert!(!page2.has_more);
        assert_eq!(page2.items.len(), 1);
        assert_eq!(page2.items[0].id, "log-1");

        pg.cleanup().await;
    }

    #[tokio::test]
    async fn local_rpm_peek_does_not_burn_slots_and_rollback_restores_exact_bucket() {
        let pool = build_pg_pool("postgresql://vm2api:test@127.0.0.1:1/vm2api", 2).unwrap();
        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let auth = GatewayAuthStore::new(
            crate::db::StoreDatabase::Postgres(pool),
            cache,
            AuthStoreConfig::default(),
        );
        let base_ms: u64 = 1_800_000_000_000;

        for offset in [0_u64, 1_000, 2_000] {
            let peek = auth
                .check_rpm_peek("ak_local_1", 1, base_ms + offset)
                .await
                .unwrap();
            assert!(peek.allowed && peek.current == 0);
        }
        assert_eq!(auth.peek_rpm_count("ak_local_1", base_ms + 2_000).await, 0);

        let acq = auth
            .check_and_incr_rpm("ak_local_1", 1, base_ms + 59_000)
            .await
            .unwrap();
        assert!(acq.allowed && acq.current == 1);
        let blocked = auth
            .check_rpm_peek("ak_local_1", 1, base_ms + 59_500)
            .await
            .unwrap();
        assert!(!blocked.allowed && blocked.current == 1 && blocked.retry_after_sec >= 1);

        // Rollback via `reset_at_ms` targets the exact bucket even if called after minute rollover.
        auth.rollback_rpm("ak_local_1", acq.reset_at_ms).await;
        assert_eq!(auth.peek_rpm_count("ak_local_1", base_ms + 59_500).await, 0);
        let re_peek = auth
            .check_rpm_peek("ak_local_1", 1, base_ms + 59_500)
            .await
            .unwrap();
        assert!(re_peek.allowed && re_peek.current == 0);
    }

    #[tokio::test]
    async fn stage_billing_overlay_exposes_cap_hit_before_async_db_flush_without_double_counting() {
        let Some(pg) = IsolatedPgSchema::open("auth_stage_overlay", 4).await else {
            return;
        };
        let base_ms: u64 = 1_800_000_000_000;
        {
            let client = pg.pool.get().await.unwrap();
            client
                .batch_execute(
                    "CREATE TABLE IF NOT EXISTS users (id TEXT PRIMARY KEY, role TEXT, status TEXT, concurrency INTEGER DEFAULT 5, deleted_at TEXT);
                     CREATE TABLE IF NOT EXISTS groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                     CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY, name TEXT, key TEXT, key_hash TEXT, key_prefix TEXT, key_suffix TEXT, status TEXT, user_id TEXT, group_id BIGINT, max_concurrency INTEGER, quota DOUBLE PRECISION, quota_used DOUBLE PRECISION, rate_limit_5h DOUBLE PRECISION, rate_limit_1d DOUBLE PRECISION, rate_limit_7d DOUBLE PRECISION, usage_5h DOUBLE PRECISION, usage_1d DOUBLE PRECISION, usage_7d DOUBLE PRECISION, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests BIGINT, quota_requests_used BIGINT, rpm INTEGER, requests BIGINT DEFAULT 0, tokens_in BIGINT DEFAULT 0, tokens_out BIGINT DEFAULT 0, cache_read_tokens BIGINT DEFAULT 0, cache_creation_tokens BIGINT DEFAULT 0, owner_id TEXT, permission_tier TEXT, pool_binding_mode TEXT, default_pool_id TEXT, api_endpoint_id TEXT, allowed_endpoints TEXT, allowed_gemini_envs TEXT, created_at TEXT, updated_at TEXT, last_used_at TEXT);
                     CREATE TABLE IF NOT EXISTS api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);
                     INSERT INTO users (id, role, status, concurrency) VALUES ('u_stage', 'user', 'active', 5);
                     INSERT INTO groups (id, rate_multiplier) VALUES (1, 1.0);",
                )
                .await
                .unwrap();
            let secret = resolve_api_key_hash_secret(None);
            let h = hmac_sha256_hex(secret.as_bytes(), b"sk-stage-cap-test");
            client
                .execute(
                    "INSERT INTO api_keys (id, name, key_hash, key_prefix, key_suffix, status, user_id, group_id, max_concurrency, quota, quota_used, quota_requests, quota_requests_used, rpm)
                     VALUES ('ak_stage', 'stage-key', $1, 'sk-vm-st', '1111', 'active', 'u_stage', 1, 1, 10.0, 0.0, 1, 0, 0)",
                    &[&h],
                )
                .await
                .unwrap();
        }

        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let auth = GatewayAuthStore::new(pg.db(), cache, AuthStoreConfig::default());

        let initial = auth
            .authenticate_api_key("sk-stage-cap-test")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(initial.status.as_str(), "active");
        assert_eq!(initial.effective_quota_requests_used(), 0);

        let delta = BillingDelta {
            api_key_id: CompactString::const_new("ak_stage"),
            requests: 1,
            tokens_in: 40,
            tokens_out: 10,
            cost_usd: 1.25,
            now_ms: base_ms,
            force_sync_flush: true,
            ..Default::default()
        };
        assert!(auth.stage_billing_overlay(&delta));

        // Immediately visible BEFORE async DB persistence finishes!
        let staged_view = auth
            .authenticate_api_key("sk-stage-cap-test")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(staged_view.effective_quota_requests_used(), 1);
        assert!((staged_view.quota_used - 1.25).abs() < 1e-9);
        assert_eq!(staged_view.status.as_str(), "quota_exhausted");

        // Persisting with `already_staged == true` must flush once to DB and clear overlay with ZERO double count!
        auth.record_billing_delta_with_stage(delta, true)
            .await
            .unwrap();
        assert!(auth.pending_overlay.get("ak_stage").is_none());

        let flushed_view = auth
            .authenticate_api_key("sk-stage-cap-test")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(flushed_view.effective_quota_requests_used(), 1);
        assert!((flushed_view.quota_used - 1.25).abs() < 1e-9);
        assert_eq!(flushed_view.status.as_str(), "quota_exhausted");

        pg.cleanup().await;
    }

    #[tokio::test]
    async fn subtract_local_overlay_preserves_concurrently_merged_delta_atomically() {
        let pool = build_pg_pool("postgresql://vm2api:test@127.0.0.1:1/vm2api", 2).unwrap();
        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let auth = GatewayAuthStore::new(
            crate::db::StoreDatabase::Postgres(pool),
            cache,
            AuthStoreConfig::default(),
        );
        let base_ms: u64 = 1_800_000_000_000;

        let delta1 = BillingDelta {
            api_key_id: CompactString::const_new("ak_atomic_overlay"),
            requests: 1,
            tokens_in: 100,
            tokens_out: 20,
            cost_usd: 1.5,
            now_ms: base_ms,
            ..Default::default()
        };
        let delta2 = BillingDelta {
            api_key_id: CompactString::const_new("ak_atomic_overlay"),
            requests: 2,
            tokens_in: 50,
            tokens_out: 10,
            cost_usd: 0.75,
            now_ms: base_ms + 1_000,
            ..Default::default()
        };
        assert!(auth.stage_billing_overlay(&delta1));
        let op1_id = {
            let map = auth.pending_overlay.get("ak_atomic_overlay").unwrap();
            assert_eq!(map.len(), 1);
            map.keys().next().unwrap().clone()
        };
        assert!(auth.stage_billing_overlay(&delta2));
        let op2_id = {
            let map = auth.pending_overlay.get("ak_atomic_overlay").unwrap();
            assert_eq!(map.len(), 2);
            map.keys().find(|k| *k != &op1_id).unwrap().clone()
        };

        let acc1 = AccumulatedBillingDelta::from_billing_delta(&delta1);
        auth.retire_local_overlay_ops(&[(op1_id, acc1)]).await;

        {
            let map = auth
                .pending_overlay
                .get("ak_atomic_overlay")
                .expect("second concurrently staged op must survive retirement of op1");
            assert_eq!(map.len(), 1);
            let remaining = map.get(&op2_id).unwrap();
            assert_eq!(remaining.delta.requests, 2);
            assert_eq!(remaining.delta.quota_requests_used, 2);
            assert_eq!(remaining.delta.tokens_in, 50);
            assert_eq!(remaining.delta.tokens_out, 10);
            assert!((remaining.delta.cost_usd - 0.75).abs() < 1e-9);
        }

        let acc2 = AccumulatedBillingDelta::from_billing_delta(&delta2);
        auth.retire_local_overlay_ops(&[(op2_id, acc2)]).await;
        assert!(auth.pending_overlay.get("ak_atomic_overlay").is_none());
    }

    #[tokio::test]
    async fn stage_billing_overlay_drained_on_shutdown_without_double_charge_when_record_runs_later()
     {
        let Some(pg) = IsolatedPgSchema::open("auth_stage_drain", 4).await else {
            return;
        };
        let base_ms: u64 = 1_800_000_000_000;
        {
            let client = pg.pool.get().await.unwrap();
            client
                .batch_execute(
                    "CREATE TABLE IF NOT EXISTS users (id TEXT PRIMARY KEY, role TEXT, status TEXT, concurrency INTEGER DEFAULT 5, deleted_at TEXT);
                     CREATE TABLE IF NOT EXISTS groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                     CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY, name TEXT, key TEXT, key_hash TEXT, key_prefix TEXT, key_suffix TEXT, status TEXT, user_id TEXT, group_id BIGINT, max_concurrency INTEGER, quota DOUBLE PRECISION, quota_used DOUBLE PRECISION, rate_limit_5h DOUBLE PRECISION, rate_limit_1d DOUBLE PRECISION, rate_limit_7d DOUBLE PRECISION, usage_5h DOUBLE PRECISION, usage_1d DOUBLE PRECISION, usage_7d DOUBLE PRECISION, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests BIGINT, quota_requests_used BIGINT, rpm INTEGER, requests BIGINT DEFAULT 0, tokens_in BIGINT DEFAULT 0, tokens_out BIGINT DEFAULT 0, cache_read_tokens BIGINT DEFAULT 0, cache_creation_tokens BIGINT DEFAULT 0, owner_id TEXT, permission_tier TEXT, pool_binding_mode TEXT, default_pool_id TEXT, api_endpoint_id TEXT, allowed_endpoints TEXT, allowed_gemini_envs TEXT, created_at TEXT, updated_at TEXT, last_used_at TEXT);
                     CREATE TABLE IF NOT EXISTS api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);
                     INSERT INTO users (id, role, status, concurrency) VALUES ('u_drain', 'user', 'active', 5);
                     INSERT INTO groups (id, rate_multiplier) VALUES (1, 1.0);",
                )
                .await
                .unwrap();
            let secret = resolve_api_key_hash_secret(None);
            let h = hmac_sha256_hex(secret.as_bytes(), b"sk-stage-drain-test");
            client
                .execute(
                    "INSERT INTO api_keys (id, name, key_hash, key_prefix, key_suffix, status, user_id, group_id, max_concurrency, quota, quota_used, quota_requests, quota_requests_used, rpm)
                     VALUES ('ak_drain', 'drain-key', $1, 'sk-vm-dr', '2222', 'active', 'u_drain', 1, 1, 10.0, 0.0, 5, 0, 0)",
                    &[&h],
                )
                .await
                .unwrap();
        }

        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let auth = GatewayAuthStore::new(pg.db(), cache, AuthStoreConfig::default());

        let delta = BillingDelta {
            api_key_id: CompactString::const_new("ak_drain"),
            requests: 1,
            tokens_in: 40,
            tokens_out: 10,
            cost_usd: 1.25,
            now_ms: base_ms,
            force_sync_flush: false,
            ..Default::default()
        };
        assert!(auth.stage_billing_overlay(&delta));
        assert_eq!(auth.pending_local_dirty_count(), 1);

        // Simulate shutdown drain running BEFORE delayed `record_billing_delta_with_stage` starts.
        let drained = auth
            .drain_billing_with_timeout(Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(drained, 1);
        assert_eq!(auth.pending_local_dirty_count(), 0);
        assert!(auth.pending_overlay.get("ak_drain").is_none());

        let row = pg
            .pool
            .get()
            .await
            .unwrap()
            .query_one(
                "SELECT requests::bigint, quota_used::double precision FROM api_keys WHERE id = 'ak_drain'",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(row.get::<_, i64>(0), 1);
        assert!((row.get::<_, f64>(1) - 1.25).abs() < 1e-9);

        // Now let the late async task run `record_billing_delta_with_stage(..., true)`: ZERO double charge!
        auth.record_billing_delta_with_stage(delta, true)
            .await
            .unwrap();
        assert_eq!(auth.pending_local_dirty_count(), 0);
        assert!(auth.pending_overlay.get("ak_drain").is_none());

        let row_after = pg
            .pool
            .get()
            .await
            .unwrap()
            .query_one(
                "SELECT requests::bigint, quota_used::double precision FROM api_keys WHERE id = 'ak_drain'",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(row_after.get::<_, i64>(0), 1);
        assert!((row_after.get::<_, f64>(1) - 1.25).abs() < 1e-9);

        pg.cleanup().await;
    }

    #[tokio::test]
    async fn post_commit_refresh_failure_does_not_requeue_or_double_charge() {
        let Some(pg) = IsolatedPgSchema::open("auth_postcommit_err", 4).await else {
            return;
        };
        let base_ms: u64 = 1_800_000_000_000;
        let secret = resolve_api_key_hash_secret(None);
        let h_sync = hmac_sha256_hex(secret.as_bytes(), b"sk-sync-postcommit");
        let h_async = hmac_sha256_hex(secret.as_bytes(), b"sk-async-postcommit");
        {
            let client = pg.pool.get().await.unwrap();
            client
                .batch_execute(
                    "CREATE TABLE IF NOT EXISTS users (id TEXT PRIMARY KEY, role TEXT, status TEXT, concurrency INTEGER DEFAULT 5, deleted_at TEXT);
                     CREATE TABLE IF NOT EXISTS groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                     CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY, name TEXT, key TEXT, key_hash TEXT, key_prefix TEXT, key_suffix TEXT, status TEXT, user_id TEXT, group_id BIGINT, max_concurrency INTEGER, quota DOUBLE PRECISION, quota_used DOUBLE PRECISION, rate_limit_5h DOUBLE PRECISION, rate_limit_1d DOUBLE PRECISION, rate_limit_7d DOUBLE PRECISION, usage_5h DOUBLE PRECISION, usage_1d DOUBLE PRECISION, usage_7d DOUBLE PRECISION, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests BIGINT, quota_requests_used BIGINT, rpm INTEGER, requests BIGINT DEFAULT 0, tokens_in BIGINT DEFAULT 0, tokens_out BIGINT DEFAULT 0, cache_read_tokens BIGINT DEFAULT 0, cache_creation_tokens BIGINT DEFAULT 0, owner_id TEXT, permission_tier TEXT, pool_binding_mode TEXT, default_pool_id TEXT, api_endpoint_id TEXT, allowed_endpoints TEXT, allowed_gemini_envs TEXT, created_at TEXT, updated_at TEXT, last_used_at TEXT);
                     CREATE TABLE IF NOT EXISTS api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);
                     INSERT INTO users (id, role, status, concurrency) VALUES ('u_pc', 'user', 'active', 5);
                     INSERT INTO groups (id, rate_multiplier) VALUES (1, 1.0);",
                )
                .await
                .unwrap();
            client
                .execute(
                    "INSERT INTO api_keys (id, name, key_hash, key_prefix, key_suffix, status, user_id, group_id, max_concurrency, quota, quota_used, quota_requests, quota_requests_used, rpm)
                     VALUES ('ak_sync_postcommit', 'sync-pc', $1, 'sk-vm-s1', '3333', 'active', 'u_pc', 1, 1, 10.0, 0.0, 1, 0, 0),
                            ('ak_async_postcommit', 'async-pc', $2, 'sk-vm-a1', '4444', 'active', 'u_pc', 1, 1, 10.0, 0.0, 10, 0, 0)",
                    &[&h_sync, &h_async],
                )
                .await
                .unwrap();
        }

        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let auth = GatewayAuthStore::new(pg.db(), Arc::clone(&cache), AuthStoreConfig::default());

        // Warm L1 cache + key_snapshots for both keys while `users` table still exists.
        assert!(
            auth.authenticate_api_key("sk-sync-postcommit")
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            auth.authenticate_api_key("sk-async-postcommit")
                .await
                .unwrap()
                .is_some()
        );
        let l1_sync_key = format!("{}{}", APIKEY_AUTH_PREFIX, h_sync);
        let l1_async_key = format!("{}{}", APIKEY_AUTH_PREFIX, h_async);
        assert!(cache.get_l1_raw(&l1_sync_key).is_some());
        assert!(cache.get_l1_raw(&l1_async_key).is_some());

        // Drop `users` so `APPLY_BILLING_BATCH_PG_SQL` commits on `api_keys` while post-commit
        // `load_api_key_pg_with_client` fails.
        {
            let client = pg.pool.get().await.unwrap();
            client.batch_execute("DROP TABLE users").await.unwrap();
        }

        // 1. Sync immediate-flush path.
        auth.record_billing_delta(BillingDelta {
            api_key_id: CompactString::const_new("ak_sync_postcommit"),
            requests: 1,
            cost_usd: 1.25,
            now_ms: base_ms,
            force_sync_flush: true,
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(auth.pending_local_dirty_count(), 0);
        assert!(auth.pending_overlay.get("ak_sync_postcommit").is_none());
        assert!(cache.get_l1_raw(&l1_sync_key).is_none());
        assert_eq!(auth.flush_pending_billing(50).await.unwrap().flushed, 0);

        // 2. Async batch-flush path.
        auth.record_billing_delta(BillingDelta {
            api_key_id: CompactString::const_new("ak_async_postcommit"),
            requests: 1,
            cost_usd: 0.50,
            now_ms: base_ms,
            force_sync_flush: false,
            ..Default::default()
        })
        .await
        .unwrap();
        let rep = auth.flush_pending_billing(50).await.unwrap();
        assert_eq!(rep.flushed, 1);
        assert_eq!(auth.pending_local_dirty_count(), 0);
        assert!(auth.pending_overlay.get("ak_async_postcommit").is_none());
        assert!(cache.get_l1_raw(&l1_async_key).is_none());
        assert_eq!(auth.flush_pending_billing(50).await.unwrap().flushed, 0);

        let client = pg.pool.get().await.unwrap();
        let sync_row = client
            .query_one(
                "SELECT requests::bigint, quota_used::double precision FROM api_keys WHERE id = 'ak_sync_postcommit'",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(sync_row.get::<_, i64>(0), 1);
        assert!((sync_row.get::<_, f64>(1) - 1.25).abs() < 1e-9);

        let async_row = client
            .query_one(
                "SELECT requests::bigint, quota_used::double precision FROM api_keys WHERE id = 'ak_async_postcommit'",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(async_row.get::<_, i64>(0), 1);
        assert!((async_row.get::<_, f64>(1) - 0.50).abs() < 1e-9);

        pg.cleanup().await;
    }

    #[tokio::test]
    async fn cancelled_flush_completes_uncancellably_without_losing_local_billing() {
        let Some(pg) = IsolatedPgSchema::open("auth_cancel_flush", 4).await else {
            return;
        };
        let base_ms: u64 = 1_800_000_000_000;
        {
            let client = pg.pool.get().await.unwrap();
            client
                .batch_execute(
                    "CREATE TABLE IF NOT EXISTS users (id TEXT PRIMARY KEY, role TEXT, status TEXT, concurrency INTEGER DEFAULT 5, deleted_at TEXT);
                     CREATE TABLE IF NOT EXISTS groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                     CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY, name TEXT, key TEXT, key_hash TEXT, key_prefix TEXT, key_suffix TEXT, status TEXT, user_id TEXT, group_id BIGINT, max_concurrency INTEGER, quota DOUBLE PRECISION, quota_used DOUBLE PRECISION, rate_limit_5h DOUBLE PRECISION, rate_limit_1d DOUBLE PRECISION, rate_limit_7d DOUBLE PRECISION, usage_5h DOUBLE PRECISION, usage_1d DOUBLE PRECISION, usage_7d DOUBLE PRECISION, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests BIGINT, quota_requests_used BIGINT, rpm INTEGER, requests BIGINT DEFAULT 0, tokens_in BIGINT DEFAULT 0, tokens_out BIGINT DEFAULT 0, cache_read_tokens BIGINT DEFAULT 0, cache_creation_tokens BIGINT DEFAULT 0, owner_id TEXT, permission_tier TEXT, pool_binding_mode TEXT, default_pool_id TEXT, api_endpoint_id TEXT, allowed_endpoints TEXT, allowed_gemini_envs TEXT, created_at TEXT, updated_at TEXT, last_used_at TEXT);
                     CREATE TABLE IF NOT EXISTS api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);
                     INSERT INTO users (id, role, status, concurrency) VALUES ('u_cf', 'user', 'active', 5);
                     INSERT INTO groups (id, rate_multiplier) VALUES (1, 1.0);
                     INSERT INTO api_keys (id, name, key_hash, status, user_id, group_id, quota, quota_used, quota_requests, quota_requests_used)
                     VALUES ('ak_cf', 'cf', 'h_cf', 'active', 'u_cf', 1, 10.0, 0.0, 5, 0);",
                )
                .await
                .unwrap();
        }

        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let auth = GatewayAuthStore::new(pg.db(), cache, AuthStoreConfig::default());
        assert!(auth.stage_billing_overlay(&BillingDelta {
            api_key_id: CompactString::const_new("ak_cf"),
            requests: 1,
            cost_usd: 2.5,
            now_ms: base_ms,
            ..Default::default()
        }));

        // Drop/cancel caller future via an ultra-short 1us timeout after local claim starts.
        let _ =
            tokio::time::timeout(Duration::from_micros(1), auth.flush_pending_billing(50)).await;
        // Shutdown drain waits for any in-flight uncancellable flush and ensures zero loss & 1x commit.
        let _ = auth
            .drain_billing_with_timeout(Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(auth.pending_local_dirty_count(), 0);
        assert!(auth.pending_overlay.get("ak_cf").is_none());

        let row = pg
            .pool
            .get()
            .await
            .unwrap()
            .query_one(
                "SELECT requests::bigint, quota_used::double precision FROM api_keys WHERE id = 'ak_cf'",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(row.get::<_, i64>(0), 1);
        assert!((row.get::<_, f64>(1) - 2.5).abs() < 1e-9);
        pg.cleanup().await;
    }

    #[tokio::test]
    async fn redis_timeout_duplicate_fallback_and_unacked_expired_lease_replay_never_double_charge()
    {
        let Some(pg) = IsolatedPgSchema::open("auth_idemp_replay", 4).await else {
            return;
        };
        let redis_url = std::env::var("VM2API_TEST_REDIS_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let Some(redis_url) = redis_url else {
            pg.cleanup().await;
            return;
        };
        let base_ms: u64 = 1_800_000_000_000;
        {
            let client = pg.pool.get().await.unwrap();
            client
                .batch_execute(
                    "CREATE TABLE IF NOT EXISTS users (id TEXT PRIMARY KEY, role TEXT, status TEXT, concurrency INTEGER DEFAULT 5, deleted_at TEXT);
                     CREATE TABLE IF NOT EXISTS groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                     CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY, name TEXT, key TEXT, key_hash TEXT, key_prefix TEXT, key_suffix TEXT, status TEXT, user_id TEXT, group_id BIGINT, max_concurrency INTEGER, quota DOUBLE PRECISION, quota_used DOUBLE PRECISION, rate_limit_5h DOUBLE PRECISION, rate_limit_1d DOUBLE PRECISION, rate_limit_7d DOUBLE PRECISION, usage_5h DOUBLE PRECISION, usage_1d DOUBLE PRECISION, usage_7d DOUBLE PRECISION, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests BIGINT, quota_requests_used BIGINT, rpm INTEGER, requests BIGINT DEFAULT 0, tokens_in BIGINT DEFAULT 0, tokens_out BIGINT DEFAULT 0, cache_read_tokens BIGINT DEFAULT 0, cache_creation_tokens BIGINT DEFAULT 0, owner_id TEXT, permission_tier TEXT, pool_binding_mode TEXT, default_pool_id TEXT, api_endpoint_id TEXT, allowed_endpoints TEXT, allowed_gemini_envs TEXT, created_at TEXT, updated_at TEXT, last_used_at TEXT);
                     CREATE TABLE IF NOT EXISTS api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);
                     INSERT INTO users (id, role, status, concurrency) VALUES ('u_ir', 'user', 'active', 5);
                     INSERT INTO groups (id, rate_multiplier) VALUES (1, 1.0);
                     INSERT INTO api_keys (id, name, key_hash, status, user_id, group_id, quota, quota_used, quota_requests, quota_requests_used)
                     VALUES ('ak_dup_op', 'dup', 'h_dup', 'active', 'u_ir', 1, 100.0, 0.0, 100, 0),
                            ('ak_unacked_op', 'unacked', 'h_unack', 'active', 'u_ir', 1, 100.0, 0.0, 100, 0);",
                )
                .await
                .unwrap();
        }

        let prefix = format!("test_r8_idemp_{}:", uuid::Uuid::new_v4().simple());
        let cache = Arc::new(
            GatewayCache::connect(GatewayCacheConfig {
                key_prefix: prefix.clone(),
                redis_url: Some(redis_url),
                ..GatewayCacheConfig::default()
            })
            .await,
        );
        let auth_a = GatewayAuthStore::new(
            pg.db(),
            Arc::clone(&cache),
            AuthStoreConfig {
                inflight_lease_ms: 120,
                ..AuthStoreConfig::default()
            },
        );
        let auth_b = GatewayAuthStore::new(
            pg.db(),
            Arc::clone(&cache),
            AuthStoreConfig {
                inflight_lease_ms: 120,
                ..AuthStoreConfig::default()
            },
        );

        // 1. Ambiguous Redis timeout fallback: same op_id exists in BOTH Redis and local_dirty_queue.
        let dup_acc = AccumulatedBillingDelta {
            key_id: "ak_dup_op".to_string(),
            requests: 1,
            quota_requests_used: 1,
            cost_usd: 1.75,
            last_used_at: Some(ms_to_iso(base_ms)),
            ..Default::default()
        };
        auth_a
            .accumulate_dirty_usage_with_op("op-dup-timeout-1", &dup_acc)
            .await;
        auth_a.accumulate_local_dirty_with_op("op-dup-timeout-1", &dup_acc);
        let rep1 = auth_a.flush_pending_billing(50).await.unwrap();
        assert_eq!(rep1.flushed, 1);

        // 2. PG committed while Redis ACK was lost -> expired lease replayed by peer worker `auth_b`.
        let unack_acc = AccumulatedBillingDelta {
            key_id: "ak_unacked_op".to_string(),
            requests: 1,
            quota_requests_used: 1,
            cost_usd: 3.25,
            last_used_at: Some(ms_to_iso(base_ms)),
            ..Default::default()
        };
        auth_a
            .accumulate_dirty_usage_with_op("op-unack-1", &unack_acc)
            .await;
        let (_claimed_batch, redis_ops, _) = auth_a.claim_dirty_billing_ops_internal(50).await;
        assert_eq!(redis_ops.len(), 1);
        let committed = auth_a
            .commit_billing_ops_to_db(&redis_ops, &ms_to_iso(base_ms), false)
            .await
            .unwrap();
        assert_eq!(committed, vec!["ak_unacked_op".to_string()]);
        // Intentionally SKIP ack_claimed_billing_entries! Wait past 120ms lease so `auth_b` reclaims & replays.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let rep2 = auth_b.flush_pending_billing(50).await.unwrap();
        assert_eq!(rep2.flushed, 1);

        let client = pg.pool.get().await.unwrap();
        let row_dup = client
            .query_one(
                "SELECT requests::bigint, quota_used::double precision FROM api_keys WHERE id = 'ak_dup_op'",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(row_dup.get::<_, i64>(0), 1);
        assert!((row_dup.get::<_, f64>(1) - 1.75).abs() < 1e-9);

        let row_unack = client
            .query_one(
                "SELECT requests::bigint, quota_used::double precision FROM api_keys WHERE id = 'ak_unacked_op'",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(row_unack.get::<_, i64>(0), 1);
        assert!((row_unack.get::<_, f64>(1) - 3.25).abs() < 1e-9);

        if let Some(mut rconn) = cache.state_redis_connection() {
            for suffix in [
                BILLING_DIRTY_SET_KEY.to_string(),
                BILLING_INFLIGHT_ZSET_KEY.to_string(),
                format!("{BILLING_DELTA_HASH_PREFIX}ak_dup_op"),
                format!("{BILLING_INFLIGHT_PREFIX}ak_dup_op"),
                format!("{BILLING_DELTA_HASH_PREFIX}ak_unacked_op"),
                format!("{BILLING_INFLIGHT_PREFIX}ak_unacked_op"),
            ] {
                let _: Option<i64> = cache
                    .state_redis_op(async {
                        redis::cmd("DEL")
                            .arg(cache.redis_key(&suffix))
                            .query_async(&mut rconn)
                            .await
                    })
                    .await;
            }
        }
        pg.cleanup().await;
    }

    #[tokio::test]
    async fn foreign_redis_flush_does_not_erase_newly_staged_local_overlay() {
        let Some(pg) = IsolatedPgSchema::open("auth_foreign_overlay", 4).await else {
            return;
        };
        let redis_url = std::env::var("VM2API_TEST_REDIS_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let Some(redis_url) = redis_url else {
            pg.cleanup().await;
            return;
        };
        let base_ms: u64 = 1_800_000_000_000;
        let secret = resolve_api_key_hash_secret(None);
        let raw_key = "sk-foreign-overlay-test";
        let key_hash = hmac_sha256_hex(secret.as_bytes(), raw_key.as_bytes());
        {
            let client = pg.pool.get().await.unwrap();
            client
                .batch_execute(
                    "CREATE TABLE IF NOT EXISTS users (id TEXT PRIMARY KEY, role TEXT, status TEXT, concurrency INTEGER DEFAULT 5, deleted_at TEXT);
                     CREATE TABLE IF NOT EXISTS groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                     CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY, name TEXT, key TEXT, key_hash TEXT, key_prefix TEXT, key_suffix TEXT, status TEXT, user_id TEXT, group_id BIGINT, max_concurrency INTEGER, quota DOUBLE PRECISION, quota_used DOUBLE PRECISION, rate_limit_5h DOUBLE PRECISION, rate_limit_1d DOUBLE PRECISION, rate_limit_7d DOUBLE PRECISION, usage_5h DOUBLE PRECISION, usage_1d DOUBLE PRECISION, usage_7d DOUBLE PRECISION, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests BIGINT, quota_requests_used BIGINT, rpm INTEGER, requests BIGINT DEFAULT 0, tokens_in BIGINT DEFAULT 0, tokens_out BIGINT DEFAULT 0, cache_read_tokens BIGINT DEFAULT 0, cache_creation_tokens BIGINT DEFAULT 0, owner_id TEXT, permission_tier TEXT, pool_binding_mode TEXT, default_pool_id TEXT, api_endpoint_id TEXT, allowed_endpoints TEXT, allowed_gemini_envs TEXT, created_at TEXT, updated_at TEXT, last_used_at TEXT);
                     CREATE TABLE IF NOT EXISTS api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);
                     INSERT INTO users (id, role, status, concurrency) VALUES ('u_fo', 'user', 'active', 5);
                     INSERT INTO groups (id, rate_multiplier) VALUES (1, 1.0);",
                )
                .await
                .unwrap();
            client
                .execute(
                    "INSERT INTO api_keys (id, name, key_hash, status, user_id, group_id, quota, quota_used, quota_requests, quota_requests_used)
                     VALUES ('ak_fo', 'fo', $1, 'active', 'u_fo', 1, 100.0, 0.0, 10, 0)",
                    &[&key_hash],
                )
                .await
                .unwrap();
        }

        let cache = Arc::new(
            GatewayCache::connect(GatewayCacheConfig {
                key_prefix: format!("test_r8_fo_{}:", uuid::Uuid::new_v4().simple()),
                redis_url: Some(redis_url),
                ..GatewayCacheConfig::default()
            })
            .await,
        );
        let auth_foreign =
            GatewayAuthStore::new(pg.db(), Arc::clone(&cache), AuthStoreConfig::default());
        let auth_local =
            GatewayAuthStore::new(pg.db(), Arc::clone(&cache), AuthStoreConfig::default());

        // Foreign worker accumulates a Redis delta directly.
        auth_foreign
            .accumulate_dirty_usage_with_op(
                "foreign-op-1",
                &AccumulatedBillingDelta {
                    key_id: "ak_fo".to_string(),
                    requests: 1,
                    quota_requests_used: 1,
                    cost_usd: 2.0,
                    last_used_at: Some(ms_to_iso(base_ms)),
                    ..Default::default()
                },
            )
            .await;

        // Meanwhile local worker stages a brand-new request delta that has NOT been flushed yet.
        assert!(auth_local.stage_billing_overlay(&BillingDelta {
            api_key_id: CompactString::const_new("ak_fo"),
            requests: 1,
            cost_usd: 0.75,
            now_ms: base_ms + 500,
            ..Default::default()
        }));

        // Local worker claims & commits ONLY foreign Redis op (simulating foreign delta claimed before local).
        let foreign_claim = auth_foreign.claim_dirty_billing_entries(50).await;
        assert_eq!(foreign_claim.entries.len(), 1);
        let ops = vec![("foreign-op-1".to_string(), foreign_claim.entries[0].clone())];
        auth_local
            .commit_billing_ops_to_db(&ops, &ms_to_iso(base_ms), false)
            .await
            .unwrap();
        let _ = auth_local
            .ack_claimed_billing_entries(&foreign_claim.redis_claims)
            .await;
        let _ = auth_local
            .apply_cache_and_retire_after_commit(&["ak_fo".to_string()], &ops, base_ms + 500, false)
            .await;

        // Local overlay must STILL retain the 0.75 / 1-req unpersisted local op -> total view = 2 reqs, 2.75 USD!
        let map = auth_local
            .pending_overlay
            .get("ak_fo")
            .expect("local staged overlay op must not be erased by foreign op commit");
        assert_eq!(map.len(), 1);
        drop(map);

        let rec = auth_local
            .authenticate_api_key(raw_key)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rec.effective_quota_requests_used(), 2);
        assert!((rec.quota_used - 2.75).abs() < 1e-9);

        if let Some(mut rconn) = cache.state_redis_connection() {
            for suffix in [
                BILLING_DIRTY_SET_KEY.to_string(),
                BILLING_INFLIGHT_ZSET_KEY.to_string(),
                format!("{BILLING_DELTA_HASH_PREFIX}ak_fo"),
                format!("{BILLING_INFLIGHT_PREFIX}ak_fo"),
            ] {
                let _: Option<i64> = cache
                    .state_redis_op(async {
                        redis::cmd("DEL")
                            .arg(cache.redis_key(&suffix))
                            .query_async(&mut rconn)
                            .await
                    })
                    .await;
            }
        }
        pg.cleanup().await;
    }

    #[tokio::test]
    async fn l2_invalidation_failure_bypasses_stale_l2_and_seqlock_prevents_stale_baseline_without_overlay()
     {
        let Some(pg) = IsolatedPgSchema::open("auth_l2_bypass_seqlock", 4).await else {
            return;
        };
        let base_ms: u64 = 1_800_000_000_000;
        let secret = resolve_api_key_hash_secret(None);
        let raw_key = "sk-l2-seqlock-test";
        let key_hash = hmac_sha256_hex(secret.as_bytes(), raw_key.as_bytes());
        {
            let client = pg.pool.get().await.unwrap();
            client
                .batch_execute(
                    "CREATE TABLE IF NOT EXISTS users (id TEXT PRIMARY KEY, role TEXT, status TEXT, concurrency INTEGER DEFAULT 5, deleted_at TEXT);
                     CREATE TABLE IF NOT EXISTS groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                     CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY, name TEXT, key TEXT, key_hash TEXT, key_prefix TEXT, key_suffix TEXT, status TEXT, user_id TEXT, group_id BIGINT, max_concurrency INTEGER, quota DOUBLE PRECISION, quota_used DOUBLE PRECISION, rate_limit_5h DOUBLE PRECISION, rate_limit_1d DOUBLE PRECISION, rate_limit_7d DOUBLE PRECISION, usage_5h DOUBLE PRECISION, usage_1d DOUBLE PRECISION, usage_7d DOUBLE PRECISION, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests BIGINT, quota_requests_used BIGINT, rpm INTEGER, requests BIGINT DEFAULT 0, tokens_in BIGINT DEFAULT 0, tokens_out BIGINT DEFAULT 0, cache_read_tokens BIGINT DEFAULT 0, cache_creation_tokens BIGINT DEFAULT 0, owner_id TEXT, permission_tier TEXT, pool_binding_mode TEXT, default_pool_id TEXT, api_endpoint_id TEXT, allowed_endpoints TEXT, allowed_gemini_envs TEXT, created_at TEXT, updated_at TEXT, last_used_at TEXT);
                     CREATE TABLE IF NOT EXISTS api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);
                     INSERT INTO users (id, role, status, concurrency) VALUES ('u_l2', 'user', 'active', 5);
                     INSERT INTO groups (id, rate_multiplier) VALUES (1, 1.0);",
                )
                .await
                .unwrap();
            client
                .execute(
                    "INSERT INTO api_keys (id, name, key_hash, status, user_id, group_id, quota, quota_used, quota_requests, quota_requests_used)
                     VALUES ('ak_l2s', 'l2s', $1, 'active', 'u_l2', 1, 10.0, 0.0, 1, 0)",
                    &[&key_hash],
                )
                .await
                .unwrap();
        }

        // Configure Redis to an unreachable port so `is_redis_configured() == true` and L2 ops fail -> false,
        // forcing `mark_l2_stale` bypass path cleanly.
        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig {
            redis_url: Some("redis://127.0.0.1:1".to_string()),
            ..GatewayCacheConfig::default()
        }));
        let auth = GatewayAuthStore::new(pg.db(), Arc::clone(&cache), AuthStoreConfig::default());

        let initial = auth.authenticate_api_key(raw_key).await.unwrap().unwrap();
        assert_eq!(initial.status.as_str(), "active");
        assert_eq!(initial.effective_quota_requests_used(), 0);

        // Stage overlay BEFORE spawning readers so EVERY concurrent read during flush
        // must ALWAYS see used >= 1 (quota_exhausted) and NEVER observe stale baseline (used == 0)
        // with empty overlay across PG commit -> L1/L2 invalidation -> overlay retirement.
        let delta = BillingDelta {
            api_key_id: CompactString::const_new("ak_l2s"),
            requests: 1,
            cost_usd: 1.0,
            now_ms: base_ms,
            force_sync_flush: true,
            ..Default::default()
        };
        let staged = auth.stage_billing_overlay(&delta);
        assert!(staged);

        let auth_r = Arc::clone(&auth);
        let auth_w = Arc::clone(&auth);
        let reader_task = tokio::spawn(async move {
            for _ in 0..40 {
                let rec = auth_r
                    .authenticate_api_key("sk-l2-seqlock-test")
                    .await
                    .unwrap()
                    .unwrap();
                assert!(
                    rec.effective_quota_requests_used() >= 1
                        && rec.status.as_str() == "quota_exhausted",
                    "observed stale quota read: used={}, status={}",
                    rec.effective_quota_requests_used(),
                    rec.status
                );
                tokio::task::yield_now().await;
            }
        });
        auth_w
            .record_billing_delta_with_stage(delta, staged)
            .await
            .unwrap();
        reader_task.await.unwrap();

        let hash = auth.hash_api_key(raw_key);
        assert!(auth.is_l2_bypassed(&hash));
        let post = auth.authenticate_api_key(raw_key).await.unwrap().unwrap();
        assert_eq!(post.effective_quota_requests_used(), 1);
        assert_eq!(post.status.as_str(), "quota_exhausted");

        pg.cleanup().await;
    }

    #[tokio::test]
    async fn p1_1_redis_lua_claim_and_reclaim_prevent_duplicate_counter_amplification() {
        let Some(pg) = IsolatedPgSchema::open("auth_p1_1_lua", 4).await else {
            return;
        };
        let redis_url = std::env::var("VM2API_TEST_REDIS_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let Some(redis_url) = redis_url else {
            pg.cleanup().await;
            return;
        };
        let base_ms: u64 = 1_800_000_000_000;
        {
            let client = pg.pool.get().await.unwrap();
            client
                .batch_execute(
                    "CREATE TABLE IF NOT EXISTS users (id TEXT PRIMARY KEY, role TEXT, status TEXT, concurrency INTEGER DEFAULT 5, deleted_at TEXT);
                     CREATE TABLE IF NOT EXISTS groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                     CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY, name TEXT, key TEXT, key_hash TEXT, key_prefix TEXT, key_suffix TEXT, status TEXT, user_id TEXT, group_id BIGINT, max_concurrency INTEGER, quota DOUBLE PRECISION, quota_used DOUBLE PRECISION, rate_limit_5h DOUBLE PRECISION, rate_limit_1d DOUBLE PRECISION, rate_limit_7d DOUBLE PRECISION, usage_5h DOUBLE PRECISION, usage_1d DOUBLE PRECISION, usage_7d DOUBLE PRECISION, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests BIGINT, quota_requests_used BIGINT, rpm INTEGER, requests BIGINT DEFAULT 0, tokens_in BIGINT DEFAULT 0, tokens_out BIGINT DEFAULT 0, cache_read_tokens BIGINT DEFAULT 0, cache_creation_tokens BIGINT DEFAULT 0, owner_id TEXT, permission_tier TEXT, pool_binding_mode TEXT, default_pool_id TEXT, api_endpoint_id TEXT, allowed_endpoints TEXT, allowed_gemini_envs TEXT, created_at TEXT, updated_at TEXT, last_used_at TEXT);
                     CREATE TABLE IF NOT EXISTS api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);
                     INSERT INTO users (id, role, status, concurrency) VALUES ('u_p11', 'user', 'active', 5);
                     INSERT INTO groups (id, rate_multiplier) VALUES (1, 1.0);
                     INSERT INTO api_keys (id, name, key_hash, status, user_id, group_id, quota, quota_used, quota_requests, quota_requests_used)
                     VALUES ('ak_p11', 'p11', 'h_p11', 'active', 'u_p11', 1, 100.0, 0.0, 100, 0)",
                )
                .await
                .unwrap();
        }
        let cache = Arc::new(
            GatewayCache::connect(GatewayCacheConfig {
                key_prefix: format!("test_r9_p11_{}:", uuid::Uuid::new_v4().simple()),
                redis_url: Some(redis_url),
                ..GatewayCacheConfig::default()
            })
            .await,
        );
        let auth = GatewayAuthStore::new(pg.db(), Arc::clone(&cache), AuthStoreConfig::default());

        // 1. Seed mixed legacy counters (raw HINCRBYFLOAT without `_op:`) + per-op `op-a` into delta hash.
        let delta_key = cache.redis_key(&format!("{BILLING_DELTA_HASH_PREFIX}ak_p11"));
        let dirty_key = cache.redis_key(BILLING_DIRTY_SET_KEY);
        let inflight_key = cache.redis_key(&format!("{BILLING_INFLIGHT_PREFIX}ak_p11"));
        let zset_key = cache.redis_key(BILLING_INFLIGHT_ZSET_KEY);
        {
            let mut rconn = cache.state_redis_connection().unwrap();
            let _: String = redis::cmd("HINCRBYFLOAT")
                .arg(&delta_key)
                .arg("requests")
                .arg(1.0)
                .query_async(&mut rconn)
                .await
                .unwrap();
            let _: String = redis::cmd("HINCRBYFLOAT")
                .arg(&delta_key)
                .arg("quota_requests_used")
                .arg(1.0)
                .query_async(&mut rconn)
                .await
                .unwrap();
            let _: String = redis::cmd("HINCRBYFLOAT")
                .arg(&delta_key)
                .arg("cost")
                .arg(1.5)
                .query_async(&mut rconn)
                .await
                .unwrap();
            let _: i64 = redis::cmd("SADD")
                .arg(&dirty_key)
                .arg("ak_p11")
                .query_async(&mut rconn)
                .await
                .unwrap();
        }
        let op_a = AccumulatedBillingDelta {
            key_id: "ak_p11".to_string(),
            requests: 1,
            quota_requests_used: 1,
            cost_usd: 2.0,
            last_used_at: Some(ms_to_iso(base_ms)),
            ..Default::default()
        };
        auth.accumulate_dirty_usage_with_op("op-a", &op_a).await;

        // 2. Claim into inflight, then simulate timed-out ACCUMULATE retry for `op-a` (must return 2, NOT add counters).
        let (ops1, lease1) = auth
            .claim_single_key_ops_from_redis("ak_p11", base_ms)
            .await
            .unwrap();
        auth.accumulate_dirty_usage_with_op("op-a", &op_a).await;

        // Commit ops1 to PG WITHOUT acking Redis, then force-expire lease1 so reclaim + re-claim runs!
        auth.commit_billing_ops_to_db(&ops1, &ms_to_iso(base_ms), false)
            .await
            .unwrap();
        {
            let mut rconn = cache.state_redis_connection().unwrap();
            let _: i64 = redis::cmd("ZADD")
                .arg(&zset_key)
                .arg(0)
                .arg("ak_p11")
                .query_async(&mut rconn)
                .await
                .unwrap();
        }
        let batch2 = auth.claim_dirty_billing_entries(50).await;
        assert!(!batch2.redis_claims.is_empty());
        let rep = auth.flush_pending_billing(50).await.unwrap();
        assert_eq!(rep.failed, 0);

        // PG must reflect exact 1 legacy + 1 op-a = 2 requests, 3.5 USD (ZERO double charge!).
        let client = pg.pool.get().await.unwrap();
        let row = client
            .query_one(
                "SELECT requests::bigint, quota_used::double precision FROM api_keys WHERE id = 'ak_p11'",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(row.get::<_, i64>(0), 2);
        assert!((row.get::<_, f64>(1) - 3.5).abs() < 1e-9);
        let _ = lease1;

        if let Some(mut rconn) = cache.state_redis_connection() {
            let _: Option<i64> = cache
                .state_redis_op(async {
                    redis::cmd("DEL")
                        .arg(&delta_key)
                        .arg(&dirty_key)
                        .arg(&inflight_key)
                        .arg(&zset_key)
                        .query_async(&mut rconn)
                        .await
                })
                .await;
        }
        pg.cleanup().await;
    }

    #[tokio::test]
    async fn p1_2_foreign_flusher_retires_originating_overlay_via_pubsub_and_mvcc_pg_reconcile() {
        let Some(pg) = IsolatedPgSchema::open("auth_p1_2_foreign_retire", 4).await else {
            return;
        };
        let redis_url = std::env::var("VM2API_TEST_REDIS_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let Some(redis_url) = redis_url else {
            pg.cleanup().await;
            return;
        };
        let base_ms: u64 = 1_800_000_000_000;
        let secret = resolve_api_key_hash_secret(None);
        let raw_key = "sk-p1-2-foreign";
        let key_hash = hmac_sha256_hex(secret.as_bytes(), raw_key.as_bytes());
        {
            let client = pg.pool.get().await.unwrap();
            client
                .batch_execute(
                    "CREATE TABLE IF NOT EXISTS users (id TEXT PRIMARY KEY, role TEXT, status TEXT, concurrency INTEGER DEFAULT 5, deleted_at TEXT);
                     CREATE TABLE IF NOT EXISTS groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                     CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY, name TEXT, key TEXT, key_hash TEXT, key_prefix TEXT, key_suffix TEXT, status TEXT, user_id TEXT, group_id BIGINT, max_concurrency INTEGER, quota DOUBLE PRECISION, quota_used DOUBLE PRECISION, rate_limit_5h DOUBLE PRECISION, rate_limit_1d DOUBLE PRECISION, rate_limit_7d DOUBLE PRECISION, usage_5h DOUBLE PRECISION, usage_1d DOUBLE PRECISION, usage_7d DOUBLE PRECISION, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests BIGINT, quota_requests_used BIGINT, rpm INTEGER, requests BIGINT DEFAULT 0, tokens_in BIGINT DEFAULT 0, tokens_out BIGINT DEFAULT 0, cache_read_tokens BIGINT DEFAULT 0, cache_creation_tokens BIGINT DEFAULT 0, owner_id TEXT, permission_tier TEXT, pool_binding_mode TEXT, default_pool_id TEXT, api_endpoint_id TEXT, allowed_endpoints TEXT, allowed_gemini_envs TEXT, created_at TEXT, updated_at TEXT, last_used_at TEXT);
                     CREATE TABLE IF NOT EXISTS api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);
                     INSERT INTO users (id, role, status, concurrency) VALUES ('u_p12', 'user', 'active', 5);
                     INSERT INTO groups (id, rate_multiplier) VALUES (1, 1.0);",
                )
                .await
                .unwrap();
            client
                .execute(
                    "INSERT INTO api_keys (id, name, key_hash, status, user_id, group_id, quota, quota_used, quota_requests, quota_requests_used)
                     VALUES ('ak_p12', 'p12', $1, 'active', 'u_p12', 1, 100.0, 0.0, 10, 0)",
                    &[&key_hash],
                )
                .await
                .unwrap();
        }
        let prefix = format!("test_r9_p12_{}:", uuid::Uuid::new_v4().simple());
        let cache_a = Arc::new(
            GatewayCache::connect(GatewayCacheConfig {
                key_prefix: prefix.clone(),
                redis_url: Some(redis_url.clone()),
                ..GatewayCacheConfig::default()
            })
            .await,
        );
        let cache_b = Arc::new(
            GatewayCache::connect(GatewayCacheConfig {
                key_prefix: prefix.clone(),
                redis_url: Some(redis_url),
                ..GatewayCacheConfig::default()
            })
            .await,
        );
        let auth_a =
            GatewayAuthStore::new(pg.db(), Arc::clone(&cache_a), AuthStoreConfig::default());
        let auth_b =
            GatewayAuthStore::new(pg.db(), Arc::clone(&cache_b), AuthStoreConfig::default());

        assert!(
            auth_a
                .authenticate_api_key(raw_key)
                .await
                .unwrap()
                .is_some()
        );

        // Case A: Worker A writes op1 -> hands off to Redis. Worker B flushes op1. NO pub/sub delivered to A yet!
        auth_a
            .record_billing_delta(BillingDelta {
                api_key_id: CompactString::const_new("ak_p12"),
                requests: 1,
                cost_usd: 2.0,
                now_ms: base_ms,
                force_sync_flush: false,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(auth_b.flush_pending_billing(50).await.unwrap().flushed, 1);

        // Meanwhile Worker A also stages local uncommitted op2 (1 req, 0.50 USD).
        assert!(auth_a.stage_billing_overlay(&BillingDelta {
            api_key_id: CompactString::const_new("ak_p12"),
            requests: 1,
            cost_usd: 0.5,
            now_ms: base_ms + 100,
            force_sync_flush: false,
            ..Default::default()
        }));

        // Even with ZERO pub/sub delivered, auth_a reconciles via REPEATABLE READ PG snapshot:
        // op1 is retired (present in billing_applied_ops), op2 stays staged -> total = 2 reqs, 2.50 USD (NOT 3 reqs / 4.50)!
        let rec_a = auth_a.authenticate_api_key(raw_key).await.unwrap().unwrap();
        assert_eq!(rec_a.effective_quota_requests_used(), 2);
        assert!((rec_a.quota_used - 2.5).abs() < 1e-9);
        assert_eq!(
            auth_a.pending_overlay.get("ak_p12").map(|m| m.len()),
            Some(1)
        );

        // Case B: Eager retirement via `apply_remote_invalidation` payload carrying `committed_billing_ops`.
        let op2_id = auth_a
            .pending_overlay
            .get("ak_p12")
            .unwrap()
            .keys()
            .next()
            .unwrap()
            .clone();
        let msg = serde_json::json!({
            "origin": "worker-b",
            "keys": [format!("{APIKEY_AUTH_PREFIX}{key_hash}")],
            "prefixes": [APIKEY_AUTH_PREFIX],
            "committed_billing_ops": [["ak_p12", op2_id]],
        })
        .to_string();
        cache_a.apply_remote_invalidation(&msg);
        assert!(auth_a.pending_overlay.get("ak_p12").is_none());

        if let Some(mut rconn) = cache_a.state_redis_connection() {
            for sfx in [
                BILLING_DIRTY_SET_KEY.to_string(),
                BILLING_INFLIGHT_ZSET_KEY.to_string(),
                format!("{BILLING_DELTA_HASH_PREFIX}ak_p12"),
                format!("{BILLING_INFLIGHT_PREFIX}ak_p12"),
            ] {
                let _: Option<i64> = cache_a
                    .state_redis_op(async {
                        redis::cmd("DEL")
                            .arg(cache_a.redis_key(&sfx))
                            .query_async(&mut rconn)
                            .await
                    })
                    .await;
            }
        }
        pg.cleanup().await;
    }

    #[tokio::test]
    async fn p1_3_mixed_duplicate_and_new_key_batch_invalidates_both_keys() {
        let Some(pg) = IsolatedPgSchema::open("auth_p1_3_mixed", 4).await else {
            return;
        };
        let base_ms: u64 = 1_800_000_000_000;
        let secret = resolve_api_key_hash_secret(None);
        let h_dup = hmac_sha256_hex(secret.as_bytes(), b"sk-p13-dup");
        let h_new = hmac_sha256_hex(secret.as_bytes(), b"sk-p13-new");
        {
            let client = pg.pool.get().await.unwrap();
            client
                .batch_execute(
                    "CREATE TABLE IF NOT EXISTS users (id TEXT PRIMARY KEY, role TEXT, status TEXT, concurrency INTEGER DEFAULT 5, deleted_at TEXT);
                     CREATE TABLE IF NOT EXISTS groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                     CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY, name TEXT, key TEXT, key_hash TEXT, key_prefix TEXT, key_suffix TEXT, status TEXT, user_id TEXT, group_id BIGINT, max_concurrency INTEGER, quota DOUBLE PRECISION, quota_used DOUBLE PRECISION, rate_limit_5h DOUBLE PRECISION, rate_limit_1d DOUBLE PRECISION, rate_limit_7d DOUBLE PRECISION, usage_5h DOUBLE PRECISION, usage_1d DOUBLE PRECISION, usage_7d DOUBLE PRECISION, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests BIGINT, quota_requests_used BIGINT, rpm INTEGER, requests BIGINT DEFAULT 0, tokens_in BIGINT DEFAULT 0, tokens_out BIGINT DEFAULT 0, cache_read_tokens BIGINT DEFAULT 0, cache_creation_tokens BIGINT DEFAULT 0, owner_id TEXT, permission_tier TEXT, pool_binding_mode TEXT, default_pool_id TEXT, api_endpoint_id TEXT, allowed_endpoints TEXT, allowed_gemini_envs TEXT, created_at TEXT, updated_at TEXT, last_used_at TEXT);
                     CREATE TABLE IF NOT EXISTS api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);
                     INSERT INTO users (id, role, status, concurrency) VALUES ('u_p13', 'user', 'active', 5);
                     INSERT INTO groups (id, rate_multiplier) VALUES (1, 1.0);",
                )
                .await
                .unwrap();
            client
                .execute(
                    "INSERT INTO api_keys (id, name, key_hash, status, user_id, group_id, quota, quota_used, quota_requests, quota_requests_used)
                     VALUES ('ak_p13_dup', 'dup', $1, 'active', 'u_p13', 1, 100.0, 0.0, 10, 0),
                            ('ak_p13_new', 'new', $2, 'active', 'u_p13', 1, 100.0, 0.0, 10, 0)",
                    &[&h_dup, &h_new],
                )
                .await
                .unwrap();
        }
        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let auth = GatewayAuthStore::new(pg.db(), Arc::clone(&cache), AuthStoreConfig::default());

        // Populate stale L1 for ak_p13_dup and pre-commit op-dup-already-in-pg.
        assert!(
            auth.authenticate_api_key("sk-p13-dup")
                .await
                .unwrap()
                .is_some()
        );
        let l1_dup_key = format!("{APIKEY_AUTH_PREFIX}{h_dup}");
        assert!(cache.get_l1_raw(&l1_dup_key).is_some());

        let dup_acc = AccumulatedBillingDelta {
            key_id: "ak_p13_dup".to_string(),
            requests: 1,
            quota_requests_used: 1,
            cost_usd: 1.0,
            last_used_at: Some(ms_to_iso(base_ms)),
            ..Default::default()
        };
        let new_acc = AccumulatedBillingDelta {
            key_id: "ak_p13_new".to_string(),
            requests: 1,
            quota_requests_used: 1,
            cost_usd: 1.0,
            last_used_at: Some(ms_to_iso(base_ms)),
            ..Default::default()
        };
        auth.commit_billing_ops_to_db(
            &[("op-dup-already".to_string(), dup_acc.clone())],
            &ms_to_iso(base_ms),
            false,
        )
        .await
        .unwrap();

        // Now flush a mixed batch containing the already-committed dup op + new op.
        auth.accumulate_local_dirty_with_op("op-dup-already", &dup_acc);
        auth.accumulate_local_dirty_with_op("op-new-fresh", &new_acc);
        let rep = auth.flush_pending_billing(50).await.unwrap();
        assert_eq!(rep.flushed, 2);

        // Stale L1 for `ak_p13_dup` MUST have been invalidated even though PG `RETURNING` omitted it!
        assert!(cache.get_l1_raw(&l1_dup_key).is_none());
        let rec_dup = auth
            .authenticate_api_key("sk-p13-dup")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rec_dup.effective_quota_requests_used(), 1);

        pg.cleanup().await;
    }

    #[tokio::test]
    async fn p1_5_two_cache_workers_propagate_l2_bypass_so_peer_avoids_stale_redis_l2() {
        let Some(pg) = IsolatedPgSchema::open("auth_p1_5_peer_l2", 4).await else {
            return;
        };
        let redis_url = std::env::var("VM2API_TEST_REDIS_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let Some(redis_url) = redis_url else {
            pg.cleanup().await;
            return;
        };
        let base_ms: u64 = 1_800_000_000_000;
        let secret = resolve_api_key_hash_secret(None);
        let raw_key = "sk-p15-peer-l2";
        let key_hash = hmac_sha256_hex(secret.as_bytes(), raw_key.as_bytes());
        {
            let client = pg.pool.get().await.unwrap();
            client
                .batch_execute(
                    "CREATE TABLE IF NOT EXISTS users (id TEXT PRIMARY KEY, role TEXT, status TEXT, concurrency INTEGER DEFAULT 5, deleted_at TEXT);
                     CREATE TABLE IF NOT EXISTS groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                     CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY, name TEXT, key TEXT, key_hash TEXT, key_prefix TEXT, key_suffix TEXT, status TEXT, user_id TEXT, group_id BIGINT, max_concurrency INTEGER, quota DOUBLE PRECISION, quota_used DOUBLE PRECISION, rate_limit_5h DOUBLE PRECISION, rate_limit_1d DOUBLE PRECISION, rate_limit_7d DOUBLE PRECISION, usage_5h DOUBLE PRECISION, usage_1d DOUBLE PRECISION, usage_7d DOUBLE PRECISION, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests BIGINT, quota_requests_used BIGINT, rpm INTEGER, requests BIGINT DEFAULT 0, tokens_in BIGINT DEFAULT 0, tokens_out BIGINT DEFAULT 0, cache_read_tokens BIGINT DEFAULT 0, cache_creation_tokens BIGINT DEFAULT 0, owner_id TEXT, permission_tier TEXT, pool_binding_mode TEXT, default_pool_id TEXT, api_endpoint_id TEXT, allowed_endpoints TEXT, allowed_gemini_envs TEXT, created_at TEXT, updated_at TEXT, last_used_at TEXT);
                     CREATE TABLE IF NOT EXISTS api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);
                     INSERT INTO users (id, role, status, concurrency) VALUES ('u_p15', 'user', 'active', 5);
                     INSERT INTO groups (id, rate_multiplier) VALUES (1, 1.0);",
                )
                .await
                .unwrap();
            client
                .execute(
                    "INSERT INTO api_keys (id, name, key_hash, status, user_id, group_id, quota, quota_used, quota_requests, quota_requests_used)
                     VALUES ('ak_p15', 'p15', $1, 'active', 'u_p15', 1, 10.0, 0.0, 1, 0)",
                    &[&key_hash],
                )
                .await
                .unwrap();
        }

        let prefix = format!("test_r9_p15_{}:", uuid::Uuid::new_v4().simple());
        // Worker B has live Redis; warm stale `used=0, active` into BOTH Worker B's L1 and Redis L2!
        let cache_b = Arc::new(
            GatewayCache::connect(GatewayCacheConfig {
                key_prefix: prefix.clone(),
                redis_url: Some(redis_url),
                ..GatewayCacheConfig::default()
            })
            .await,
        );
        let auth_b =
            GatewayAuthStore::new(pg.db(), Arc::clone(&cache_b), AuthStoreConfig::default());
        let pre_b = auth_b.authenticate_api_key(raw_key).await.unwrap().unwrap();
        assert_eq!(pre_b.status.as_str(), "active");
        assert_eq!(pre_b.effective_quota_requests_used(), 0);

        let pg_url = std::env::var("VM2API_TEST_PG_URL").unwrap();
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let listener_handle =
            crate::cache::spawn_pg_notify_listener(pg_url, Arc::clone(&cache_b), shutdown_rx);
        // Wait until Worker B's PG LISTEN connection is active (`ping` notify roundtrip).
        {
            let client = pg.pool.get().await.unwrap();
            let mut connected = false;
            for _ in 0..40 {
                let probe = serde_json::json!({
                    "origin": "probe-wait",
                    "keys": [],
                    "prefixes": [format!("probe:{}", uuid::Uuid::new_v4().simple())],
                })
                .to_string();
                let before = cache_b.invalidation_count();
                let _ = client
                    .execute(
                        "SELECT pg_notify($1, $2)",
                        &[&crate::cache::PG_NOTIFY_CHANNEL, &probe],
                    )
                    .await;
                for _ in 0..10 {
                    if cache_b.invalidation_count() > before {
                        connected = true;
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                if connected {
                    break;
                }
            }
            assert!(
                connected,
                "PG notify listener on Worker B did not become ready in time"
            );
        }

        // Worker A's Redis is broken, so Worker A commits exhaustion to PG and fails L2 DEL,
        // automatically propagating `bypass_l2_keys` over real PG NOTIFY to Worker B.
        let cache_a = Arc::new(GatewayCache::new(GatewayCacheConfig {
            key_prefix: prefix,
            redis_url: Some("redis://127.0.0.1:1".to_string()),
            ..GatewayCacheConfig::default()
        }));
        let auth_a =
            GatewayAuthStore::new(pg.db(), Arc::clone(&cache_a), AuthStoreConfig::default());
        auth_a
            .record_billing_delta(BillingDelta {
                api_key_id: CompactString::const_new("ak_p15"),
                requests: 1,
                cost_usd: 1.0,
                now_ms: base_ms,
                force_sync_flush: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(auth_a.is_l2_bypassed(&key_hash));

        // Poll up to 2s for Worker B's real PG LISTEN task to receive A's `bypass_l2_keys` while L2 Redis STILL holds stale `used=0`.
        let cache_key = format!("{APIKEY_AUTH_PREFIX}{key_hash}");
        let mut peer_bypassed = false;
        for _ in 0..200 {
            if auth_b.is_l2_bypassed(&key_hash) {
                peer_bypassed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            peer_bypassed,
            "Worker B did not receive bypass_l2_keys via real PG NOTIFY"
        );

        let post_b = auth_b.authenticate_api_key(raw_key).await.unwrap().unwrap();
        assert_eq!(post_b.effective_quota_requests_used(), 1);
        assert_eq!(post_b.status.as_str(), "quota_exhausted");

        let _ = shutdown_tx.send(true);
        listener_handle.abort();
        let _ = cache_b
            .invalidate_key_checked(&cache_key, &[APIKEY_DOMAIN_PREFIX, APIKEY_AUTH_PREFIX])
            .await;
        pg.cleanup().await;
    }

    #[tokio::test]
    async fn direct_pg_flush_marks_ops_in_flight_so_mvcc_auth_never_double_counts() {
        let Some(pg) = IsolatedPgSchema::open("auth_direct_pg_mvcc", 4).await else {
            return;
        };

        let key_id = "k-direct-pg-mvcc";
        let raw_key = "sk-direct-pg-mvcc";
        let secret = resolve_api_key_hash_secret(None);
        let key_hash = hmac_sha256_hex(secret.as_bytes(), raw_key.as_bytes());
        let now_ms = current_time_ms();
        let now_iso = ms_to_iso(now_ms);
        {
            let client = pg.pool.get().await.unwrap();
            client
                .batch_execute(
                    "CREATE TABLE IF NOT EXISTS users (id TEXT PRIMARY KEY, role TEXT, status TEXT, concurrency INTEGER DEFAULT 5, deleted_at TEXT);
                     CREATE TABLE IF NOT EXISTS groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                     CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY, name TEXT, key TEXT, key_hash TEXT, key_prefix TEXT, key_suffix TEXT, status TEXT, user_id TEXT, group_id BIGINT, max_concurrency INTEGER, quota DOUBLE PRECISION, quota_used DOUBLE PRECISION, rate_limit_5h DOUBLE PRECISION, rate_limit_1d DOUBLE PRECISION, rate_limit_7d DOUBLE PRECISION, usage_5h DOUBLE PRECISION, usage_1d DOUBLE PRECISION, usage_7d DOUBLE PRECISION, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests BIGINT, quota_requests_used BIGINT, rpm INTEGER, requests BIGINT DEFAULT 0, tokens_in BIGINT DEFAULT 0, tokens_out BIGINT DEFAULT 0, cache_read_tokens BIGINT DEFAULT 0, cache_creation_tokens BIGINT DEFAULT 0, owner_id TEXT, permission_tier TEXT, pool_binding_mode TEXT, default_pool_id TEXT, api_endpoint_id TEXT, allowed_endpoints TEXT, allowed_gemini_envs TEXT, created_at TEXT, updated_at TEXT, last_used_at TEXT);
                     CREATE TABLE IF NOT EXISTS api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);
                     INSERT INTO users (id, role, status, concurrency) VALUES ('u_direct_mvcc', 'user', 'active', 5);
                     INSERT INTO groups (id, rate_multiplier) VALUES (1, 1.0);",
                )
                .await
                .unwrap();
            client
                .execute(
                    "INSERT INTO api_keys (id, name, key_hash, key_prefix, status, user_id, group_id, quota, quota_used, quota_requests, quota_requests_used, requests, created_at, updated_at)
                     VALUES ($1, 'direct-mvcc', $2, 'sk-', 'active', 'u_direct_mvcc', 1, 100.0, 0.0, 5, 0, 0, $3, $3)",
                    &[&key_id, &key_hash, &now_iso],
                )
                .await
                .unwrap();
        }

        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let auth = GatewayAuthStore::new(pg.db(), cache, AuthStoreConfig::default());

        // 1. Locally stage an op (starts with handed_off = false).
        let delta = BillingDelta {
            api_key_id: CompactString::from(key_id),
            requests: 1,
            tokens_in: 10,
            tokens_out: 5,
            cost_usd: 0.25,
            now_ms,
            force_sync_flush: true,
            ..Default::default()
        };
        assert!(auth.stage_billing_overlay(&delta));
        let staged_ops: Vec<(String, AccumulatedBillingDelta)> = auth
            .pending_overlay
            .get(key_id)
            .map(|m| {
                m.iter()
                    .map(|(id, entry)| (id.clone(), entry.delta.clone()))
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(staged_ops.len(), 1);

        // 2. Simulate the exact commit-before-retire window in direct PG flush:
        //    `mark_ops_in_flight_for_commit` + `commit_billing_ops_to_db` WITHOUT `retire_local_overlay_ops`.
        auth.mark_ops_in_flight_for_commit(&staged_ops);
        auth.commit_billing_ops_to_db(&staged_ops, &now_iso, true)
            .await
            .unwrap();

        // 3. Cold auth read between PG commit and overlay retirement must reconcile via MVCC and read 1 (not 2!).
        let rec = auth.authenticate_api_key(raw_key).await.unwrap().unwrap();
        assert_eq!(rec.effective_quota_requests_used(), 1);
        assert!((rec.quota_used - 0.25).abs() < 1e-9);
        assert!(auth.pending_overlay.get(key_id).is_none());

        pg.cleanup().await;
    }

    #[tokio::test]
    async fn acquire_key_and_user_concurrency_cancel_mid_user_slot_releases_key_slot_immediately() {
        let db = StoreDatabase::Postgres(
            build_pg_pool("postgresql://postgres:postgres@127.0.0.1:1/vm2api", 2).unwrap(),
        );
        let auth = GatewayAuthStore::new(
            db,
            Arc::new(GatewayCache::new(GatewayCacheConfig::default())),
            AuthStoreConfig::default(),
        );
        let entered = Arc::new(tokio::sync::Notify::new());
        let gate = Arc::new(tokio::sync::Notify::new());

        let auth_task = Arc::clone(&auth);
        let entered_task = Arc::clone(&entered);
        let gate_task = Arc::clone(&gate);
        let mut fut = Box::pin(async move {
            auth_task
                .acquire_key_and_user_concurrency_inner(
                    "ak_cancel_conc",
                    1,
                    Some("u_cancel_conc"),
                    1,
                    Some((entered_task.as_ref(), gate_task.as_ref())),
                )
                .await
        });

        let notified = entered.notified();
        tokio::select! {
            _ = &mut fut => panic!("paused acquire finished unexpectedly"),
            _ = notified => {}
        }
        assert_eq!(
            auth.active_concurrency_counts("ak_cancel_conc", Some("u_cancel_conc"))
                .await,
            (1, 0),
            "key slot must be held while paused before user slot"
        );

        // Cancel/drop the in-flight concurrency future without opening the gate.
        drop(fut);

        assert_eq!(
            auth.active_concurrency_counts("ak_cancel_conc", Some("u_cancel_conc"))
                .await,
            (0, 0),
            "dropping in-flight concurrency acquire must immediately release key slot"
        );

        let next_permit = auth
            .acquire_key_and_user_concurrency("ak_cancel_conc", 1, Some("u_cancel_conc"), 1)
            .await
            .expect("follow-up acquire must succeed immediately without 429");
        drop(next_permit);
    }

    #[tokio::test]
    async fn check_and_incr_rpm_atomic_limit_and_rollback_with_optional_redis() {
        let redis_url = std::env::var("VM2API_TEST_REDIS_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let prefix = format!("test_rpm_lua_{}:", uuid::Uuid::new_v4().simple());
        let cache = if let Some(url) = redis_url {
            Arc::new(
                GatewayCache::connect(GatewayCacheConfig {
                    key_prefix: prefix,
                    redis_url: Some(url),
                    ..GatewayCacheConfig::default()
                })
                .await,
            )
        } else {
            Arc::new(GatewayCache::new(GatewayCacheConfig::default()))
        };
        let db = StoreDatabase::Postgres(
            build_pg_pool("postgresql://postgres:postgres@127.0.0.1:1/vm2api", 2).unwrap(),
        );
        let auth = GatewayAuthStore::new(db, cache, AuthStoreConfig::default());
        let now_ms = current_time_ms();

        let r1 = auth
            .check_and_incr_rpm("ak_atomic_rpm", 1, now_ms)
            .await
            .unwrap();
        assert!(r1.allowed && r1.current == 1 && r1.reset_at_ms > 0);
        let r2 = auth
            .check_and_incr_rpm("ak_atomic_rpm", 1, now_ms)
            .await
            .unwrap();
        assert!(!r2.allowed && r2.current == 1 && r2.retry_after_sec >= 1);
        assert_eq!(auth.peek_rpm_count("ak_atomic_rpm", now_ms).await, 1);

        auth.rollback_rpm("ak_atomic_rpm", r1.reset_at_ms).await;
        assert_eq!(auth.peek_rpm_count("ak_atomic_rpm", now_ms).await, 0);
        let r3 = auth
            .check_and_incr_rpm("ak_atomic_rpm", 1, now_ms)
            .await
            .unwrap();
        assert!(r3.allowed && r3.current == 1);
        auth.rollback_rpm("ak_atomic_rpm", r3.reset_at_ms).await;
    }

    #[tokio::test]
    async fn rpm_rollback_targets_charging_backend_when_redis_recovers() {
        let redis_url = std::env::var("VM2API_TEST_REDIS_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let Some(redis_url) = redis_url else {
            return;
        };

        let prefix = format!("test_rpm_backend_rb_{}:", uuid::Uuid::new_v4().simple());
        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig {
            key_prefix: prefix,
            ..GatewayCacheConfig::default()
        }));
        let db = StoreDatabase::Postgres(
            build_pg_pool("postgresql://postgres:postgres@127.0.0.1:1/vm2api", 2).unwrap(),
        );
        let auth = GatewayAuthStore::new(db, Arc::clone(&cache), AuthStoreConfig::default());
        let now_ms = current_time_ms();
        let key_id = "ak_rpm_recover";

        // 1. Redis unavailable -> charges local counter & returns Local reservation.
        let local_charge = auth.check_and_incr_rpm(key_id, 5, now_ms).await.unwrap();
        assert!(local_charge.allowed);
        let local_res = local_charge.reservation_for_rollback().unwrap();
        assert_eq!(local_res.backend, RpmChargeBackend::Local);
        assert_eq!(auth.peek_rpm_count(key_id, now_ms).await, 1);

        // 2. Redis recovers -> next charge hits Redis & returns Redis reservation.
        cache.connect_state_redis(&redis_url).await.unwrap();
        let redis_charge = auth.check_and_incr_rpm(key_id, 5, now_ms).await.unwrap();
        assert!(redis_charge.allowed);
        let redis_res = redis_charge.reservation_for_rollback().unwrap();
        assert_eq!(redis_res.backend, RpmChargeBackend::Redis);
        assert_eq!(redis_charge.current, 1);
        assert_eq!(auth.peek_rpm_count(key_id, now_ms).await, 1);

        // 3. Roll back the earlier Local reservation AFTER Redis recovered:
        //    must decrement ONLY local_rpm (to 0) and leave Redis count at 1!
        auth.rollback_rpm_reservation(key_id, local_res).await;
        assert_eq!(auth.peek_rpm_count(key_id, now_ms).await, 1);
        let local_key = format!("key:{key_id}:{}", local_res.bucket);
        assert_eq!(auth.local_rpm.get(&local_key).map(|e| e.0), Some(0));

        // 4. Roll back the Redis reservation -> decrements Redis count cleanly to 0.
        auth.rollback_rpm_reservation(key_id, redis_res).await;
        assert_eq!(auth.peek_rpm_count(key_id, now_ms).await, 0);
    }
}

const CLIENT_MODEL_SQL: &str =
    "COALESCE(NULLIF(model, ''), NULLIF(requested_model, ''), NULLIF(upstream_model, ''))";
const KEY_SELF_MODELS: usize = 50;
const KEY_SELF_RECENT_MAX: usize = 100;

struct RawKeyPeriodRow {
    model: Option<String>,
    band: usize,
    requests: i64,
    input_tokens: i64,
    output_tokens: i64,
    cache_read_tokens: i64,
    cache_creation_tokens: i64,
    cost: f64,
}

fn round_cost_6(v: f64) -> f64 {
    (v * 1_000_000.0).round() / 1_000_000.0
}

fn fold_key_period_rows(
    sorted_periods: &[KeyUsagePeriodSpec],
    rows: &[RawKeyPeriodRow],
) -> BTreeMap<String, KeyUsagePeriodBucket> {
    let mut out = BTreeMap::new();
    for (idx, period) in sorted_periods.iter().enumerate() {
        let mut bucket = KeyUsagePeriodBucket {
            since: period.since.clone(),
            ..Default::default()
        };
        let mut by_model: HashMap<Option<String>, KeyUsagePeriodModel> = HashMap::new();
        for row in rows {
            if row.band > idx {
                continue;
            }
            bucket.requests += row.requests;
            bucket.input_tokens += row.input_tokens;
            bucket.output_tokens += row.output_tokens;
            bucket.cache_read_tokens += row.cache_read_tokens;
            bucket.cache_creation_tokens += row.cache_creation_tokens;
            bucket.total_tokens += row.input_tokens
                + row.output_tokens
                + row.cache_read_tokens
                + row.cache_creation_tokens;
            bucket.cost = round_cost_6(bucket.cost + row.cost);

            let entry = by_model
                .entry(row.model.clone())
                .or_insert_with(|| KeyUsagePeriodModel {
                    model: row.model.clone(),
                    ..Default::default()
                });
            entry.requests += row.requests;
            entry.input_tokens += row.input_tokens;
            entry.output_tokens += row.output_tokens;
            entry.cache_read_tokens += row.cache_read_tokens;
            entry.cache_creation_tokens += row.cache_creation_tokens;
            entry.total_tokens += row.input_tokens
                + row.output_tokens
                + row.cache_read_tokens
                + row.cache_creation_tokens;
            entry.cost = round_cost_6(entry.cost + row.cost);
        }
        let mut models: Vec<KeyUsagePeriodModel> = by_model.into_values().collect();
        models.sort_by(|a, b| {
            b.cost
                .total_cmp(&a.cost)
                .then_with(|| b.requests.cmp(&a.requests))
        });
        models.truncate(KEY_SELF_MODELS);
        bucket.models = models;
        out.insert(period.name.clone(), bucket);
    }
    out
}

async fn query_key_usage_periods_pg(
    pool: &deadpool_postgres::Pool,
    key_id: &str,
    sorted_periods: &[KeyUsagePeriodSpec],
) -> Result<Vec<RawKeyPeriodRow>, StoreError> {
    let client = pool
        .get()
        .await
        .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
    let mut params_str: Vec<String> = Vec::with_capacity(sorted_periods.len() + 2);
    let mut bands = String::new();
    for (i, p) in sorted_periods.iter().enumerate() {
        params_str.push(p.since.clone());
        if i > 0 {
            bands.push(' ');
        }
        bands.push_str(&format!(
            "WHEN created_at >= ${}::text THEN {i}",
            params_str.len()
        ));
    }
    params_str.push(key_id.to_owned());
    let key_idx = params_str.len();
    params_str.push(
        sorted_periods
            .last()
            .map(|p| p.since.clone())
            .unwrap_or_default(),
    );
    let earliest_idx = params_str.len();

    let sql = format!(
        "SELECT {CLIENT_MODEL_SQL} AS model,
                (CASE {bands} END)::bigint AS band,
                COUNT(*)::bigint AS requests,
                COALESCE(SUM(input_tokens), 0)::bigint AS input_tokens,
                COALESCE(SUM(output_tokens), 0)::bigint AS output_tokens,
                COALESCE(SUM(cache_read_tokens), 0)::bigint AS cache_read_tokens,
                COALESCE(SUM(cache_creation_tokens), 0)::bigint AS cache_creation_tokens,
                COALESCE(SUM(actual_cost), 0.0)::double precision AS cost
         FROM usage_logs
         WHERE api_key_id = ${key_idx}::text AND created_at >= ${earliest_idx}::text
         GROUP BY 1, 2"
    );
    let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params_str
        .iter()
        .map(|s| s as &(dyn tokio_postgres::types::ToSql + Sync))
        .collect();
    let rows = client
        .query(&sql, &param_refs)
        .await
        .map_err(|e| StoreError::Database(e.to_string()))?;
    Ok(rows
        .into_iter()
        .map(|r| RawKeyPeriodRow {
            model: r.get(0),
            band: r.get::<_, Option<i64>>(1).unwrap_or(i64::MAX).max(0) as usize,
            requests: r.get(2),
            input_tokens: r.get(3),
            output_tokens: r.get(4),
            cache_read_tokens: r.get(5),
            cache_creation_tokens: r.get(6),
            cost: r.get(7),
        })
        .collect())
}

async fn query_key_recent_requests_pg(
    pool: &deadpool_postgres::Pool,
    key_id: &str,
    limit: usize,
    before: Option<&KeyRecentCursor>,
) -> Result<KeyRecentRequestsPage, StoreError> {
    let client = pool
        .get()
        .await
        .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
    let mut str_params = vec![key_id.to_owned()];
    let mut where_parts = vec!["api_key_id = $1::text".to_owned()];
    if let Some(cur) = before {
        if let Some(id) = cur.id.as_ref().filter(|s| !s.is_empty()) {
            str_params.push(cur.created_at.clone());
            let ts_idx = str_params.len();
            str_params.push(id.clone());
            let id_idx = str_params.len();
            where_parts.push(format!("created_at <= ${ts_idx}::text"));
            where_parts.push(format!(
                "(created_at < ${ts_idx}::text OR (created_at = ${ts_idx}::text AND id < ${id_idx}::text))"
            ));
        } else {
            str_params.push(cur.created_at.clone());
            let ts_idx = str_params.len();
            where_parts.push(format!("created_at < ${ts_idx}::text"));
        }
    }
    let limit_i64 = (limit + 1) as i64;
    let limit_idx = str_params.len() + 1;
    let sql = format!(
        "SELECT id, request_id, created_at, {CLIENT_MODEL_SQL} AS model,
                status::bigint, error_code,
                COALESCE(input_tokens, 0)::bigint, COALESCE(output_tokens, 0)::bigint,
                COALESCE(cache_read_tokens, 0)::bigint, COALESCE(cache_creation_tokens, 0)::bigint,
                actual_cost::double precision, duration_ms::bigint
         FROM usage_logs
         WHERE {}
         ORDER BY created_at DESC, id DESC
         LIMIT ${limit_idx}::bigint",
        where_parts.join(" AND ")
    );
    let mut params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = str_params
        .iter()
        .map(|s| s as &(dyn tokio_postgres::types::ToSql + Sync))
        .collect();
    params.push(&limit_i64);

    let rows = client
        .query(&sql, &params)
        .await
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let mut all: Vec<KeyRecentRequestRow> = rows
        .into_iter()
        .map(|r| KeyRecentRequestRow {
            id: r.get(0),
            request_id: r.get(1),
            created_at: r.get(2),
            model: r.get(3),
            status: r.get(4),
            error_code: r.get(5),
            input_tokens: r.get(6),
            output_tokens: r.get(7),
            cache_read_tokens: r.get(8),
            cache_creation_tokens: r.get(9),
            actual_cost: r.get(10),
            duration_ms: r.get(11),
        })
        .collect();
    let has_more = all.len() > limit;
    all.truncate(limit);
    let next = if has_more {
        all.last().map(|last| KeyRecentCursor {
            created_at: last.created_at.clone(),
            id: Some(last.id.clone()),
        })
    } else {
        None
    };
    Ok(KeyRecentRequestsPage {
        items: all,
        has_more,
        next,
    })
}
