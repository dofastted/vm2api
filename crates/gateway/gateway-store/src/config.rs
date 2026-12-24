use crate::error::StoreError;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const SQLITE_REMOVED_ERROR: &str = "SQLite runtime was removed in v2.0.0; migrate to PostgreSQL 18 via `deploy/install.sh upgrade --migrate-pg --version v2.0.251` then upgrade again, or stay pinned on SQLITE_LAST_TAG (`--keep-sqlite`).";

pub const DEFAULT_PG_POOL_MAX: usize = 24;
pub const MIN_PG_POOL_MAX: usize = 4;
pub const MAX_PG_POOL_MAX: usize = 200;
pub const DEFAULT_PG_CONNECT_TIMEOUT_MS: u64 = 10_000;
pub const DEFAULT_REDIS_KEY_PREFIX: &str = "vm2api:";
pub const DEFAULT_REDIS_COMMAND_TIMEOUT_MS: u64 = 2_000;
pub const DEFAULT_REDIS_CONNECT_TIMEOUT_MS: u64 = 3_000;

/// Per-body Unicode scalar limit, independent of the byte budget for the entire PG row.
pub const DEFAULT_MAX_DEBUG_BODY_CHARS: usize = 200_000;
pub const MIN_DEBUG_BODY_CHARS: usize = 1_000;
pub const MAX_DEBUG_BODY_CHARS: usize = 500_000;

pub fn debug_body_chars_override(value: &serde_json::Value) -> Option<usize> {
    // The panel's JS-compatible parser canonicalizes e.g. 50000.0 to an integer,
    // while the file watcher reads the original JSON number with serde_json.
    let chars = value.as_f64()?;
    if chars.fract() != 0.0
        || !(MIN_DEBUG_BODY_CHARS as f64..=MAX_DEBUG_BODY_CHARS as f64).contains(&chars)
    {
        return None;
    }
    Some(chars as usize)
}

/// Missing/null routing values inherit the environment without pinning it on unrelated saves.
pub fn resolve_debug_body_chars(logging: Option<&serde_json::Value>) -> usize {
    let env = std::env::var("KIN_REQUEST_LOG_DEBUG_CHARS").ok();
    resolve_debug_body_chars_with_env(logging, env.as_deref())
}

pub fn resolve_debug_body_chars_with_env(
    logging: Option<&serde_json::Value>,
    env: Option<&str>,
) -> usize {
    logging
        .and_then(|l| l.get("debug_body_chars"))
        .and_then(debug_body_chars_override)
        .unwrap_or_else(|| {
            env.and_then(|s| s.trim().parse::<usize>().ok())
                .unwrap_or(DEFAULT_MAX_DEBUG_BODY_CHARS)
                .clamp(MIN_DEBUG_BODY_CHARS, MAX_DEBUG_BODY_CHARS)
        })
}

const DEFAULT_PG_PORT: u16 = 5432;
const DEFAULT_REDIS_PORT: u16 = 6379;

fn default_pg_pool_max() -> usize {
    DEFAULT_PG_POOL_MAX
}

fn default_pg_connect_timeout_ms() -> u64 {
    DEFAULT_PG_CONNECT_TIMEOUT_MS
}

fn default_redis_key_prefix() -> String {
    DEFAULT_REDIS_KEY_PREFIX.to_string()
}

fn default_redis_command_timeout_ms() -> u64 {
    DEFAULT_REDIS_COMMAND_TIMEOUT_MS
}

fn default_redis_connect_timeout_ms() -> u64 {
    DEFAULT_REDIS_CONNECT_TIMEOUT_MS
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DbBackend {
    #[default]
    Postgres,
}

/// Panel session backing mode matching `src/lib/core/security.mjs` (`VM2API_SESSION_STORE`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PanelSessionStoreMode {
    #[default]
    Redis,
    File,
}

/// Configured env-admin identity metadata matching `getPanelAdmin()` without retaining
/// the plaintext password in memory.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PanelAdminConfig {
    pub username: String,
    pub password_configured: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoreConfig {
    pub project_root: PathBuf,
    pub data_dir: PathBuf,
    pub db_driver: DbBackend,
    pub database_url: Option<String>,
    pub redis_url: Option<String>,
    #[serde(default)]
    pub redis_state_url: Option<String>,
    pub routing_file: PathBuf,
    #[serde(default = "default_pg_pool_max")]
    pub pg_pool_max: usize,
    #[serde(default = "default_pg_connect_timeout_ms")]
    pub pg_connect_timeout_ms: u64,
    #[serde(default = "default_redis_key_prefix")]
    pub redis_key_prefix: String,
    #[serde(default = "default_redis_command_timeout_ms")]
    pub redis_command_timeout_ms: u64,
    #[serde(default = "default_redis_connect_timeout_ms")]
    pub redis_connect_timeout_ms: u64,
}

impl Default for StoreConfig {
    fn default() -> Self {
        Self {
            project_root: PathBuf::from("."),
            data_dir: PathBuf::from("data"),
            db_driver: DbBackend::Postgres,
            database_url: None,
            redis_url: None,
            redis_state_url: None,
            routing_file: PathBuf::from("config/routing.json"),
            pg_pool_max: DEFAULT_PG_POOL_MAX,
            pg_connect_timeout_ms: DEFAULT_PG_CONNECT_TIMEOUT_MS,
            redis_key_prefix: DEFAULT_REDIS_KEY_PREFIX.to_string(),
            redis_command_timeout_ms: DEFAULT_REDIS_COMMAND_TIMEOUT_MS,
            redis_connect_timeout_ms: DEFAULT_REDIS_CONNECT_TIMEOUT_MS,
        }
    }
}

fn env_get(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

fn first_non_empty<F: Fn(&str) -> Option<String>>(get: &F, keys: &[&str]) -> Option<String> {
    for &k in keys {
        if let Some(val) = get(k) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn parse_bool_flag(raw: Option<&str>, fallback: bool) -> bool {
    let Some(v) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return fallback;
    };
    match v.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => true,
        "0" | "false" | "no" | "off" => false,
        _ => fallback,
    }
}

fn parse_u64_clamped(raw: Option<&str>, fallback: u64, min: u64, max: u64) -> u64 {
    raw.and_then(|s| s.trim().parse::<u64>().ok())
        .map(|n| n.clamp(min, max))
        .unwrap_or(fallback)
}

fn percent_encode_userinfo(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Resolve PostgreSQL connection URL from environment variables, aligned 1:1 with
/// `src/lib/db/pg/config.mjs` (`resolvePgConfig` + `buildPgConnectionString`).
pub fn resolve_pg_database_url_from_env() -> Option<String> {
    resolve_pg_database_url_from_lookup(env_get)
}

pub fn resolve_pg_database_url_from_lookup<F>(get: F) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(url) = first_non_empty(&get, &["VM2API_DATABASE_URL", "DATABASE_URL"]) {
        return Some(url);
    }

    let host = first_non_empty(&get, &["VM2API_PG_HOST", "DATABASE_HOST", "PGHOST"])?;
    let port = parse_u64_clamped(
        first_non_empty(&get, &["VM2API_PG_PORT", "DATABASE_PORT", "PGPORT"]).as_deref(),
        DEFAULT_PG_PORT as u64,
        1,
        65_535,
    ) as u16;
    let user = first_non_empty(&get, &["VM2API_PG_USER", "DATABASE_USER", "PGUSER"])
        .unwrap_or_else(|| "vm2api".to_string());
    let password = first_non_empty(
        &get,
        &["VM2API_PG_PASSWORD", "DATABASE_PASSWORD", "PGPASSWORD"],
    );
    let database = first_non_empty(
        &get,
        &["VM2API_PG_DATABASE", "DATABASE_DBNAME", "PGDATABASE"],
    )
    .unwrap_or_else(|| "vm2api".to_string());

    let user_enc = percent_encode_userinfo(&user);
    let auth = match password {
        Some(pass) => format!("{user_enc}:{}", percent_encode_userinfo(&pass)),
        None => user_enc,
    };
    let db_enc = percent_encode_userinfo(&database);

    let ssl_mode =
        first_non_empty(&get, &["DATABASE_SSLMODE", "PGSSLMODE"]).map(|s| s.to_ascii_lowercase());
    let ssl_query = match ssl_mode.as_deref() {
        Some("verify-full") => "?sslmode=verify-full",
        Some("verify-ca") => "?sslmode=verify-ca",
        Some("require" | "allow" | "true") => "?sslmode=require",
        Some("prefer") => "?sslmode=prefer",
        _ => "?sslmode=disable",
    };
    let root_cert = first_non_empty(&get, &["DATABASE_SSLROOTCERT", "PGSSLROOTCERT"]);
    let cert_query = root_cert
        .as_deref()
        .map(|p| format!("&sslrootcert={}", percent_encode_userinfo(p)))
        .unwrap_or_default();

    Some(format!(
        "postgresql://{auth}@{host}:{port}/{db_enc}{ssl_query}{cert_query}"
    ))
}

/// Resolve optional Redis connection URL from environment variables, aligned 1:1 with
/// `src/lib/db/pg/config.mjs` (`resolveRedisConfig`).
/// Returns `None` when `VM2API_REDIS_DISABLED` is truthy or no Redis URL/host is configured.
pub fn resolve_redis_url_from_env() -> Option<String> {
    resolve_redis_url_from_lookup(env_get)
}

pub fn resolve_redis_url_from_lookup<F>(get: F) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    if parse_bool_flag(get("VM2API_REDIS_DISABLED").as_deref(), false) {
        return None;
    }

    if let Some(url) = first_non_empty(&get, &["VM2API_REDIS_URL", "REDIS_URL"]) {
        return Some(url);
    }

    let host = first_non_empty(&get, &["VM2API_REDIS_HOST", "REDIS_HOST"])?;
    let port = parse_u64_clamped(
        first_non_empty(&get, &["VM2API_REDIS_PORT", "REDIS_PORT"]).as_deref(),
        DEFAULT_REDIS_PORT as u64,
        1,
        65_535,
    ) as u16;
    let password = first_non_empty(&get, &["VM2API_REDIS_PASSWORD", "REDIS_PASSWORD"]);
    let db = parse_u64_clamped(
        first_non_empty(&get, &["VM2API_REDIS_DB", "REDIS_DB"]).as_deref(),
        0,
        0,
        15,
    );
    let tls = parse_bool_flag(get("REDIS_ENABLE_TLS").as_deref(), false);
    let scheme = if tls { "rediss" } else { "redis" };
    let auth = match password {
        Some(pass) => format!(":{}@", percent_encode_userinfo(&pass)),
        None => String::new(),
    };
    Some(format!("{scheme}://{auth}{host}:{port}/{db}"))
}

fn is_loopback_host(raw: &str) -> bool {
    let trimmed = raw
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if trimmed == "localhost" {
        return true;
    }
    trimmed
        .parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

fn extract_url_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let after_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let authority = after_scheme.split(['/', '?', '#']).next()?.trim();
    if authority.is_empty() {
        return None;
    }
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next()?
    } else if let Some((h, _port)) = host_port.rsplit_once(':') {
        if h.contains(':') { host_port } else { h }
    } else {
        host_port
    };
    let host = host.trim();
    if host.is_empty() {
        None
    } else {
        Some(host.to_string())
    }
}

/// Resolve optional dedicated stateful Redis (`redis-state`) connection URL from environment
/// variables, aligned 1:1 with Node's `REDIS_STATE_URL` contract.
/// Returns `None` when `VM2API_REDIS_DISABLED` / `VM2API_REDIS_STATE_DISABLED` is truthy, when no
/// dedicated state Redis URL/host is configured, or when Compose injects a loopback
/// `REDIS_STATE_HOST` fallback while primary `REDIS_URL`/`REDIS_HOST` targets an external host.
pub fn resolve_redis_state_url_from_env() -> Option<String> {
    resolve_redis_state_url_from_lookup(env_get)
}

pub fn resolve_redis_state_url_from_lookup<F>(get: F) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    if parse_bool_flag(get("VM2API_REDIS_DISABLED").as_deref(), false)
        || parse_bool_flag(get("VM2API_REDIS_STATE_DISABLED").as_deref(), false)
    {
        return None;
    }

    if let Some(url) = first_non_empty(&get, &["VM2API_REDIS_STATE_URL", "REDIS_STATE_URL"]) {
        return Some(url);
    }

    let host = match first_non_empty(&get, &["VM2API_REDIS_STATE_HOST"]) {
        Some(explicit) => explicit,
        None => {
            let fallback_host = first_non_empty(&get, &["REDIS_STATE_HOST"])?;
            if is_loopback_host(&fallback_host) {
                let primary_host = first_non_empty(&get, &["VM2API_REDIS_URL", "REDIS_URL"])
                    .and_then(|u| extract_url_host(&u))
                    .or_else(|| first_non_empty(&get, &["VM2API_REDIS_HOST", "REDIS_HOST"]));
                if primary_host
                    .as_deref()
                    .is_some_and(|h| !is_loopback_host(h))
                {
                    return None;
                }
            }
            fallback_host
        }
    };
    let port = parse_u64_clamped(
        first_non_empty(&get, &["VM2API_REDIS_STATE_PORT", "REDIS_STATE_PORT"]).as_deref(),
        DEFAULT_REDIS_PORT as u64,
        1,
        65_535,
    ) as u16;
    let password = first_non_empty(
        &get,
        &["VM2API_REDIS_STATE_PASSWORD", "REDIS_STATE_PASSWORD"],
    );
    let db = parse_u64_clamped(
        first_non_empty(&get, &["VM2API_REDIS_STATE_DB", "REDIS_STATE_DB"]).as_deref(),
        0,
        0,
        15,
    );
    let tls_raw = first_non_empty(
        &get,
        &["VM2API_REDIS_STATE_ENABLE_TLS", "REDIS_STATE_ENABLE_TLS"],
    );
    let tls = parse_bool_flag(tls_raw.as_deref(), false);
    let scheme = if tls { "rediss" } else { "redis" };
    let auth = match password {
        Some(pass) => format!(":{}@", percent_encode_userinfo(&pass)),
        None => String::new(),
    };
    Some(format!("{scheme}://{auth}{host}:{port}/{db}"))
}

/// Resolve active database driver (`postgres` only) from env, matching `resolveDbDriver`.
/// Rejects explicit `sqlite` / `sqlite3` selection fail-closed with [`SQLITE_REMOVED_ERROR`].
pub fn resolve_db_driver_from_env() -> Result<DbBackend, StoreError> {
    resolve_db_driver_from_lookup(env_get)
}

pub fn resolve_db_driver_from_lookup<F>(get: F) -> Result<DbBackend, StoreError>
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(raw) = first_non_empty(&get, &["VM2API_DB_DRIVER", "DB_DRIVER"]) {
        match raw.to_ascii_lowercase().as_str() {
            "postgres" | "postgresql" | "pg" => return Ok(DbBackend::Postgres),
            "sqlite" | "sqlite3" => {
                return Err(StoreError::Config(SQLITE_REMOVED_ERROR.to_string()));
            }
            other => {
                return Err(StoreError::Config(format!(
                    "unsupported database driver '{other}'; only PostgreSQL 18 ('postgres') is supported ({SQLITE_REMOVED_ERROR})"
                )));
            }
        }
    }
    Ok(DbBackend::Postgres)
}

/// Resolve PG pool max connections (`VM2API_PG_POOL_MAX` / `VM2API_DB_MAX_OPEN_CONNS` /
/// `DATABASE_MAX_OPEN_CONNS`), clamped to `4..=200`, defaulting to `24`.
pub fn resolve_pg_pool_max_from_env() -> usize {
    resolve_pg_pool_max_from_lookup(env_get)
}

pub fn resolve_pg_pool_max_from_lookup<F>(get: F) -> usize
where
    F: Fn(&str) -> Option<String>,
{
    let raw = first_non_empty(
        &get,
        &[
            "VM2API_PG_POOL_MAX",
            "VM2API_DB_MAX_OPEN_CONNS",
            "DATABASE_MAX_OPEN_CONNS",
        ],
    );
    parse_u64_clamped(
        raw.as_deref(),
        DEFAULT_PG_POOL_MAX as u64,
        MIN_PG_POOL_MAX as u64,
        MAX_PG_POOL_MAX as u64,
    ) as usize
}

pub fn resolve_pg_connect_timeout_ms_from_env() -> u64 {
    parse_u64_clamped(
        env_get("VM2API_DB_CONNECT_TIMEOUT_MS").as_deref(),
        DEFAULT_PG_CONNECT_TIMEOUT_MS,
        1_000,
        120_000,
    )
}

pub fn resolve_redis_key_prefix_from_env() -> String {
    first_non_empty(&env_get, &["VM2API_REDIS_KEY_PREFIX"])
        .unwrap_or_else(|| DEFAULT_REDIS_KEY_PREFIX.to_string())
}

pub fn resolve_redis_command_timeout_ms_from_env() -> u64 {
    parse_u64_clamped(
        env_get("VM2API_REDIS_COMMAND_TIMEOUT_MS").as_deref(),
        DEFAULT_REDIS_COMMAND_TIMEOUT_MS,
        200,
        30_000,
    )
}

pub fn resolve_redis_connect_timeout_ms_from_env() -> u64 {
    parse_u64_clamped(
        env_get("VM2API_REDIS_CONNECT_TIMEOUT_MS").as_deref(),
        DEFAULT_REDIS_CONNECT_TIMEOUT_MS,
        500,
        30_000,
    )
}

/// Resolve panel session store switch matching `src/lib/core/security.mjs`
/// (`VM2API_SESSION_STORE=file|redis`, default `redis`).
pub fn resolve_panel_session_store_mode_from_env() -> PanelSessionStoreMode {
    resolve_panel_session_store_mode_from_lookup(env_get)
}

pub fn resolve_panel_session_store_mode_from_lookup<F>(get: F) -> PanelSessionStoreMode
where
    F: Fn(&str) -> Option<String>,
{
    match first_non_empty(&get, &["VM2API_SESSION_STORE"])
        .as_deref()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("file") => PanelSessionStoreMode::File,
        _ => PanelSessionStoreMode::Redis,
    }
}

/// Resolve configured env-admin metadata matching `src/lib/core/security.mjs` (`getPanelAdmin`),
/// without retaining the plaintext password in memory.
pub fn resolve_panel_admin_from_env() -> PanelAdminConfig {
    resolve_panel_admin_from_lookup(env_get)
}

pub fn resolve_panel_admin_from_lookup<F>(get: F) -> PanelAdminConfig
where
    F: Fn(&str) -> Option<String>,
{
    let username = ["VM2API_ADMIN_USER", "KIN_ADMIN_USER"]
        .iter()
        .find_map(|k| get(k).filter(|v| !v.is_empty()))
        .unwrap_or_else(|| "admin".to_string());
    let password_configured = ["VM2API_ADMIN_PASSWORD", "KIN_ADMIN_PASSWORD"]
        .iter()
        .any(|k| get(k).is_some_and(|v| !v.is_empty()));
    PanelAdminConfig {
        username,
        password_configured,
    }
}
