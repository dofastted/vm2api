//! Configuration resolved from the same environment variables as the Node build
//! (`src/lib/db/pg/config.mjs` `resolveCacheConfig`). PostgreSQL connection settings are not
//! resolved here: the repositories borrow the gateway-store pool (see [`crate::pool::Db`]) and the
//! migration runner opens its own session with [`crate::pool::connect_direct`].

use crate::jscompat_local::{js_trim, parse_int10};
use serde_json::{Value, json};

const DEFAULT_CACHE_L1_MAX_ITEMS: i64 = 8_192;
const EMBEDDED_DEFAULT_CACHE_L1_MAX_ITEMS: i64 = 1_024;

/// Environment lookup; tests pass a map, production uses the process environment.
pub trait Env {
    fn get(&self, key: &str) -> Option<String>;
}

/// The real process environment.
pub struct ProcessEnv;

impl Env for ProcessEnv {
    fn get(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }
}

impl<S: std::hash::BuildHasher> Env for std::collections::HashMap<String, String, S> {
    fn get(&self, key: &str) -> Option<String> {
        std::collections::HashMap::get(self, key).cloned()
    }
}

impl Env for serde_json::Map<String, Value> {
    fn get(&self, key: &str) -> Option<String> {
        match serde_json::Map::get(self, key) {
            Some(Value::String(s)) => Some(s.clone()),
            _ => None,
        }
    }
}

/// `parseIntClamped(raw, fallback, min, max)`.
pub fn parse_int_clamped(raw: Option<&str>, fallback: i64, min: i64, max: i64) -> i64 {
    let Some(raw) = raw else { return fallback };
    if raw.is_empty() {
        return fallback;
    }
    match parse_int10(raw) {
        Some(n) if n.is_finite() => (n as i64).clamp(min, max),
        _ => fallback,
    }
}

/// `parseBool(raw, fallback)`.
pub fn parse_bool(raw: Option<&str>, fallback: bool) -> bool {
    let Some(raw) = raw else { return fallback };
    if raw.is_empty() {
        return fallback;
    }
    match js_trim(raw).to_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => true,
        "0" | "false" | "no" | "off" => false,
        _ => fallback,
    }
}

fn is_gateway_embedded(env: &dyn Env) -> bool {
    env.get("KIN_GATEWAY_EMBEDDED")
        .map(|v| js_trim(&v) == "1")
        .unwrap_or(false)
}

/// `resolveCacheConfig(env)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheConfig {
    pub disabled: bool,
    pub l1_max_items: i64,
    pub default_ttl_ms: i64,
    pub api_key_ttl_ms: i64,
    pub billing_ttl_ms: i64,
    pub dashboard_ttl_ms: i64,
    pub scheduler_ttl_ms: i64,
    pub live_list_cache_ttl_ms: i64,
}

impl CacheConfig {
    pub fn resolve(env: &dyn Env) -> CacheConfig {
        let default_l1 = if is_gateway_embedded(env) {
            EMBEDDED_DEFAULT_CACHE_L1_MAX_ITEMS
        } else {
            DEFAULT_CACHE_L1_MAX_ITEMS
        };
        let g = |k: &str| env.get(k);
        CacheConfig {
            disabled: parse_bool(g("VM2API_CACHE_DISABLED").as_deref(), false),
            l1_max_items: parse_int_clamped(
                g("VM2API_CACHE_L1_MAX_ITEMS").as_deref(),
                default_l1,
                128,
                200_000,
            ),
            default_ttl_ms: parse_int_clamped(
                g("VM2API_CACHE_TTL_MS").as_deref(),
                60_000,
                1_000,
                3_600_000,
            ),
            api_key_ttl_ms: parse_int_clamped(
                g("VM2API_APIKEY_CACHE_TTL_MS").as_deref(),
                60_000,
                1_000,
                600_000,
            ),
            billing_ttl_ms: parse_int_clamped(
                g("VM2API_BILLING_CACHE_TTL_MS").as_deref(),
                300_000,
                5_000,
                3_600_000,
            ),
            dashboard_ttl_ms: parse_int_clamped(
                g("VM2API_DASHBOARD_CACHE_TTL_MS").as_deref(),
                15_000,
                1_000,
                300_000,
            ),
            scheduler_ttl_ms: parse_int_clamped(
                g("VM2API_SCHEDULER_CACHE_TTL_MS").as_deref(),
                10_000,
                1_000,
                120_000,
            ),
            live_list_cache_ttl_ms: parse_int_clamped(
                g("VM2API_LIVE_LIST_CACHE_TTL_MS").as_deref(),
                1_000,
                0,
                10_000,
            ),
        }
    }

    pub fn from_env() -> CacheConfig {
        Self::resolve(&ProcessEnv)
    }

    pub fn to_node_json(&self) -> Value {
        json!({
            "disabled": self.disabled,
            "l1MaxItems": self.l1_max_items,
            "defaultTtlMs": self.default_ttl_ms,
            "apiKeyTtlMs": self.api_key_ttl_ms,
            "billingTtlMs": self.billing_ttl_ms,
            "dashboardTtlMs": self.dashboard_ttl_ms,
            "schedulerTtlMs": self.scheduler_ttl_ms,
            "liveListCacheTtlMs": self.live_list_cache_ttl_ms,
        })
    }
}

/// Log writer knobs read from env by Node (`VM2API_LOG_SYNC_COMMIT`, `VM2API_PG_LOG_MAX_DEBUG_BYTES`).
pub fn log_sync_commit_from_env(env: &dyn Env) -> bool {
    let raw = env.get("VM2API_LOG_SYNC_COMMIT").unwrap_or_default();
    matches!(js_trim(&raw).to_lowercase().as_str(), "on" | "true" | "1")
}

/// `resolveLockTimeoutMs()` (`src/lib/db/pg/migrations-runner.mjs`):
/// `VM2API_PG_MIGRATION_LOCK_TIMEOUT_MS`, default 3000, `0` disables `lock_timeout`.
pub fn migration_lock_timeout_ms(env: &dyn Env) -> i64 {
    const DEFAULT: i64 = 3_000;
    let Some(raw) = env.get("VM2API_PG_MIGRATION_LOCK_TIMEOUT_MS") else {
        return DEFAULT;
    };
    if raw.is_empty() {
        return DEFAULT;
    }
    let n = crate::jscompat_local::string_to_number(&raw);
    if !n.is_finite() || n < 0.0 {
        return DEFAULT;
    }
    n.trunc() as i64
}
