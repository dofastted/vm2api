//! Panel configuration resolved from the environment the same way the Node process does
//! (`src/lib/core/config.mjs:116-171,233-276`, `src/lib/core/security.mjs:99-104`).

use crate::jscompat_local::js_trim;
use std::collections::BTreeMap;

/// A snapshot of environment variables (so tests and goldens can pass synthetic envs).
#[derive(Clone, Debug, Default)]
pub struct Env {
    vars: BTreeMap<String, String>,
}

impl Env {
    pub fn from_process() -> Self {
        Self {
            vars: std::env::vars().collect(),
        }
    }

    pub fn from_pairs<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        Self {
            vars: pairs
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect(),
        }
    }

    /// `env.NAME` (`undefined` -> `None`).
    pub fn get(&self, name: &str) -> Option<&str> {
        self.vars.get(name).map(String::as_str)
    }

    /// `env.A || env.B || ...` (first non-empty).
    pub fn first_non_empty(&self, names: &[&str]) -> Option<&str> {
        names
            .iter()
            .find_map(|n| self.get(n).filter(|v| !v.is_empty()))
    }
}

/// JavaScript `Number(string)`.
pub fn js_number(raw: &str) -> f64 {
    let s = js_trim(raw);
    if s.is_empty() {
        return 0.0;
    }
    match s {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    let lower = s.to_ascii_lowercase();
    for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        if let Some(digits) = lower.strip_prefix(prefix) {
            if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
                return f64::NAN;
            }
            return digits.chars().fold(0f64, |acc, c| {
                acc * f64::from(radix) + f64::from(c.to_digit(radix).unwrap_or(0))
            });
        }
    }
    // StrDecimalLiteral: [+-] (digits [. digits?] | . digits) [e [+-] digits]
    let bytes = s.as_bytes();
    let mut i = 0;
    if matches!(bytes.first(), Some(b'+' | b'-')) {
        i += 1;
    }
    let int_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let int_digits = i - int_start;
    let mut frac_digits = 0;
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        let fs = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        frac_digits = i - fs;
    }
    if int_digits + frac_digits == 0 {
        return f64::NAN;
    }
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        i += 1;
        if matches!(bytes.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        let es = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == es {
            return f64::NAN;
        }
    }
    if i != bytes.len() {
        return f64::NAN;
    }
    s.parse::<f64>().unwrap_or(f64::NAN)
}

/// `String(number)` for the values the panel formats (ports, counters).
pub fn js_number_to_string(n: f64) -> String {
    if n.is_nan() {
        "NaN".to_owned()
    } else if n.is_infinite() {
        if n > 0.0 {
            "Infinity".to_owned()
        } else {
            "-Infinity".to_owned()
        }
    } else if n == 0.0 {
        "0".to_owned()
    } else if n.fract() == 0.0 && n.abs() < 1e21 {
        format!("{n:.0}")
    } else {
        format!("{n}")
    }
}

const BIND_WILDCARD_HOSTS: &[&str] = &["0.0.0.0", "::", "[::]"];

/// `isBindWildcardHost(host)`.
pub fn is_bind_wildcard_host(host: &str) -> bool {
    BIND_WILDCARD_HOSTS.contains(&js_trim(host).to_lowercase().as_str())
}

/// `resolvePublicHost(env)`.
pub fn resolve_public_host(env: &Env) -> Option<String> {
    let host = js_trim(env.get("PUBLIC_HOST").unwrap_or(""));
    if host.is_empty() || is_bind_wildcard_host(host) {
        return None;
    }
    Some(host.to_owned())
}

/// `embeddedGatewayEndpoint(env)?.port`.
pub fn embedded_gateway_port(env: &Env) -> Option<u16> {
    if js_trim(env.get("KIN_GATEWAY_EMBEDDED").unwrap_or("")) != "1" {
        return None;
    }
    let raw = js_trim(env.get("KIN_GATEWAY_LISTEN_PORT").unwrap_or(""));
    let port = js_number(raw);
    if raw.is_empty()
        || port.fract() != 0.0
        || !port.is_finite()
        || !(1.0..=65535.0).contains(&port)
    {
        return None;
    }
    Some(port as u16)
}

/// `resolvePublicBaseUrl(env)`.
pub fn resolve_public_base_url(env: &Env) -> Option<String> {
    if let Some(raw) = env.get("PUBLIC_BASE_URL") {
        let trimmed = js_trim(raw).trim_end_matches('/');
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    let host = resolve_public_host(env)?;
    let port = match embedded_gateway_port(env) {
        Some(p) => js_number_to_string(f64::from(p)),
        None => {
            let raw = env.get("PORT").filter(|v| !v.is_empty());
            js_number_to_string(raw.map_or(8787.0, js_number))
        }
    };
    let scheme_raw = env
        .get("PUBLIC_SCHEME")
        .filter(|v| !v.is_empty())
        .unwrap_or("http");
    let scheme = match js_trim(scheme_raw) {
        "" => "http",
        s => s,
    };
    if scheme == "https" {
        Some(format!("{scheme}://{host}"))
    } else {
        Some(format!("{scheme}://{host}:{port}"))
    }
}

/// `getPanelAdmin()`: env admin credentials (`VM2API_ADMIN_USER` / `KIN_ADMIN_USER`, default `admin`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PanelAdmin {
    pub username: String,
    pub password: String,
}

impl PanelAdmin {
    pub fn from_env(env: &Env) -> Self {
        Self {
            username: env
                .first_non_empty(&["VM2API_ADMIN_USER", "KIN_ADMIN_USER"])
                .unwrap_or("admin")
                .to_owned(),
            password: env
                .first_non_empty(&["VM2API_ADMIN_PASSWORD", "KIN_ADMIN_PASSWORD"])
                .unwrap_or("")
                .to_owned(),
        }
    }
}

/// Everything the panel foundation needs from the process configuration.
#[derive(Clone, Debug)]
pub struct PanelConfig {
    /// Master key (`VM2API_API_KEY` / `KIN_API_KEY`): Bearer access as admin `master`.
    pub api_key: Option<String>,
    /// `cfg.base_url`.
    pub base_url: Option<String>,
    /// `x-kin-rewrite` on JSON responses (`KIN_REWRITE`).
    pub rewrite_enabled: bool,
    /// `KIN_RATE_CAP` (default 60) / `KIN_RATE_REFILL` (default 1/s) for `panel:<user>`.
    pub rate_capacity: f64,
    pub rate_refill_per_sec: f64,
    /// Master key is only throttled when `KIN_RATE_CAP` is set explicitly.
    pub rate_capacity_explicit: bool,
    /// `KIN_MAX_BODY` (default 128 MiB).
    pub max_body_bytes: usize,
    pub admin: PanelAdmin,
    /// The environment used for CORS / cookie decisions (`PANEL_CORS_ORIGINS`, `PUBLIC_*`).
    pub env: Env,
    /// `VERSION` reported by `/api/panel/me`.
    pub version: String,
}

fn parse_non_negative_env(raw: Option<&str>, fallback: f64) -> f64 {
    match raw {
        None => fallback,
        Some(r) if js_trim(r).is_empty() => fallback,
        Some(r) => {
            let n = js_number(r);
            if n.is_finite() && n >= 0.0 {
                n
            } else {
                fallback
            }
        }
    }
}

impl PanelConfig {
    pub fn from_env(env: Env) -> Self {
        let rate_cap_raw = env.get("KIN_RATE_CAP");
        let max_body = env
            .get("KIN_MAX_BODY")
            .filter(|v| !v.is_empty())
            .map_or(128.0 * 1024.0 * 1024.0, js_number);
        Self {
            api_key: env
                .first_non_empty(&["VM2API_API_KEY", "KIN_API_KEY"])
                .map(str::to_owned),
            base_url: resolve_public_base_url(&env),
            rewrite_enabled: matches!(env.get("KIN_REWRITE"), Some("1" | "true")),
            rate_capacity: parse_non_negative_env(rate_cap_raw, 60.0),
            rate_refill_per_sec: parse_non_negative_env(env.get("KIN_RATE_REFILL"), 1.0),
            rate_capacity_explicit: rate_cap_raw.is_some_and(|v| !js_trim(v).is_empty()),
            max_body_bytes: if max_body.is_finite() && max_body > 0.0 {
                max_body as usize
            } else {
                128 * 1024 * 1024
            },
            admin: PanelAdmin::from_env(&env),
            version: String::new(),
            env,
        }
    }
}

impl Default for PanelConfig {
    fn default() -> Self {
        Self::from_env(Env::default())
    }
}
