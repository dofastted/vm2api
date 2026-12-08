use crate::cache::GatewayCache;
use crate::crypto::{constant_time_eq, hmac_sha256_hex, sha256_hex};
use crate::db::StoreDatabase;
use crate::error::StoreError;
use crate::models::{ApiKeyAuthRecord, BillingDelta, ConcurrencyPermit, WindowQuotaState};
use crate::traits::AuthStore;
use async_trait::async_trait;
use chrono::{DateTime, TimeZone, Utc};
use compact_str::CompactString;
use dashmap::DashMap;
use parking_lot::Mutex;
use redis::Script;
use scheduler_proto::PoolId;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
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

const DEFAULT_API_KEY_L1_TTL_MS: u64 = 15_000;
const DEFAULT_API_KEY_L2_TTL_MS: u64 = 300_000;
const DEFAULT_API_KEY_NEG_TTL_MS: u64 = 30_000;
const DEFAULT_SLOT_TTL_SEC: u64 = 300;
const DEFAULT_INFLIGHT_LEASE_MS: u64 = 30_000;
const CACHE_SCHEMA_VERSION: u32 = 1;

// Exact Lua scripts matching `src/lib/cache/billing-cache.mjs` & `concurrency-cache.mjs`.
const ACCUMULATE_KEY_USAGE_LUA: &str = r#"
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
"#;

const CLAIM_KEY_USAGE_LUA: &str = r#"
local deltaKey = KEYS[1]
local inflightKey = KEYS[2]
local dirtyKey = KEYS[3]
local inflightZset = KEYS[4]
local keyId = ARGV[1]
local nowMs = tonumber(ARGV[2]) or 0
local leaseUntil = tonumber(ARGV[3]) or 0

local existingLease = redis.call('ZSCORE', inflightZset, keyId)
if existingLease and tonumber(existingLease) > nowMs then
  return {}
end

local deltaVals = redis.call('HGETALL', deltaKey)
for i = 1, #deltaVals, 2 do
  local f = deltaVals[i]
  local v = deltaVals[i + 1]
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
if #deltaVals > 0 then
  redis.call('DEL', deltaKey)
end
redis.call('SREM', dirtyKey, keyId)

local vals = redis.call('HGETALL', inflightKey)
if #vals > 0 then
  redis.call('PERSIST', inflightKey)
  redis.call('ZADD', inflightZset, leaseUntil, keyId)
  redis.call('PERSIST', inflightZset)
  return vals
end
redis.call('DEL', inflightKey)
redis.call('ZREM', inflightZset, keyId)
return {}
"#;

const RECLAIM_KEY_USAGE_LUA: &str = r#"
local deltaKey = KEYS[1]
local inflightKey = KEYS[2]
local dirtyKey = KEYS[3]
local inflightZset = KEYS[4]
local keyId = ARGV[1]

local vals = redis.call('HGETALL', inflightKey)
if #vals > 0 then
  for i = 1, #vals, 2 do
    local f = vals[i]
    local v = vals[i + 1]
    if f == 'last_used_at' then
      local prev = redis.call('HGET', deltaKey, f)
      if (not prev) or (v > prev) then
        redis.call('HSET', deltaKey, f, v)
      end
    else
      local num = tonumber(v) or 0
      if num ~= 0 then
        redis.call('HINCRBYFLOAT', deltaKey, f, num)
      end
    end
  end
  redis.call('PERSIST', deltaKey)
  redis.call('SADD', dirtyKey, keyId)
  redis.call('PERSIST', dirtyKey)
end
redis.call('DEL', inflightKey)
redis.call('ZREM', inflightZset, keyId)
return #vals > 0 and 1 or 0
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

fn accumulate_key_usage_script() -> &'static Script {
    static SCRIPT: OnceLock<Script> = OnceLock::new();
    SCRIPT.get_or_init(|| Script::new(ACCUMULATE_KEY_USAGE_LUA))
}

fn claim_key_usage_script() -> &'static Script {
    static SCRIPT: OnceLock<Script> = OnceLock::new();
    SCRIPT.get_or_init(|| Script::new(CLAIM_KEY_USAGE_LUA))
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

#[derive(Clone, Debug, Serialize, Deserialize)]
struct VersionedCacheEnvelope<T> {
    v: u32,
    data: T,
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

/// Extract `(quota_requests, quota_requests_used)` from `ApiKeyAuthRecord::tier_policy`.
pub fn extract_request_quota(rec: &ApiKeyAuthRecord) -> (i64, i64) {
    let Some(tp) = rec.tier_policy.as_ref().and_then(|v| v.as_object()) else {
        return (0, 0);
    };
    let limit = tp
        .get("quota_requests")
        .and_then(|v| v.as_i64().or_else(|| v.as_u64().map(|u| u as i64)))
        .unwrap_or(0)
        .max(0);
    let used = tp
        .get("quota_requests_used")
        .and_then(|v| v.as_i64().or_else(|| v.as_u64().map(|u| u as i64)))
        .unwrap_or(0)
        .max(0);
    (limit, used)
}

fn add_request_quota_used(rec: &mut ApiKeyAuthRecord, delta: i64) -> (i64, i64) {
    let (limit, base_used) = extract_request_quota(rec);
    let next_used = base_used.saturating_add(delta).max(0);
    if delta != 0 {
        if let Some(obj) = rec.tier_policy.as_mut().and_then(|v| v.as_object_mut()) {
            obj.insert(
                "quota_requests_used".to_string(),
                serde_json::Value::from(next_used),
            );
        }
    }
    (limit, next_used)
}

fn is_api_key_expired(rec: &ApiKeyAuthRecord, now_ms: u64) -> bool {
    let Some(raw) = rec
        .tier_policy
        .as_ref()
        .and_then(|v| v.get("expires_at"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    parse_iso_to_ms(raw).is_some_and(|exp_ms| exp_ms <= now_ms)
}

/// Check static status, expiration, request-count quota, USD quota, and open 5h/1d/7d rolling spend windows.
pub fn check_api_key_quota(rec: &ApiKeyAuthRecord, now_ms: u64) -> QuotaCheckVerdict {
    let (req_limit, req_used) = extract_request_quota(rec);
    if rec.status != "active" {
        if rec.status == "quota_exhausted" {
            let usd_exhausted = rec
                .quota_limit
                .is_some_and(|lim| lim > 0.0 && rec.quota_used >= lim);
            if !usd_exhausted && req_limit > 0 && req_used >= req_limit {
                return QuotaCheckVerdict::UsdQuotaExhausted {
                    limit: req_limit as f64,
                    used: req_used as f64,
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
    if is_api_key_expired(rec, now_ms) {
        return QuotaCheckVerdict::StatusDisabled {
            status: "expired".to_string(),
        };
    }
    if req_limit > 0 && req_used >= req_limit {
        return QuotaCheckVerdict::UsdQuotaExhausted {
            limit: req_limit as f64,
            used: req_used as f64,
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
    #[serde(default)]
    user: String,
    #[serde(default)]
    role: String,
    #[serde(default)]
    exp: u64,
}

#[derive(Default)]
struct PanelSessionsCache {
    mtime: Option<SystemTime>,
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

/// Concrete production `AuthStore` supporting L1 (`DashMap`) + L2 Redis + PG18 / SQLite,
/// rolling 5h/1d/7d windows, distributed concurrency slots, two-phase Redis Lua billing
/// write-behind, and synchronous cap-hit immediate flush + invalidation.
pub struct GatewayAuthStore {
    db: StoreDatabase,
    cache: Arc<GatewayCache>,
    hash_secret: String,
    master_api_key: Option<String>,
    panel_sessions_file: Option<PathBuf>,
    panel_sessions_cache: Arc<Mutex<PanelSessionsCache>>,
    l1_ttl: Duration,
    l2_ttl: Duration,
    neg_ttl: Duration,
    slot_ttl_sec: u64,
    inflight_lease_ms: u64,
    write_behind_enabled: bool,
    /// Latest known record per `key_id` (updated on auth + local billing overlays).
    key_snapshots: Arc<DashMap<String, ApiKeyAuthRecord>>,
    /// Unflushed local billing delta overlay per `key_id` (for instant read-your-writes).
    pending_overlay: Arc<DashMap<String, AccumulatedBillingDelta>>,
    /// Local dirty queue fallback when Redis is absent or transiently unavailable.
    local_dirty_queue: Arc<DashMap<String, AccumulatedBillingDelta>>,
    /// Keys whose Redis claim/reclaim needs recovery on the next pass.
    pending_recover_keys: Arc<Mutex<HashSet<String>>>,
    /// In-process concurrency slots (`key_id` -> `slot_token -> expires_at`).
    local_slots: Arc<DashMap<String, HashMap<String, Instant>>>,
    slot_seq: AtomicU64,
}

impl GatewayAuthStore {
    pub fn new(db: StoreDatabase, cache: Arc<GatewayCache>, config: AuthStoreConfig) -> Arc<Self> {
        let hash_secret = resolve_api_key_hash_secret(config.hash_secret.as_deref());
        let master_api_key = resolve_master_api_key(config.master_api_key.as_deref());
        let store = Arc::new(Self {
            db,
            cache: Arc::clone(&cache),
            hash_secret,
            master_api_key,
            panel_sessions_file: config.panel_sessions_file,
            panel_sessions_cache: Arc::new(Mutex::new(PanelSessionsCache::default())),
            l1_ttl: config.l1_ttl,
            l2_ttl: config.l2_ttl,
            neg_ttl: config.neg_ttl,
            slot_ttl_sec: config.slot_ttl_sec.max(10),
            inflight_lease_ms: config.inflight_lease_ms.max(100),
            write_behind_enabled: config.write_behind_enabled,
            key_snapshots: Arc::new(DashMap::new()),
            pending_overlay: Arc::new(DashMap::new()),
            local_dirty_queue: Arc::new(DashMap::new()),
            pending_recover_keys: Arc::new(Mutex::new(HashSet::new())),
            local_slots: Arc::new(DashMap::new()),
            slot_seq: AtomicU64::new(1),
        });

        // Wire cache invalidation listener so `apikey:` or `billing:` prefix invalidations
        // drop local snapshots immediately even without Redis.
        let snapshots = Arc::clone(&store.key_snapshots);
        cache.register_listener(move |prefixes, _reason| {
            let hit = prefixes.iter().any(|p| {
                p == APIKEY_DOMAIN_PREFIX
                    || p == APIKEY_AUTH_PREFIX
                    || p.starts_with(APIKEY_DOMAIN_PREFIX)
                    || APIKEY_AUTH_PREFIX.starts_with(p.as_str())
                    || p.starts_with("billing:")
            });
            if hit {
                snapshots.clear();
            }
        });

        store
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
            allowed_vms: Vec::new(),
            allowed_pool_ids: Vec::new(),
            allowed_models: Vec::new(),
            tier_policy: None,
            rate_multiplier: 1.0,
            quota_limit: None,
            quota_used: 0.0,
            window_5h: WindowQuotaState::default(),
            window_1d: WindowQuotaState::default(),
            window_7d: WindowQuotaState::default(),
            max_concurrency: None,
        })
    }

    fn verify_panel_session(&self, raw_token: &str, now_ms: u64) -> Option<ApiKeyAuthRecord> {
        if !raw_token.starts_with(PANEL_TOKEN_PREFIX) {
            return None;
        }
        let path = self.panel_sessions_file.as_ref()?;
        let mut cache = self.panel_sessions_cache.lock();
        match std::fs::metadata(path).and_then(|m| m.modified()) {
            Ok(mtime) => {
                if cache.mtime != Some(mtime) {
                    if let Ok(content) = std::fs::read_to_string(path) {
                        if let Ok(parsed) =
                            serde_json::from_str::<HashMap<String, PanelSessionEntry>>(&content)
                        {
                            cache.entries = parsed;
                            cache.mtime = Some(mtime);
                        }
                    }
                }
            }
            Err(_) => {
                cache.entries.clear();
                cache.mtime = None;
                return None;
            }
        }
        let token_hash = sha256_hex(raw_token.as_bytes());
        let entry = cache.entries.get(&token_hash)?;
        if entry.exp <= now_ms {
            return None;
        }
        let user = entry.user.trim();
        if user.is_empty() {
            return None;
        }
        let raw_role = entry.role.trim();
        let role =
            if raw_role.eq_ignore_ascii_case("admin") || raw_role.eq_ignore_ascii_case("super") {
                CompactString::const_new("master")
            } else {
                CompactString::const_new("panel_user")
            };
        Some(ApiKeyAuthRecord {
            id: CompactString::from(format!("{PANEL_SESSION_KEY_PREFIX}{user}__")),
            key_hash: CompactString::from(token_hash),
            owner_id: Some(CompactString::from(user)),
            role,
            status: CompactString::const_new("active"),
            allowed_vms: Vec::new(),
            allowed_pool_ids: Vec::new(),
            allowed_models: Vec::new(),
            tier_policy: None,
            rate_multiplier: 1.0,
            quota_limit: None,
            quota_used: 0.0,
            window_5h: WindowQuotaState::default(),
            window_1d: WindowQuotaState::default(),
            window_7d: WindowQuotaState::default(),
            max_concurrency: None,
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
        let now = Instant::now();
        if let Some(mut entry) = self.local_slots.get_mut(key_id) {
            entry.retain(|_, exp| *exp > now);
            entry.len()
        } else {
            0
        }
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
            let mut ticker = tokio::time::interval(tick);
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

    fn apply_overlay_to_record(&self, mut rec: ApiKeyAuthRecord, now_ms: u64) -> ApiKeyAuthRecord {
        let Some(overlay) = self.pending_overlay.get(rec.id.as_str()) else {
            return rec;
        };
        let now_iso_str = overlay
            .last_used_at
            .clone()
            .unwrap_or_else(|| ms_to_iso(now_ms));
        rec.quota_used += overlay.cost_usd;
        add_request_quota_used(&mut rec, overlay.quota_requests_used);
        rec.window_5h = roll_spend_window(
            &rec.window_5h,
            WINDOW_5H_MS,
            overlay.cost_usd,
            now_ms,
            &now_iso_str,
        );
        rec.window_1d = roll_spend_window(
            &rec.window_1d,
            WINDOW_1D_MS,
            overlay.cost_usd,
            now_ms,
            &now_iso_str,
        );
        rec.window_7d = roll_spend_window(
            &rec.window_7d,
            WINDOW_7D_MS,
            overlay.cost_usd,
            now_ms,
            &now_iso_str,
        );
        if rec.status == "active" {
            if let Some(limit) = rec.quota_limit {
                if limit > 0.0 && rec.quota_used >= limit {
                    rec.status = CompactString::const_new("quota_exhausted");
                }
            }
        }
        rec
    }

    async fn load_key_by_hash_from_db(
        &self,
        key_hash: &str,
    ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
        match &self.db {
            StoreDatabase::Sqlite(sqlite) => {
                let hash = key_hash.to_string();
                sqlite
                    .read(move |conn| load_api_key_sqlite(conn, &hash, false))
                    .await
            }
            StoreDatabase::Postgres(pool) => load_api_key_pg(pool, key_hash, false).await,
        }
    }

    async fn load_key_by_id_from_db(
        &self,
        key_id: &str,
    ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
        match &self.db {
            StoreDatabase::Sqlite(sqlite) => {
                let id = key_id.to_string();
                sqlite
                    .read(move |conn| load_api_key_sqlite(conn, &id, true))
                    .await
            }
            StoreDatabase::Postgres(pool) => load_api_key_pg(pool, key_id, true).await,
        }
    }

    async fn accumulate_dirty_usage(&self, entry: &AccumulatedBillingDelta) {
        if entry.is_empty() {
            return;
        }
        if let Some(mut conn) = self.cache.redis_connection() {
            let hash_key = self
                .cache
                .redis_key(&format!("{}{}", BILLING_DELTA_HASH_PREFIX, entry.key_id));
            let dirty_key = self.cache.redis_key(BILLING_DIRTY_SET_KEY);
            let script = accumulate_key_usage_script();
            let res: Option<i32> = self
                .cache
                .redis_op(async {
                    script
                        .key(&hash_key)
                        .key(&dirty_key)
                        .arg(entry.requests.to_string())
                        .arg(entry.quota_requests_used.to_string())
                        .arg(entry.tokens_in.to_string())
                        .arg(entry.tokens_out.to_string())
                        .arg(entry.cache_read_tokens.to_string())
                        .arg(entry.cache_creation_tokens.to_string())
                        .arg(entry.cost_usd.to_string())
                        .arg(entry.last_used_at.as_deref().unwrap_or(""))
                        .arg(&entry.key_id)
                        .invoke_async(&mut conn)
                        .await
                })
                .await;
            if res.is_some() {
                return;
            }
        }
        self.accumulate_local_dirty(entry);
    }

    fn accumulate_local_dirty(&self, entry: &AccumulatedBillingDelta) {
        self.local_dirty_queue
            .entry(entry.key_id.clone())
            .and_modify(|existing| existing.merge_from(entry))
            .or_insert_with(|| entry.clone());
    }

    async fn reclaim_redis_inflight_keys(&self, key_ids: &[String]) -> usize {
        if key_ids.is_empty() {
            return 0;
        }
        let Some(mut conn) = self.cache.redis_connection() else {
            return 0;
        };
        let dirty_key = self.cache.redis_key(BILLING_DIRTY_SET_KEY);
        let zset_key = self.cache.redis_key(BILLING_INFLIGHT_ZSET_KEY);
        let script = reclaim_key_usage_script();
        let mut reclaimed = 0usize;
        for key_id in key_ids {
            if self.cache.is_redis_circuit_open() {
                break;
            }
            let delta_key = self
                .cache
                .redis_key(&format!("{}{}", BILLING_DELTA_HASH_PREFIX, key_id));
            let inflight_key = self
                .cache
                .redis_key(&format!("{}{}", BILLING_INFLIGHT_PREFIX, key_id));
            let res: Option<i32> = self
                .cache
                .redis_op(async {
                    script
                        .key(&delta_key)
                        .key(&inflight_key)
                        .key(&dirty_key)
                        .key(&zset_key)
                        .arg(key_id)
                        .invoke_async(&mut conn)
                        .await
                })
                .await;
            if let Some(v) = res {
                self.pending_recover_keys.lock().remove(key_id);
                if v > 0 {
                    reclaimed += 1;
                }
            }
        }
        reclaimed
    }

    /// Pop up to `batch_size` dirty billing deltas using lossless two-phase Redis Lua
    /// (`RECLAIM` expired 30s ZSET leases -> `SRANDMEMBER` -> `CLAIM` -> `ACK`) plus local fallback.
    pub async fn pop_dirty_billing_entries(
        &self,
        batch_size: usize,
    ) -> (Vec<AccumulatedBillingDelta>, usize) {
        let limit = batch_size.clamp(1, 5_000);
        let mut merged: BTreeMap<String, AccumulatedBillingDelta> = BTreeMap::new();
        let mut reclaimed_count = 0usize;

        if let Some(mut conn) = self.cache.redis_connection() {
            let dirty_key = self.cache.redis_key(BILLING_DIRTY_SET_KEY);
            let zset_key = self.cache.redis_key(BILLING_INFLIGHT_ZSET_KEY);
            let now_ms = current_time_ms();

            // Step A: Reclaim pending recovery keys + lease-expired inflight keys.
            let mut to_reclaim: HashSet<String> = {
                let guard = self.pending_recover_keys.lock();
                guard.iter().cloned().collect()
            };
            let expired: Option<Vec<String>> = self
                .cache
                .redis_op(async {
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
                        to_reclaim.insert(id);
                    }
                }
            }
            if !to_reclaim.is_empty() && !self.cache.is_redis_circuit_open() {
                let ids: Vec<String> = to_reclaim.into_iter().collect();
                reclaimed_count += self.reclaim_redis_inflight_keys(&ids).await;
            }

            // Step B: Peek candidate dirty keyIds via SRANDMEMBER (non-destructive).
            if !self.cache.is_redis_circuit_open() {
                let picked: Option<Vec<String>> = self
                    .cache
                    .redis_op(async {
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
                        let mut acked_ids = Vec::new();
                        let mut failed_ids = Vec::new();

                        for key_id in key_ids {
                            if self.cache.is_redis_circuit_open() {
                                break;
                            }
                            let delta_key = self
                                .cache
                                .redis_key(&format!("{}{}", BILLING_DELTA_HASH_PREFIX, key_id));
                            let inflight_key = self
                                .cache
                                .redis_key(&format!("{}{}", BILLING_INFLIGHT_PREFIX, key_id));
                            let res: Option<Vec<String>> = self
                                .cache
                                .redis_op(async {
                                    claim_script
                                        .key(&delta_key)
                                        .key(&inflight_key)
                                        .key(&dirty_key)
                                        .key(&zset_key)
                                        .arg(&key_id)
                                        .arg(now_ms.to_string())
                                        .arg(lease_until.to_string())
                                        .invoke_async(&mut conn)
                                        .await
                                })
                                .await;
                            match res {
                                Some(raw) => {
                                    if let Some(parsed) = parse_redis_hash_reply(&key_id, &raw) {
                                        if !parsed.is_empty() {
                                            merged.insert(key_id.clone(), parsed);
                                            acked_ids.push(key_id);
                                        }
                                    }
                                }
                                None => {
                                    failed_ids.push(key_id);
                                }
                            }
                        }

                        // Step C: ACK claimed keys ONLY after receiving payloads.
                        if !acked_ids.is_empty() && !self.cache.is_redis_circuit_open() {
                            let mut pipe = redis::pipe();
                            for id in &acked_ids {
                                pipe.cmd("DEL").arg(
                                    self.cache
                                        .redis_key(&format!("{}{}", BILLING_INFLIGHT_PREFIX, id)),
                                );
                            }
                            let mut zrem_cmd = redis::cmd("ZREM");
                            zrem_cmd.arg(&zset_key);
                            for id in &acked_ids {
                                zrem_cmd.arg(id);
                            }
                            pipe.add_command(zrem_cmd);
                            let _: Option<()> = self
                                .cache
                                .redis_op(async { pipe.query_async(&mut conn).await })
                                .await;
                        }

                        if !failed_ids.is_empty() {
                            {
                                let mut guard = self.pending_recover_keys.lock();
                                for id in &failed_ids {
                                    guard.insert(id.clone());
                                }
                            }
                            let _ = self.reclaim_redis_inflight_keys(&failed_ids).await;
                        }
                    }
                }
            }
        }

        // Drain locally buffered dirty entries (no-Redis mode or transient fallback).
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
                if let Some((_, delta)) = self.local_dirty_queue.remove(&key_id) {
                    if !delta.is_empty() {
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
        (entries, reclaimed_count)
    }

    async fn readd_dirty_entries(&self, entries: &[AccumulatedBillingDelta]) {
        for entry in entries {
            self.accumulate_dirty_usage(entry).await;
        }
    }

    fn subtract_local_overlay(&self, entry: &AccumulatedBillingDelta) {
        let mut remove = false;
        if let Some(mut cur) = self.pending_overlay.get_mut(&entry.key_id) {
            cur.subtract(entry);
            if cur.requests <= 0
                && cur.quota_requests_used <= 0
                && cur.tokens_in <= 0
                && cur.tokens_out <= 0
                && cur.cache_read_tokens <= 0
                && cur.cache_creation_tokens <= 0
                && cur.cost_usd <= 1e-12
            {
                remove = true;
            }
        }
        if remove {
            self.pending_overlay.remove(&entry.key_id);
        }
    }

    async fn apply_billing_batch_to_db(
        &self,
        entries: &[AccumulatedBillingDelta],
        _now_ms: u64,
        now_iso_str: &str,
        strong_commit: bool,
    ) -> Result<Vec<ApiKeyAuthRecord>, StoreError> {
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        let mut sorted = entries.to_vec();
        sort_billing_entries_by_key_id(&mut sorted);

        match &self.db {
            StoreDatabase::Postgres(pool) => {
                apply_billing_batch_pg(pool, &sorted, now_iso_str, strong_commit).await
            }
            StoreDatabase::Sqlite(sqlite) => {
                let iso = now_iso_str.to_string();
                sqlite
                    .write(move |conn| apply_billing_batch_sqlite(conn, &sorted, &iso))
                    .await
            }
        }
    }

    /// Flush up to `batch_size` dirty billing deltas to PG18 (sorted `UNNEST`) or SQLite WAL.
    /// On DB failure, re-adds all entries additively so zero billing deltas are ever lost.
    pub async fn flush_pending_billing(
        &self,
        batch_size: usize,
    ) -> Result<BillingFlushReport, StoreError> {
        let (entries, reclaimed) = self.pop_dirty_billing_entries(batch_size).await;
        if entries.is_empty() {
            return Ok(BillingFlushReport {
                flushed: 0,
                failed: 0,
                reclaimed,
            });
        }
        let now_ms = current_time_ms();
        let now_iso_str = ms_to_iso(now_ms);
        match self
            .apply_billing_batch_to_db(&entries, now_ms, &now_iso_str, false)
            .await
        {
            Ok(updated_rows) => {
                for entry in &entries {
                    self.subtract_local_overlay(entry);
                }
                let mut exhausted_cache_keys = Vec::new();
                for row in updated_rows {
                    let prev_status = self
                        .key_snapshots
                        .get(row.id.as_str())
                        .map(|r| r.status.clone());
                    let merged = self.apply_overlay_to_record(row.clone(), now_ms);
                    self.key_snapshots
                        .insert(merged.id.to_string(), merged.clone());
                    if !row.key_hash.is_empty() {
                        let cache_key = format!("{}{}", APIKEY_AUTH_PREFIX, row.key_hash);
                        if prev_status.as_deref() == Some("active")
                            && merged.status == "quota_exhausted"
                        {
                            self.cache
                                .invalidate_key(
                                    &cache_key,
                                    &[APIKEY_DOMAIN_PREFIX, APIKEY_AUTH_PREFIX],
                                )
                                .await;
                            exhausted_cache_keys.push(cache_key);
                        } else if self.cache.get_l1_raw(&cache_key).is_some() {
                            // Store freshly persisted DB baseline (without overlay) in L1.
                            let wrapped = VersionedCacheEnvelope {
                                v: CACHE_SCHEMA_VERSION,
                                data: row,
                            };
                            self.cache.set_l1(cache_key, &wrapped, self.l1_ttl);
                        }
                    }
                }
                if !exhausted_cache_keys.is_empty() {
                    self.cache
                        .publish_invalidation_with_keys(
                            &exhausted_cache_keys,
                            &[
                                APIKEY_DOMAIN_PREFIX.to_string(),
                                APIKEY_AUTH_PREFIX.to_string(),
                            ],
                            Some(&self.db),
                        )
                        .await;
                }
                Ok(BillingFlushReport {
                    flushed: entries.len(),
                    failed: 0,
                    reclaimed,
                })
            }
            Err(err) => {
                self.readd_dirty_entries(&entries).await;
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
    /// Retries transient DB errors until `timeout` expires so zero billing deltas are dropped.
    pub async fn drain_billing_with_timeout(&self, timeout: Duration) -> Result<usize, StoreError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut total = 0usize;
        let mut last_err: Option<StoreError> = None;

        for _ in 0..256 {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                if let Some(err) = last_err {
                    return Err(err);
                }
                return Err(StoreError::Timeout(
                    "drain_billing_with_timeout exceeded deadline".to_string(),
                ));
            }
            match tokio::time::timeout(left, self.flush_pending_billing(200)).await {
                Ok(Ok(report)) => {
                    last_err = None;
                    total += report.flushed;
                    if report.flushed == 0 && self.local_dirty_queue.is_empty() {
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
        delta: AccumulatedBillingDelta,
        now_ms: u64,
        now_iso_str: &str,
    ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
        // Fold in any locally buffered dirty delta for this exact key so the immediate DB write
        // captures all pending local spend before checking caps.
        let mut combined = delta;
        if let Some((_, local_pending)) = self.local_dirty_queue.remove(key_id) {
            combined.merge_from(&local_pending);
        }

        // Cap-hit / `force_sync_flush` enforces strong durability (`SET LOCAL synchronous_commit = on`).
        let rows = self
            .apply_billing_batch_to_db(std::slice::from_ref(&combined), now_ms, now_iso_str, true)
            .await?;
        self.subtract_local_overlay(&combined);

        let updated = rows.into_iter().next();
        if let Some(ref rec) = updated {
            let merged = self.apply_overlay_to_record(rec.clone(), now_ms);
            self.key_snapshots
                .insert(merged.id.to_string(), merged.clone());
            if !merged.key_hash.is_empty() {
                let cache_key = format!("{}{}", APIKEY_AUTH_PREFIX, merged.key_hash);
                // Immediately invalidate L1 + L2 and broadcast cross-instance notification so
                // concurrent requests, sibling instances, and Node reload the capped state immediately.
                self.cache
                    .invalidate_key(&cache_key, &[APIKEY_DOMAIN_PREFIX, APIKEY_AUTH_PREFIX])
                    .await;
                self.cache
                    .publish_invalidation_with_keys(
                        std::slice::from_ref(&cache_key),
                        &[
                            APIKEY_DOMAIN_PREFIX.to_string(),
                            APIKEY_AUTH_PREFIX.to_string(),
                        ],
                        Some(&self.db),
                    )
                    .await;
            }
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
        //    Panel session tokens (`kin-panel-*` from `data/panel-sessions.json`) and
        //    Master env API key (`VM2API_API_KEY` / `KIN_API_KEY`) bypass DB & negative cache.
        if let Some(panel_rec) = self.verify_panel_session(raw_key, now_ms) {
            return Ok(Some(panel_rec));
        }
        if let Some(master_rec) = self.verify_master_api_key(raw_key) {
            return Ok(Some(master_rec));
        }

        let hash = self.hash_api_key(raw_key);
        let cache_key = format!("{}{}", APIKEY_AUTH_PREFIX, hash);

        // 1. Positive L1 cache
        if let Some(raw_json) = self.cache.get_l1_raw(&cache_key) {
            if let Some(rec) = decode_cached_api_key(&raw_json) {
                let effective = self.apply_overlay_to_record(rec, now_ms);
                self.key_snapshots
                    .insert(effective.id.to_string(), effective.clone());
                return Ok(Some(effective));
            }
            self.cache.delete_l1(&cache_key);
        }

        // 2. Bounded L1 negative cache (never hits Redis or DB)
        if self.cache.is_neg_cached(&hash) {
            return Ok(None);
        }

        // 3. L2 Redis (when connected)
        if self.cache.has_redis() {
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
                    let effective = self.apply_overlay_to_record(rec, now_ms);
                    self.key_snapshots
                        .insert(effective.id.to_string(), effective.clone());
                    return Ok(Some(effective));
                }
                self.cache
                    .invalidate_key(&cache_key, &[APIKEY_DOMAIN_PREFIX, APIKEY_AUTH_PREFIX])
                    .await;
            }
        }

        // 4. Authoritative DB lookup (SQLite read pool / PG18 pool)
        let db_rec = self.load_key_by_hash_from_db(&hash).await?;
        let Some(rec) = db_rec else {
            self.cache.set_neg_cached(hash, self.neg_ttl);
            return Ok(None);
        };

        self.cache.delete_neg_cached(&hash);
        let wrapped = VersionedCacheEnvelope {
            v: CACHE_SCHEMA_VERSION,
            data: rec.clone(),
        };
        self.cache
            .set(
                &cache_key,
                &wrapped,
                self.l1_ttl,
                self.l2_ttl,
                &[APIKEY_DOMAIN_PREFIX, APIKEY_AUTH_PREFIX],
            )
            .await;

        let effective = self.apply_overlay_to_record(rec, now_ms);
        self.key_snapshots
            .insert(effective.id.to_string(), effective.clone());
        Ok(Some(effective))
    }

    async fn acquire_concurrency(
        &self,
        key_id: &str,
        max: u32,
    ) -> Result<ConcurrencyPermit, StoreError> {
        let seq = self.slot_seq.fetch_add(1, Ordering::Relaxed);
        let token = format!("{}:{}:{seq}", std::process::id(), current_time_ms());

        if max == 0 {
            return Ok(ConcurrencyPermit::new(key_id, token, None));
        }

        let scope = format!("key:{key_id}");
        if let Some(mut conn) = self.cache.redis_connection() {
            let slot_key = self
                .cache
                .redis_key(&format!("{}{}", CONC_SLOT_PREFIX, scope));
            let active_key = self.cache.redis_key(CONC_ACTIVE_INDEX_KEY);
            let script = acquire_slot_script();
            let res: Option<i32> = self
                .cache
                .redis_op(async {
                    script
                        .key(&slot_key)
                        .key(&active_key)
                        .arg(self.slot_ttl_sec.to_string())
                        .arg(max.to_string())
                        .arg(&token)
                        .arg(&scope)
                        .invoke_async(&mut conn)
                        .await
                })
                .await;
            match res {
                Some(1) => {
                    let release_cache = Arc::clone(&self.cache);
                    let release_conn = conn.clone();
                    let release_token = token.clone();
                    let release_scope = scope.clone();
                    let release_slot_key = slot_key.clone();
                    let release_active_key = active_key.clone();
                    let handle = tokio::runtime::Handle::try_current().ok();
                    let on_drop: Box<dyn FnOnce() + Send> = Box::new(move || {
                        if let Some(rt) = handle {
                            rt.spawn(async move {
                                let mut c = release_conn;
                                let script = release_slot_script();
                                let _: Option<i32> = release_cache
                                    .redis_op(async {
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
                    return Ok(ConcurrencyPermit::new(key_id, token, Some(on_drop)));
                }
                Some(_) => {
                    return Err(StoreError::ConcurrencyLimitExceeded {
                        key_id: key_id.to_string(),
                        max,
                    });
                }
                None => {
                    // Fail-open to local concurrency tracker if Redis timed out / tripped circuit.
                }
            }
        }

        // In-process concurrency tracker fallback.
        let now = Instant::now();
        let expires = now + Duration::from_secs(self.slot_ttl_sec);
        let mut entry = self.local_slots.entry(key_id.to_string()).or_default();
        entry.retain(|_, exp| *exp > now);
        if entry.len() >= max as usize {
            return Err(StoreError::ConcurrencyLimitExceeded {
                key_id: key_id.to_string(),
                max,
            });
        }
        entry.insert(token.clone(), expires);
        drop(entry);

        let slots = Arc::clone(&self.local_slots);
        let drop_key_id = key_id.to_string();
        let drop_token = token.clone();
        let on_drop: Box<dyn FnOnce() + Send> = Box::new(move || {
            let mut remove_key = false;
            if let Some(mut map) = slots.get_mut(&drop_key_id) {
                map.remove(&drop_token);
                if map.is_empty() {
                    remove_key = true;
                }
            }
            if remove_key {
                slots.remove_if(&drop_key_id, |_, m| m.is_empty());
            }
        });
        Ok(ConcurrencyPermit::new(key_id, token, Some(on_drop)))
    }

    async fn record_billing_delta(&self, delta: BillingDelta) -> Result<(), StoreError> {
        if delta.api_key_id.is_empty() || is_synthetic_auth_key_id(delta.api_key_id.as_str()) {
            return Ok(());
        }
        let now_ms = if delta.now_ms > 0 {
            delta.now_ms
        } else {
            current_time_ms()
        };
        let now_iso_str = ms_to_iso(now_ms);
        let mut acc = AccumulatedBillingDelta::from_billing_delta(&delta);
        acc.last_used_at = Some(now_iso_str.clone());

        // Inspect latest snapshot (or load from DB if absent) to detect quota/window cap hits.
        let base_rec = match self.key_snapshots.get(delta.api_key_id.as_str()) {
            Some(r) => Some(r.clone()),
            None => {
                self.load_key_by_id_from_db(delta.api_key_id.as_str())
                    .await?
            }
        };

        let mut hit_cap = delta.force_sync_flush || !self.write_behind_enabled;
        let mut projected: Option<ApiKeyAuthRecord> = None;

        if let Some(base) = base_rec {
            let mut next = base.clone();
            next.quota_used += acc.cost_usd;
            let (req_limit, req_used) = add_request_quota_used(&mut next, acc.quota_requests_used);
            next.window_5h = roll_spend_window(
                &base.window_5h,
                WINDOW_5H_MS,
                acc.cost_usd,
                now_ms,
                &now_iso_str,
            );
            next.window_1d = roll_spend_window(
                &base.window_1d,
                WINDOW_1D_MS,
                acc.cost_usd,
                now_ms,
                &now_iso_str,
            );
            next.window_7d = roll_spend_window(
                &base.window_7d,
                WINDOW_7D_MS,
                acc.cost_usd,
                now_ms,
                &now_iso_str,
            );

            let usd_hit = next
                .quota_limit
                .map(|lim| lim > 0.0 && next.quota_used >= lim)
                .unwrap_or(false);
            let win_hit = [
                (&next.window_5h, WINDOW_5H_MS),
                (&next.window_1d, WINDOW_1D_MS),
                (&next.window_7d, WINDOW_7D_MS),
            ]
            .iter()
            .any(|(w, _)| {
                w.limit
                    .map(|lim| lim > 0.0 && w.used >= lim)
                    .unwrap_or(false)
            });
            let req_hit = req_limit > 0 && req_used >= req_limit;

            if usd_hit && next.status == "active" {
                next.status = CompactString::const_new("quota_exhausted");
            }
            if usd_hit || req_hit || win_hit {
                hit_cap = true;
            }
            projected = Some(next);
        }

        if hit_cap {
            self.flush_single_key_immediately(delta.api_key_id.as_str(), acc, now_ms, &now_iso_str)
                .await?;
            return Ok(());
        }

        // Steady-state write-behind hot path: record delta in local overlay & dirty set.
        // Keep L1/L2 cache storing the persisted DB baseline so `apply_overlay_to_record`
        // never double-counts unflushed deltas on subsequent `authenticate_api_key` calls.
        self.pending_overlay
            .entry(delta.api_key_id.to_string())
            .and_modify(|cur| cur.merge_from(&acc))
            .or_insert_with(|| acc.clone());

        if let Some(next_rec) = projected {
            self.key_snapshots.insert(next_rec.id.to_string(), next_rec);
        }

        self.accumulate_dirty_usage(&acc).await;
        Ok(())
    }
}

fn parse_redis_hash_reply(key_id: &str, raw: &[String]) -> Option<AccumulatedBillingDelta> {
    if raw.len() < 2 {
        return None;
    }
    let mut out = AccumulatedBillingDelta {
        key_id: key_id.to_string(),
        ..Default::default()
    };
    let mut i = 0usize;
    while i + 1 < raw.len() {
        let field = raw[i].as_str();
        let val = raw[i + 1].as_str();
        match field {
            "requests" => out.requests = val.parse::<f64>().unwrap_or(0.0).round() as i64,
            "quota_requests_used" => {
                out.quota_requests_used = val.parse::<f64>().unwrap_or(0.0).round() as i64;
            }
            "tokens_in" => out.tokens_in = val.parse::<f64>().unwrap_or(0.0).round() as i64,
            "tokens_out" => out.tokens_out = val.parse::<f64>().unwrap_or(0.0).round() as i64,
            "cache_read_tokens" => {
                out.cache_read_tokens = val.parse::<f64>().unwrap_or(0.0).round() as i64;
            }
            "cache_creation_tokens" => {
                out.cache_creation_tokens = val.parse::<f64>().unwrap_or(0.0).round() as i64;
            }
            "cost" => out.cost_usd = val.parse::<f64>().unwrap_or(0.0),
            "last_used_at" if !val.is_empty() => out.last_used_at = Some(val.to_string()),
            _ => {}
        }
        i += 2;
    }
    Some(out)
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

fn load_api_key_sqlite(
    conn: &rusqlite::Connection,
    lookup: &str,
    by_id: bool,
) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
    let where_col = if by_id { "k.id" } else { "k.key_hash" };
    let sql = format!(
        "SELECT
            k.id,
            COALESCE(k.key_hash, ''),
            k.user_id,
            COALESCE(k.status, 'active'),
            COALESCE(k.allowed_vms, '[]'),
            k.vm_pool_id,
            COALESCE(k.allowed_models, '[]'),
            COALESCE(k.quota, 0.0),
            COALESCE(k.quota_used, 0.0),
            COALESCE(k.rate_limit_5h, 0.0),
            COALESCE(k.usage_5h, 0.0),
            k.window_5h_start,
            COALESCE(k.rate_limit_1d, 0.0),
            COALESCE(k.usage_1d, 0.0),
            k.window_1d_start,
            COALESCE(k.rate_limit_7d, 0.0),
            COALESCE(k.usage_7d, 0.0),
            k.window_7d_start,
            COALESCE(k.max_concurrency, 0),
            COALESCE(k.category, 'oauth'),
            COALESCE(k.group_type, 'all'),
            k.group_id,
            k.expires_at,
            COALESCE(k.quota_requests, 0),
            COALESCE(k.quota_requests_used, 0),
            COALESCE(k.rpm, 0)
         FROM api_keys k
         WHERE {where_col} = ?1 AND k.deleted_at IS NULL
         LIMIT 1"
    );

    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let mut rows = stmt
        .query(rusqlite::params![lookup])
        .map_err(|e| StoreError::Database(e.to_string()))?;

    let Some(row) = rows
        .next()
        .map_err(|e| StoreError::Database(e.to_string()))?
    else {
        return Ok(None);
    };

    let id: String = row
        .get(0)
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let key_hash: String = row
        .get(1)
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let user_id: Option<String> = row
        .get(2)
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let status: String = row
        .get(3)
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let allowed_vms_raw: String = row
        .get(4)
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let vm_pool_id: Option<String> = row
        .get(5)
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let allowed_models_raw: String = row
        .get(6)
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let quota: f64 = row
        .get(7)
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let quota_used: f64 = row
        .get(8)
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let rate_limit_5h: f64 = row
        .get(9)
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let usage_5h: f64 = row
        .get(10)
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let window_5h_start: Option<String> = row
        .get(11)
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let rate_limit_1d: f64 = row
        .get(12)
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let usage_1d: f64 = row
        .get(13)
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let window_1d_start: Option<String> = row
        .get(14)
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let rate_limit_7d: f64 = row
        .get(15)
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let usage_7d: f64 = row
        .get(16)
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let window_7d_start: Option<String> = row
        .get(17)
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let max_concurrency_raw: i64 = row
        .get(18)
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let category: String = row
        .get(19)
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let group_type: String = row
        .get(20)
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let group_id: Option<i64> = row
        .get(21)
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let expires_at: Option<String> = row
        .get(22)
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let quota_requests: i64 = row
        .get(23)
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let quota_requests_used: i64 = row
        .get(24)
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let rpm: i64 = row
        .get(25)
        .map_err(|e| StoreError::Database(e.to_string()))?;

    // Check owner status in `users` when `user_id` is set (matching `api-keys.mjs`).
    let mut role = CompactString::const_new("user");
    if let Some(ref uid) = user_id {
        let owner_res: Result<(String, String), rusqlite::Error> = conn.query_row(
            "SELECT status, COALESCE(role, 'user') FROM users WHERE id = ?1 AND deleted_at IS NULL",
            rusqlite::params![uid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        );
        match owner_res {
            Ok((owner_status, owner_role)) => {
                if owner_status != "active" {
                    return Ok(None);
                }
                role = CompactString::from(owner_role);
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                // If users table exists and owner is missing/deleted, revoke access.
                let users_exists: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'users'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                if users_exists > 0 {
                    return Ok(None);
                }
            }
            Err(_) => {}
        }
    }

    // Load group rate_multiplier (defaults to 1.0 if table/row missing).
    let rate_multiplier: f64 = conn
        .query_row(
            "SELECT rate_multiplier FROM groups WHERE id = ?1 AND deleted_at IS NULL",
            rusqlite::params![group_id.unwrap_or(1)],
            |r| r.get::<_, f64>(0),
        )
        .unwrap_or(1.0);

    // Load pool bindings from `api_key_pool_bindings` (optional table in older test schemas),
    // ordered by `is_default DESC, pool_id` matching `scheduler-pools-repo.mjs:306`.
    let mut allowed_pool_ids: Vec<PoolId> = Vec::new();
    let mut default_binding_pool_id: Option<String> = None;
    if let Ok(mut p_stmt) = conn.prepare(
        "SELECT pool_id, COALESCE(is_default, 0) FROM api_key_pool_bindings WHERE api_key_id = ?1 ORDER BY is_default DESC, pool_id",
    ) {
        if let Ok(p_rows) = p_stmt.query_map(rusqlite::params![&id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1).unwrap_or(0)))
        }) {
            for (pid, is_def) in p_rows.flatten() {
                if !pid.is_empty() {
                    if is_def != 0 && default_binding_pool_id.is_none() {
                        default_binding_pool_id = Some(pid.clone());
                    }
                    allowed_pool_ids.push(CompactString::from(pid));
                }
            }
        }
    } else if let Ok(mut p_stmt) =
        conn.prepare("SELECT pool_id FROM api_key_pool_bindings WHERE api_key_id = ?1")
    {
        if let Ok(p_rows) = p_stmt.query_map(rusqlite::params![&id], |r| r.get::<_, String>(0)) {
            for pid in p_rows.flatten() {
                if !pid.is_empty() {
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

    // Best-effort read of multi-tier (`005`) & scheduler-center (`008`) columns when present
    // in SQLite schema (gracefully absent in minimal unit-test fixtures).
    let query_opt_text = |col: &str| -> Option<String> {
        let q = format!("SELECT {col} FROM api_keys WHERE id = ?1");
        conn.query_row(&q, rusqlite::params![&id], |r| {
            r.get::<_, Option<String>>(0)
        })
        .ok()
        .flatten()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
    };
    let key_owner_id = query_opt_text("owner_id");
    let raw_permission_tier = query_opt_text("permission_tier").unwrap_or_else(|| {
        if key_owner_id.is_some() {
            "tenant".to_owned()
        } else {
            "platform".to_owned()
        }
    });
    let permission_tier =
        if key_owner_id.is_some() && raw_permission_tier.eq_ignore_ascii_case("platform") {
            "tenant".to_owned()
        } else {
            raw_permission_tier
        };
    let pool_binding_mode =
        query_opt_text("pool_binding_mode").unwrap_or_else(|| "legacy_scope".to_owned());
    let default_pool_id = query_opt_text("default_pool_id")
        .or(default_binding_pool_id)
        .or(effective_vm_pool_id);
    let api_endpoint_id = query_opt_text("api_endpoint_id");
    let allowed_endpoints = parse_string_list(query_opt_text("allowed_endpoints").as_deref());
    let allowed_gemini_envs = parse_string_list(query_opt_text("allowed_gemini_envs").as_deref());

    let tier_policy = serde_json::json!({
        "category": category,
        "group_type": group_type,
        "group_id": group_id.unwrap_or(1),
        "expires_at": expires_at,
        "quota_requests": quota_requests,
        "quota_requests_used": quota_requests_used,
        "rpm": rpm,
        "owner_id": key_owner_id,
        "permission_tier": permission_tier,
        "pool_binding_mode": pool_binding_mode,
        "default_pool_id": default_pool_id,
        "api_endpoint_id": api_endpoint_id,
        "allowed_endpoints": allowed_endpoints,
        "allowed_gemini_envs": allowed_gemini_envs,
    });

    Ok(Some(ApiKeyAuthRecord {
        id: CompactString::from(id),
        key_hash: CompactString::from(key_hash),
        owner_id: user_id.map(CompactString::from),
        role,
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
    }))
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
    k.api_endpoint_id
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
    k.api_endpoint_id
 FROM api_keys k
 LEFT JOIN users u ON u.id = k.user_id AND u.deleted_at IS NULL
 LEFT JOIN groups g ON g.id = COALESCE(k.group_id, 1) AND g.deleted_at IS NULL
 WHERE k.id = $1 AND k.deleted_at IS NULL
 LIMIT 1"#;

const LOAD_API_KEY_POOLS_PG_SQL: &str = "SELECT pool_id, COALESCE(is_default, 0)::integer FROM api_key_pool_bindings WHERE api_key_id = $1 ORDER BY is_default DESC, pool_id";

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
    client: &deadpool_postgres::Client,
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
        "api_endpoint_id": api_endpoint_id,
        "allowed_endpoints": parse_string_list(Some(&allowed_endpoints_raw)),
        "allowed_gemini_envs": parse_string_list(Some(&allowed_gemini_envs_raw)),
    });

    Ok(Some(ApiKeyAuthRecord {
        id: CompactString::from(id),
        key_hash: CompactString::from(key_hash),
        owner_id: user_id.map(CompactString::from),
        role: CompactString::from(owner_role.unwrap_or_else(|| "user".to_string())),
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
    }))
}

// 1:1 parity with `src/lib/admin/api-keys.mjs` `_applyUsageBatchToPg`.
const APPLY_BILLING_BATCH_PG_SQL: &str = r#"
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
      WHEN k.status = 'active' AND COALESCE(k.quota, 0) > 0 AND (COALESCE(k.quota_used, 0) + v.cost) >= k.quota
      THEN 'quota_exhausted'
      ELSE k.status
    END,
    last_used_at = CASE
      WHEN v.last_used_at IS NOT NULL AND v.last_used_at <> '' AND (k.last_used_at IS NULL OR v.last_used_at > k.last_used_at)
      THEN v.last_used_at
      ELSE COALESCE(k.last_used_at, $1::text)
    END,
    updated_at = $1::text
  FROM UNNEST(
    $2::text[],
    $3::bigint[],
    $4::bigint[],
    $5::bigint[],
    $6::bigint[],
    $7::bigint[],
    $8::bigint[],
    $9::double precision[],
    $10::text[]
  ) AS v(id, requests, quota_requests_used, tokens_in, tokens_out, cache_read_tokens, cache_creation_tokens, cost, last_used_at)
  WHERE k.id = v.id AND k.deleted_at IS NULL
  RETURNING k.id
"#;

async fn apply_billing_batch_pg(
    pool: &deadpool_postgres::Pool,
    sorted_entries: &[AccumulatedBillingDelta],
    now_iso_str: &str,
    strong_commit: bool,
) -> Result<Vec<ApiKeyAuthRecord>, StoreError> {
    let mut client = pool
        .get()
        .await
        .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;

    let mut ids = Vec::with_capacity(sorted_entries.len());
    let mut requests = Vec::with_capacity(sorted_entries.len());
    let mut quota_requests_used = Vec::with_capacity(sorted_entries.len());
    let mut tokens_in = Vec::with_capacity(sorted_entries.len());
    let mut tokens_out = Vec::with_capacity(sorted_entries.len());
    let mut cache_read_tokens = Vec::with_capacity(sorted_entries.len());
    let mut cache_creation_tokens = Vec::with_capacity(sorted_entries.len());
    let mut costs = Vec::with_capacity(sorted_entries.len());
    let mut last_used_ats = Vec::with_capacity(sorted_entries.len());

    for entry in sorted_entries {
        ids.push(entry.key_id.clone());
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
                .clone()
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
            .prepare_cached(APPLY_BILLING_BATCH_PG_SQL)
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        let rows = tx
            .query(
                &stmt,
                &[
                    &now_iso_str,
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
            .prepare_cached(APPLY_BILLING_BATCH_PG_SQL)
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        client
            .query(
                &stmt,
                &[
                    &now_iso_str,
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

    let mut refreshed = Vec::with_capacity(rows.len());
    for row in rows {
        let id: String = row.get(0);
        if let Some(rec) = load_api_key_pg_with_client(&client, &id, true).await? {
            refreshed.push(rec);
        }
    }
    Ok(refreshed)
}

const APPLY_BILLING_BATCH_SQLITE_SQL: &str = r#"
  UPDATE api_keys SET
    requests = COALESCE(requests, 0) + ?1,
    quota_requests_used = COALESCE(quota_requests_used, 0) + ?2,
    tokens_in = COALESCE(tokens_in, 0) + ?3,
    tokens_out = COALESCE(tokens_out, 0) + ?4,
    cache_read_tokens = COALESCE(cache_read_tokens, 0) + ?5,
    cache_creation_tokens = COALESCE(cache_creation_tokens, 0) + ?6,
    quota_used = COALESCE(quota_used, 0) + ?7,
    usage_5h = CASE
      WHEN window_5h_start IS NULL OR window_5h_start = '' OR julianday(window_5h_start) IS NULL
        OR ROUND((julianday(?8) - julianday(window_5h_start)) * 86400000.0) >= 18000000
      THEN ?7
      ELSE COALESCE(usage_5h, 0) + ?7
    END,
    window_5h_start = CASE
      WHEN window_5h_start IS NULL OR window_5h_start = '' OR julianday(window_5h_start) IS NULL
        OR ROUND((julianday(?8) - julianday(window_5h_start)) * 86400000.0) >= 18000000
      THEN ?8
      ELSE window_5h_start
    END,
    usage_1d = CASE
      WHEN window_1d_start IS NULL OR window_1d_start = '' OR julianday(window_1d_start) IS NULL
        OR ROUND((julianday(?8) - julianday(window_1d_start)) * 86400000.0) >= 86400000
      THEN ?7
      ELSE COALESCE(usage_1d, 0) + ?7
    END,
    window_1d_start = CASE
      WHEN window_1d_start IS NULL OR window_1d_start = '' OR julianday(window_1d_start) IS NULL
        OR ROUND((julianday(?8) - julianday(window_1d_start)) * 86400000.0) >= 86400000
      THEN ?8
      ELSE window_1d_start
    END,
    usage_7d = CASE
      WHEN window_7d_start IS NULL OR window_7d_start = '' OR julianday(window_7d_start) IS NULL
        OR ROUND((julianday(?8) - julianday(window_7d_start)) * 86400000.0) >= 604800000
      THEN ?7
      ELSE COALESCE(usage_7d, 0) + ?7
    END,
    window_7d_start = CASE
      WHEN window_7d_start IS NULL OR window_7d_start = '' OR julianday(window_7d_start) IS NULL
        OR ROUND((julianday(?8) - julianday(window_7d_start)) * 86400000.0) >= 604800000
      THEN ?8
      ELSE window_7d_start
    END,
    status = CASE
      WHEN status = 'active' AND COALESCE(quota, 0) > 0 AND (COALESCE(quota_used, 0) + ?7) >= quota
      THEN 'quota_exhausted'
      ELSE status
    END,
    last_used_at = CASE
      WHEN ?9 IS NOT NULL AND ?9 <> '' AND (last_used_at IS NULL OR ?9 > last_used_at)
      THEN ?9
      ELSE COALESCE(last_used_at, ?8)
    END,
    updated_at = ?8
  WHERE id = ?10 AND deleted_at IS NULL
"#;

fn apply_billing_batch_sqlite(
    conn: &mut rusqlite::Connection,
    sorted_entries: &[AccumulatedBillingDelta],
    now_iso_str: &str,
) -> Result<Vec<ApiKeyAuthRecord>, StoreError> {
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| StoreError::Database(e.to_string()))?;

    let mut updated_ids = Vec::with_capacity(sorted_entries.len());
    {
        let mut update_stmt = tx
            .prepare_cached(APPLY_BILLING_BATCH_SQLITE_SQL)
            .map_err(|e| StoreError::Database(e.to_string()))?;

        for entry in sorted_entries {
            let last_used = entry.last_used_at.as_deref().unwrap_or(now_iso_str);
            let changed = update_stmt
                .execute(rusqlite::params![
                    entry.requests,
                    entry.quota_requests_used,
                    entry.tokens_in,
                    entry.tokens_out,
                    entry.cache_read_tokens,
                    entry.cache_creation_tokens,
                    entry.cost_usd,
                    now_iso_str,
                    last_used,
                    &entry.key_id,
                ])
                .map_err(|e| StoreError::Database(e.to_string()))?;
            if changed > 0 {
                updated_ids.push(entry.key_id.clone());
            }
        }
    }

    let mut refreshed = Vec::with_capacity(updated_ids.len());
    for id in updated_ids {
        if let Some(rec) = load_api_key_sqlite(&tx, &id, true)? {
            refreshed.push(rec);
        }
    }

    tx.commit()
        .map_err(|e| StoreError::Database(e.to_string()))?;
    Ok(refreshed)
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
    use crate::config::{DbBackend, StoreConfig};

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

        let store_cfg = StoreConfig {
            project_root: dir.clone(),
            data_dir: dir.clone(),
            db_driver: DbBackend::Sqlite,
            ..StoreConfig::default()
        };
        let db = StoreDatabase::open(&store_cfg).unwrap();
        if let StoreDatabase::Sqlite(ref sqlite) = db {
            sqlite
                .write(|conn| {
                    conn.execute_batch(
                        "CREATE TABLE IF NOT EXISTS users (id TEXT PRIMARY KEY, role TEXT, status TEXT, deleted_at TEXT);
                         CREATE TABLE IF NOT EXISTS groups (id INTEGER PRIMARY KEY, rate_multiplier REAL DEFAULT 1.0, deleted_at TEXT);
                         CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY, key TEXT, key_hash TEXT, status TEXT, user_id TEXT, group_id INTEGER, max_concurrency INTEGER, quota REAL, quota_used REAL, rate_limit_5h REAL, rate_limit_1d REAL, rate_limit_7d REAL, usage_5h REAL, usage_1d REAL, usage_7d REAL, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests INTEGER, quota_requests_used INTEGER, rpm INTEGER);
                         CREATE TABLE IF NOT EXISTS api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);",
                    )
                    .map_err(|e| StoreError::Database(e.to_string()))
                })
                .await
                .unwrap();
        }
        let cache = Arc::new(GatewayCache::connect(GatewayCacheConfig::default()).await);
        let auth = GatewayAuthStore::new(
            db,
            cache,
            AuthStoreConfig {
                master_api_key: Some("sk-master-super-secret".to_owned()),
                panel_sessions_file: Some(sessions_path.clone()),
                ..AuthStoreConfig::default()
            },
        );

        // 1) Master key constant-time verification
        let master = auth
            .authenticate_api_key("sk-master-super-secret")
            .await
            .unwrap()
            .expect("master key must authenticate");
        assert_eq!(master.id.as_str(), MASTER_API_KEY_ID);
        assert_eq!(master.role.as_str(), "master");
        assert_eq!(master.status.as_str(), "active");
        assert!(
            auth.authenticate_api_key("sk-wrong-key")
                .await
                .unwrap()
                .is_none()
        );

        // 2) Panel admin session -> master role; non-admin -> panel_user; expired -> None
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
            auth.authenticate_api_key(expired_tok)
                .await
                .unwrap()
                .is_none()
        );

        // 3) Synthetic keys must never enqueue billing deltas into api_keys table
        auth.record_billing_delta(BillingDelta {
            api_key_id: master.id.clone(),
            requests: 1,
            cost_usd: 1.0,
            ..BillingDelta::default()
        })
        .await
        .unwrap();
        auth.record_billing_delta(BillingDelta {
            api_key_id: panel_admin.id.clone(),
            requests: 1,
            cost_usd: 1.0,
            ..BillingDelta::default()
        })
        .await
        .unwrap();
        assert_eq!(auth.pending_billing_count(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod atomic_window_tests {
    use super::*;
    use crate::cache::GatewayCacheConfig;
    use crate::config::{DbBackend, StoreConfig};
    use crate::traits::AuthStore;
    use uuid::Uuid;

    #[tokio::test]
    async fn redisless_dual_process_concurrent_sqlite_billing_preserves_every_cent_and_rolls_windows_atomically()
     {
        let dir = std::env::temp_dir().join(format!("kin_atomic_auth_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let mk_db = || {
            StoreDatabase::open(&StoreConfig {
                data_dir: dir.clone(),
                db_driver: DbBackend::Sqlite,
                ..StoreConfig::default()
            })
            .unwrap()
        };

        let db_a = mk_db();
        if let StoreDatabase::Sqlite(ref sq) = db_a {
            sq.write(|conn| {
                conn.execute_batch(
                    "CREATE TABLE api_keys (
                        id TEXT PRIMARY KEY,
                        key_hash TEXT,
                        user_id TEXT,
                        status TEXT DEFAULT 'active',
                        allowed_vms TEXT DEFAULT '[]',
                        vm_pool_id TEXT,
                        allowed_models TEXT DEFAULT '[]',
                        quota REAL DEFAULT 0,
                        quota_used REAL DEFAULT 0,
                        rate_limit_5h REAL DEFAULT 0,
                        usage_5h REAL DEFAULT 0,
                        window_5h_start TEXT,
                        rate_limit_1d REAL DEFAULT 0,
                        usage_1d REAL DEFAULT 0,
                        window_1d_start TEXT,
                        rate_limit_7d REAL DEFAULT 0,
                        usage_7d REAL DEFAULT 0,
                        window_7d_start TEXT,
                        max_concurrency INTEGER DEFAULT 0,
                        category TEXT DEFAULT 'oauth',
                        group_type TEXT DEFAULT 'all',
                        group_id INTEGER,
                        expires_at TEXT,
                        quota_requests INTEGER DEFAULT 0,
                        quota_requests_used INTEGER DEFAULT 0,
                        requests INTEGER DEFAULT 0,
                        tokens_in INTEGER DEFAULT 0,
                        tokens_out INTEGER DEFAULT 0,
                        cache_read_tokens INTEGER DEFAULT 0,
                        cache_creation_tokens INTEGER DEFAULT 0,
                        rpm INTEGER DEFAULT 0,
                        last_used_at TEXT,
                        updated_at TEXT,
                        deleted_at TEXT
                    );
                    INSERT INTO api_keys (id, key_hash, status, quota)
                    VALUES ('k-race-1', 'hash-race-1', 'active', 100.0);",
                )
                .map_err(|e| StoreError::Database(e.to_string()))
            })
            .await
            .unwrap();
        }

        // Two completely independent GatewayAuthStore instances without Redis (simulating Rust + sibling writer)
        let db_b = mk_db();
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
        let check_row = |db: &StoreDatabase| {
            let db = db.clone();
            async move {
                if let StoreDatabase::Sqlite(ref sq) = db {
                    sq.read(|conn| {
                        conn.query_row(
                            "SELECT requests, quota_requests_used, tokens_in, tokens_out,
                                    quota_used, usage_5h, window_5h_start, usage_1d, usage_7d
                             FROM api_keys WHERE id = 'k-race-1'",
                            [],
                            |r| {
                                Ok((
                                    r.get::<_, i64>(0)?,
                                    r.get::<_, i64>(1)?,
                                    r.get::<_, i64>(2)?,
                                    r.get::<_, i64>(3)?,
                                    r.get::<_, f64>(4)?,
                                    r.get::<_, f64>(5)?,
                                    r.get::<_, Option<String>>(6)?,
                                    r.get::<_, f64>(7)?,
                                    r.get::<_, f64>(8)?,
                                ))
                            },
                        )
                        .map_err(|e| StoreError::Database(e.to_string()))
                    })
                    .await
                    .unwrap()
                } else {
                    unreachable!()
                }
            }
        };

        let (reqs, q_reqs, t_in, t_out, q_used, u5h, w5_start, u1d, u7d) = check_row(&db_a).await;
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
        if let StoreDatabase::Sqlite(ref sq) = db_a {
            sq.write(move |conn| {
                apply_billing_batch_sqlite(
                    conn,
                    &[AccumulatedBillingDelta {
                        key_id: "k-race-1".to_string(),
                        requests: 1,
                        quota_requests_used: 1,
                        cost_usd: 1.5,
                        last_used_at: Some(before_5h_iso.clone()),
                        ..Default::default()
                    }],
                    &before_5h_iso,
                )
            })
            .await
            .unwrap();
        }
        let (_, _, _, _, _, u5h_before, w5_before, u1d_before, _) = check_row(&db_a).await;
        assert!((u5h_before - 11.5).abs() < 1e-9);
        assert_eq!(w5_before, w5_start);
        assert!((u1d_before - 11.5).abs() < 1e-9);

        // Exact 5h boundary (`+18_000_000 ms`) -> `usage_5h` resets to `2.0`, while `usage_1d` & `usage_7d` accumulate to `13.5`!
        let at_5h_iso = ms_to_iso(initial_w5_ms + WINDOW_5H_MS);
        let at_5h_expected = at_5h_iso.clone();
        if let StoreDatabase::Sqlite(ref sq) = db_a {
            sq.write(move |conn| {
                apply_billing_batch_sqlite(
                    conn,
                    &[AccumulatedBillingDelta {
                        key_id: "k-race-1".to_string(),
                        requests: 1,
                        quota_requests_used: 1,
                        cost_usd: 2.0,
                        last_used_at: Some(at_5h_iso.clone()),
                        ..Default::default()
                    }],
                    &at_5h_iso,
                )
            })
            .await
            .unwrap();
        }
        let (_, _, _, _, q_after, u5h_after, w5_after, u1d_after, u7d_after) =
            check_row(&db_a).await;
        assert!((q_after - 13.5).abs() < 1e-9);
        assert!((u5h_after - 2.0).abs() < 1e-9);
        assert_eq!(w5_after.as_deref(), Some(at_5h_expected.as_str()));
        assert!((u1d_after - 13.5).abs() < 1e-9);
        assert!((u7d_after - 13.5).abs() < 1e-9);

        let _ = std::fs::remove_dir_all(dir);
    }
}
