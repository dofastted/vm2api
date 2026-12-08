use crate::cache::GatewayCache;
use crate::config::{
    PanelAdminConfig, PanelSessionStoreMode, resolve_panel_admin_from_env,
    resolve_panel_session_store_mode_from_env,
};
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
const PANEL_SESSION_REDIS_KEY_PREFIX: &str = "session:panel:";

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

/// Concrete production `AuthStore` supporting L1 (`DashMap`) + L2 Redis + PG18,
/// rolling 5h/1d/7d windows, distributed concurrency slots, two-phase Redis Lua billing
/// write-behind (routed to `redis-state` when configured), and synchronous cap-hit
/// immediate flush + invalidation.
pub struct GatewayAuthStore {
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
        let panel_session_store_mode = config
            .panel_session_store_mode
            .unwrap_or_else(resolve_panel_session_store_mode_from_env);
        let panel_admin = config
            .panel_admin
            .unwrap_or_else(resolve_panel_admin_from_env);
        let store = Arc::new(Self {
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

    async fn accumulate_dirty_usage(&self, entry: &AccumulatedBillingDelta) {
        if entry.is_empty() {
            return;
        }
        if let Some(mut conn) = self.cache.state_redis_connection() {
            let hash_key = self
                .cache
                .redis_key(&format!("{}{}", BILLING_DELTA_HASH_PREFIX, entry.key_id));
            let dirty_key = self.cache.redis_key(BILLING_DIRTY_SET_KEY);
            let script = accumulate_key_usage_script();
            let res: Option<i32> = self
                .cache
                .state_redis_op(async {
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
        let Some(mut conn) = self.cache.state_redis_connection() else {
            return 0;
        };
        let dirty_key = self.cache.redis_key(BILLING_DIRTY_SET_KEY);
        let zset_key = self.cache.redis_key(BILLING_INFLIGHT_ZSET_KEY);
        let script = reclaim_key_usage_script();
        let mut reclaimed = 0usize;
        for key_id in key_ids {
            if self.cache.is_state_redis_circuit_open() {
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
                .state_redis_op(async {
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

        if let Some(mut conn) = self.cache.state_redis_connection() {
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
                        to_reclaim.insert(id);
                    }
                }
            }
            if !to_reclaim.is_empty() && !self.cache.is_state_redis_circuit_open() {
                let ids: Vec<String> = to_reclaim.into_iter().collect();
                reclaimed_count += self.reclaim_redis_inflight_keys(&ids).await;
            }

            // Step B: Peek candidate dirty keyIds via SRANDMEMBER (non-destructive).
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
                        let mut acked_ids = Vec::new();
                        let mut failed_ids = Vec::new();

                        for key_id in key_ids {
                            if self.cache.is_state_redis_circuit_open() {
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
                                .state_redis_op(async {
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
                        if !acked_ids.is_empty() && !self.cache.is_state_redis_circuit_open() {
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
                                .state_redis_op(async { pipe.query_async(&mut conn).await })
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
        }
    }

    /// Flush up to `batch_size` dirty billing deltas to PG18 (sorted `UNNEST`).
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

        // 4. Authoritative DB lookup (PG18 pool)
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
        if let Some(mut conn) = self.cache.state_redis_connection() {
            let slot_key = self
                .cache
                .redis_key(&format!("{}{}", CONC_SLOT_PREFIX, scope));
            let active_key = self.cache.redis_key(CONC_ACTIVE_INDEX_KEY);
            let script = acquire_slot_script();
            let res: Option<i32> = self
                .cache
                .state_redis_op(async {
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
                    "CREATE TABLE users (id TEXT PRIMARY KEY, username TEXT NOT NULL, role TEXT, status TEXT, deleted_at TEXT);
                     INSERT INTO users (id, username, role, status) VALUES ('u_alice', 'alice', 'admin', 'active');
                     INSERT INTO users (id, username, role, status) VALUES ('u_bob', 'bob', 'user', 'active');
                     CREATE TABLE groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                     CREATE TABLE api_keys (id TEXT PRIMARY KEY, key TEXT, key_hash TEXT, status TEXT, user_id TEXT, group_id BIGINT, max_concurrency BIGINT, quota DOUBLE PRECISION, quota_used DOUBLE PRECISION, rate_limit_5h DOUBLE PRECISION, rate_limit_1d DOUBLE PRECISION, rate_limit_7d DOUBLE PRECISION, usage_5h DOUBLE PRECISION, usage_1d DOUBLE PRECISION, usage_7d DOUBLE PRECISION, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests BIGINT, quota_requests_used BIGINT, rpm BIGINT, owner_id TEXT, permission_tier TEXT, pool_binding_mode TEXT, default_pool_id TEXT, api_endpoint_id TEXT, allowed_endpoints TEXT, allowed_gemini_envs TEXT);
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
                    "CREATE TABLE users (id TEXT PRIMARY KEY, role TEXT, status TEXT, deleted_at TEXT);
                     CREATE TABLE groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                     CREATE TABLE api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);
                     CREATE TABLE api_keys (
                        id TEXT PRIMARY KEY,
                        key_hash TEXT,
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
        apply_billing_batch_pg(
            &pg.pool,
            &[AccumulatedBillingDelta {
                key_id: "k-race-1".to_string(),
                requests: 1,
                quota_requests_used: 1,
                cost_usd: 1.5,
                last_used_at: Some(before_5h_iso.clone()),
                ..Default::default()
            }],
            &before_5h_iso,
            true,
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
        apply_billing_batch_pg(
            &pg.pool,
            &[AccumulatedBillingDelta {
                key_id: "k-race-1".to_string(),
                requests: 1,
                quota_requests_used: 1,
                cost_usd: 2.0,
                last_used_at: Some(at_5h_iso.clone()),
                ..Default::default()
            }],
            &at_5h_iso,
            true,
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
}
