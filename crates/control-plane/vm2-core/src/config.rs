//! Process configuration from the environment: Node `loadConfig()` (core/config.mjs:233) plus the
//! env-derived values server.mjs reads at boot (role, lock wait, drain timeout, admin, DB secret,
//! panel CORS origins). Values are kept as JS doubles where Node keeps `Number(...)` results, so a
//! bad value behaves the same (NaN stays NaN; callers decide).

use crate::env::EnvMap;
use crate::jscompat_local::number::{math_round, string_to_number};
use crate::jscompat_local::string::js_trim;
use crate::jscompat_local::value::{Js, prop, to_number};
use serde_json::Value;
use std::path::{Component, Path, PathBuf};

const STREAM_IDLE_TIMEOUT_MIN_MS: f64 = 30_000.0;
const STREAM_IDLE_TIMEOUT_MAX_MS: f64 = 3_600_000.0;
pub const MAX_ACCOUNTS_PER_REQUEST: f64 = 16.0;
pub const DEFAULT_MAX_ACCOUNTS_PER_REQUEST: f64 = 4.0;
pub const DEFAULT_QUEUE_KEEPALIVE_DELAY_MS: f64 = 50_000.0;
pub const QUEUE_KEEPALIVE_DELAY_MAX_MS: f64 = 90_000.0;
pub const DEFAULT_MAX_REQUEST_BYTES: f64 = 32.0 * 1024.0 * 1024.0;
const DEFAULT_DRAIN_TIMEOUT_MS: f64 = 25_000.0;
const EMBEDDED_DRAIN_TIMEOUT_MS: f64 = 5_000.0;

/// `path.resolve(cwd, p)` (lexical, POSIX).
pub fn node_path_resolve(cwd: &Path, p: &str) -> PathBuf {
    let joined = if p.starts_with('/') {
        PathBuf::from(p)
    } else {
        cwd.join(p)
    };
    let mut out = PathBuf::from("/");
    for c in joined.components() {
        match c {
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(n) => out.push(n),
        }
    }
    out
}

/// core/config.mjs:30 `streamIdleTimeoutMs(routing, fallbackMs)`.
pub fn stream_idle_timeout_ms(routing: Js<'_>, fallback_ms: f64) -> f64 {
    let ms = to_number(prop(prop(routing, "failover"), "stream_idle_timeout_ms"));
    if !ms.is_finite() || ms <= 0.0 {
        return fallback_ms;
    }
    STREAM_IDLE_TIMEOUT_MAX_MS.min(STREAM_IDLE_TIMEOUT_MIN_MS.max(math_round(ms)))
}

/// `Number(process.env.KIN_STREAM_IDLE_TIMEOUT) || 180_000`.
pub fn env_stream_idle_fallback(env: &EnvMap) -> f64 {
    let v = env.number("KIN_STREAM_IDLE_TIMEOUT");
    if v == 0.0 || v.is_nan() { 180_000.0 } else { v }
}

/// core/config.mjs:55 `queueKeepaliveDelayMs(routing, fallbackMs)`; `fallback_ms` is `undefined` → `None`.
pub fn queue_keepalive_delay_ms(env: &EnvMap, routing: Js<'_>, fallback_ms: Option<f64>) -> f64 {
    let env_raw = env.get("KIN_QUEUE_KEEPALIVE_DELAY");
    let env_ms = match env_raw {
        Some(r) if !js_trim(r).is_empty() => string_to_number(r),
        _ => f64::NAN,
    };
    let fallback = match fallback_ms {
        Some(f) if f.is_finite() => f,
        _ if env_ms.is_finite() && env_ms >= 0.0 => env_ms,
        _ => DEFAULT_QUEUE_KEEPALIVE_DELAY_MS,
    };
    let raw = prop(prop(routing, "failover"), "queue_keepalive_delay_ms");
    let ms = match raw {
        None | Some(Value::Null) => fallback,
        Some(Value::String(s)) if s.is_empty() => fallback,
        v => to_number(v),
    };
    let chosen = if ms.is_finite() && ms >= 0.0 {
        ms
    } else if fallback >= 0.0 {
        fallback
    } else {
        DEFAULT_QUEUE_KEEPALIVE_DELAY_MS
    };
    QUEUE_KEEPALIVE_DELAY_MAX_MS.min(math_round(chosen))
}

/// core/config.mjs:79 `maxRequestBytes(routing, fallbackBytes)`.
pub fn max_request_bytes(routing: Js<'_>, fallback_bytes: f64) -> f64 {
    let mib = to_number(prop(prop(routing, "failover"), "max_request_mib"));
    if !mib.is_finite() || mib <= 0.0 {
        return fallback_bytes;
    }
    128f64.min(8f64.max(math_round(mib))) * 1024.0 * 1024.0
}

/// core/config.mjs:87 `inboundBodyLimit(routing, ceilingBytes)`.
pub fn inbound_body_limit(routing: Js<'_>, ceiling_bytes: f64) -> f64 {
    let cap = if ceiling_bytes.is_finite() && ceiling_bytes > 0.0 {
        ceiling_bytes
    } else {
        DEFAULT_MAX_REQUEST_BYTES
    };
    cap.min(max_request_bytes(routing, DEFAULT_MAX_REQUEST_BYTES))
}

/// core/config.mjs:119 `isBindWildcardHost`.
pub fn is_bind_wildcard_host(host: &str) -> bool {
    matches!(
        js_trim(host).to_lowercase().as_str(),
        "0.0.0.0" | "::" | "[::]"
    )
}

/// core/config.mjs:133 `resolvePublicHost`.
pub fn resolve_public_host(env: &EnvMap) -> Option<String> {
    let h = js_trim(env.get("PUBLIC_HOST").unwrap_or(""));
    if h.is_empty() || is_bind_wildcard_host(h) {
        None
    } else {
        Some(h.to_owned())
    }
}

/// core/config.mjs:145 `embeddedGatewayEndpoint` → (host, port).
pub fn embedded_gateway_endpoint(env: &EnvMap) -> Option<(String, u16)> {
    if js_trim(env.get("KIN_GATEWAY_EMBEDDED").unwrap_or("")) != "1" {
        return None;
    }
    let raw = js_trim(env.get("KIN_GATEWAY_LISTEN_PORT").unwrap_or(""));
    let port = string_to_number(raw);
    if raw.is_empty() || !(port.trunc() == port && (1.0..=65_535.0).contains(&port)) {
        return None;
    }
    Some((
        js_trim(env.get("KIN_GATEWAY_LISTEN_HOST").unwrap_or("")).to_owned(),
        port as u16,
    ))
}

fn trim_public_base_url(raw: Option<&str>) -> Option<String> {
    let s = js_trim(raw?).trim_end_matches('/').to_owned();
    if s.is_empty() { None } else { Some(s) }
}

/// core/config.mjs:158 `resolvePublicBaseUrl(env, port)`; `port` defaults to the embedded port or
/// `Number(PORT || 8787)`.
pub fn resolve_public_base_url(env: &EnvMap, port: Option<f64>) -> Option<String> {
    if let Some(explicit) = trim_public_base_url(env.get("PUBLIC_BASE_URL")) {
        return Some(explicit);
    }
    let host = resolve_public_host(env)?;
    let port = port.unwrap_or_else(|| {
        embedded_gateway_endpoint(env)
            .map_or_else(|| env.number_or("PORT", 8787.0), |(_, p)| f64::from(p))
    });
    let scheme = js_trim(env.or("PUBLIC_SCHEME", "http"));
    let scheme = if scheme.is_empty() { "http" } else { scheme };
    let suffix = if scheme != "https" {
        format!(":{}", crate::jscompat_local::number_to_string(port))
    } else {
        String::new()
    };
    Some(format!("{scheme}://{host}{suffix}"))
}

/// graceful-shutdown.mjs:20 `resolveDrainTimeoutMs`.
pub fn resolve_drain_timeout_ms(env: &EnvMap) -> f64 {
    if let Some(raw) = env.get("KIN_SHUTDOWN_DRAIN_TIMEOUT_MS") {
        if !js_trim(raw).is_empty() {
            let parsed = string_to_number(raw);
            if parsed.is_finite() && parsed > 0.0 {
                return parsed;
            }
        }
    }
    if env.get("KIN_GATEWAY_EMBEDDED") == Some("1") {
        EMBEDDED_DRAIN_TIMEOUT_MS
    } else {
        DEFAULT_DRAIN_TIMEOUT_MS
    }
}

fn parse_non_negative(raw: Option<&str>, fallback: f64) -> f64 {
    match raw {
        Some(r) if !js_trim(r).is_empty() => {
            let n = string_to_number(r);
            if n.is_finite() && n >= 0.0 {
                n
            } else {
                fallback
            }
        }
        _ => fallback,
    }
}

/// `cfg.limits` (core/config.mjs:265).
#[derive(Debug, Clone, PartialEq)]
pub struct Limits {
    pub max_body_bytes: f64,
    pub upstream_timeout_ms: f64,
    pub stream_idle_timeout_ms: f64,
    pub stream_keepalive_ms: f64,
    pub queue_keepalive_delay_ms: f64,
    pub rate_capacity: f64,
    pub rate_refill: f64,
    pub rate_capacity_explicit: bool,
}

/// `cfg.paths` (core/config.mjs:280) plus the routing.json location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    /// Node's `ROOT` (the `src/` directory).
    pub root: PathBuf,
    pub project: PathBuf,
    pub captures: PathBuf,
    /// `KIN_DATA_DIR || <root>/data` (Node `paths.data`; holds `run/handover-load.json`).
    pub data: PathBuf,
    /// `<project>/data`: the control-plane lock directory and egress state (server.mjs:320).
    pub state: PathBuf,
    pub routing_file: PathBuf,
}

/// Everything vm2d reads from the environment at boot.
#[derive(Debug, Clone, PartialEq)]
pub struct CoreConfig {
    /// `Number(PORT || 8787)`; NaN when PORT is not numeric.
    pub port: f64,
    pub host: String,
    pub public_host: Option<String>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub rewrite_enabled: bool,
    pub limits: Limits,
    pub paths: Paths,
    pub admin_username: String,
    pub admin_password: String,
    /// `KIN_STANDBY=1` and no `KIN_STANDBY_ACTIVE_FILE` on disk (server.mjs:330).
    pub standby: bool,
    /// `KIN_STANDBY=1` (server.mjs:333).
    pub bluegreen: bool,
    /// `Number(KIN_STANDBY_LOCK_WAIT_SEC) || 30`.
    pub lock_wait_sec: f64,
    pub drain_timeout_ms: f64,
    pub db_secret: Option<String>,
    pub cors_origins: Vec<String>,
    pub embedded_endpoint: Option<(String, u16)>,
    /// `VM2API_BOOTSTRAP_LOCK_FD` (the entrypoint's fd 9).
    pub bootstrap_lock_fd: Option<i32>,
}

impl CoreConfig {
    /// `loadConfig()` + boot env reads. `root` is Node's `ROOT`; `cwd` resolves relative paths.
    pub fn from_env(env: &EnvMap, root: &Path, cwd: &Path) -> Self {
        let project = match env.get("KIN_PROJECT_ROOT").filter(|v| !v.is_empty()) {
            Some(p) => node_path_resolve(cwd, p),
            None => node_path_resolve(cwd, &format!("{}/..", root.display())),
        };
        let routing_override = js_trim(env.get("KIN_ROUTING_FILE").unwrap_or(""));
        let routing_file = if routing_override.is_empty() {
            let primary = project.join("config").join("routing.json");
            if primary.exists() {
                primary
            } else {
                let legacy = project.join("src").join("config").join("routing.json");
                if legacy.exists() { legacy } else { primary }
            }
        } else {
            PathBuf::from(routing_override)
        };
        let captures = env
            .get("KIN_CAPTURES_DIR")
            .filter(|v| !v.is_empty())
            .map_or_else(|| root.join("captures"), PathBuf::from);
        let data = env
            .get("KIN_DATA_DIR")
            .filter(|v| !v.is_empty())
            .map_or_else(|| root.join("data"), PathBuf::from);
        let state = project.join("data");
        let stream_idle = stream_idle_timeout_ms(None, env_stream_idle_fallback(env));
        let rate_cap_raw = env.get("KIN_RATE_CAP");
        let active_file = env.get("KIN_STANDBY_ACTIVE_FILE").filter(|v| !v.is_empty());
        let lock_wait = env.number("KIN_STANDBY_LOCK_WAIT_SEC");
        Self {
            port: env.number_or("PORT", 8787.0),
            host: env.or("HOST", "0.0.0.0").to_owned(),
            public_host: resolve_public_host(env),
            base_url: resolve_public_base_url(env, None),
            api_key: env
                .first_truthy(&["VM2API_API_KEY", "KIN_API_KEY"])
                .map(str::to_owned),
            rewrite_enabled: matches!(env.get("KIN_REWRITE"), Some("1" | "true")),
            limits: Limits {
                max_body_bytes: env.number_or("KIN_MAX_BODY", 128.0 * 1024.0 * 1024.0),
                upstream_timeout_ms: env.number_or("KIN_UPSTREAM_TIMEOUT", 600_000.0),
                stream_idle_timeout_ms: stream_idle,
                stream_keepalive_ms: env.number_or("KIN_STREAM_KEEPALIVE", 10_000.0),
                queue_keepalive_delay_ms: queue_keepalive_delay_ms(env, None, None),
                rate_capacity: parse_non_negative(rate_cap_raw, 60.0),
                rate_refill: parse_non_negative(env.get("KIN_RATE_REFILL"), 1.0),
                rate_capacity_explicit: env.is_set_non_blank("KIN_RATE_CAP"),
            },
            paths: Paths {
                root: root.to_owned(),
                project,
                captures,
                data,
                state,
                routing_file,
            },
            admin_username: env
                .first_truthy(&["VM2API_ADMIN_USER", "KIN_ADMIN_USER"])
                .unwrap_or("admin")
                .to_owned(),
            admin_password: env
                .first_truthy(&["VM2API_ADMIN_PASSWORD", "KIN_ADMIN_PASSWORD"])
                .unwrap_or("")
                .to_owned(),
            standby: env.get("KIN_STANDBY") == Some("1")
                && !active_file.is_some_and(|f| Path::new(f).exists()),
            bluegreen: env.get("KIN_STANDBY") == Some("1"),
            lock_wait_sec: if lock_wait == 0.0 || lock_wait.is_nan() {
                30.0
            } else {
                lock_wait
            },
            drain_timeout_ms: resolve_drain_timeout_ms(env),
            db_secret: env
                .first_truthy(&["VM2API_DB_SECRET", "KIN_DB_SECRET"])
                .map(str::to_owned),
            cors_origins: parse_panel_cors_origins(env),
            embedded_endpoint: embedded_gateway_endpoint(env),
            bootstrap_lock_fd: env
                .get("VM2API_BOOTSTRAP_LOCK_FD")
                .and_then(|v| v.trim().parse().ok()),
        }
    }

    /// The listen port, when `PORT` is a valid TCP port (`0` = any).
    pub fn listen_port(&self) -> Option<u16> {
        (self.port.is_finite()
            && self.port.trunc() == self.port
            && (0.0..=65_535.0).contains(&self.port))
        .then_some(self.port as u16)
    }
}

fn normalize_http_origin(value: &str) -> Option<String> {
    let trimmed = js_trim(value);
    if trimmed.is_empty() {
        return None;
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("https://{trimmed}")
    };
    let url = url::Url::parse(&candidate).ok()?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

/// http/cors.mjs:41 `parsePanelCorsOrigins` (insertion-ordered set).
pub fn parse_panel_cors_origins(env: &EnvMap) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let raw = env.get("PANEL_CORS_ORIGINS").unwrap_or("");
    for piece in raw.split(|c: char| c == ',' || crate::jscompat_local::is_js_space(c)) {
        if let Some(o) = normalize_http_origin(piece) {
            if !out.contains(&o) {
                out.push(o);
            }
        }
    }
    if let Some(base) = resolve_public_base_url(env, None) {
        if let Ok(u) = url::Url::parse(&base) {
            let o = u.origin().ascii_serialization();
            if o != "null" && !out.contains(&o) {
                out.push(o);
            }
        }
    }
    out
}
