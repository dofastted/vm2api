//! SSOT request log mode resolution, redaction, response capture, and
//! `request_log_debug` record assembly aligned with Node's
//! `src/lib/admin/request-log.mjs` and `src/lib/core/security.mjs`.

use gateway_proto::CapturedSseResponse;
use gateway_store::{RequestDebugRow, RoutingSnapshot, UsageLogRow};
use http::HeaderMap;
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::sync::LazyLock;

/// Default maximum character count per captured inbound/outbound/response body
/// (`KIN_REQUEST_LOG_DEBUG_CHARS`, matching `request-log.mjs:665`).
pub const DEFAULT_MAX_DEBUG_BODY_CHARS: usize = 200_000;

const SNAP_MAX_STRING: usize = 80;
const SNAP_MAX_ARRAY: usize = 24;
const SNAP_MAX_DEPTH: usize = 6;
const SNAP_MAX_TOTAL: usize = 12_000;
const SUMMARIZE_MAX_ROLES: usize = 256;
const REDACT_MAX_DEPTH: usize = 32;
const HEADER_VALUE_MAX_CHARS: usize = 512;

/// Request logging mode aligned 1:1 with `src/lib/admin/request-log.mjs` (`off | normal | debug`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RequestLogMode {
    Off,
    #[default]
    Normal,
    Debug,
}

impl RequestLogMode {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "normal" => Some(Self::Normal),
            "debug" => Some(Self::Debug),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Normal => "normal",
            Self::Debug => "debug",
        }
    }
}

/// Effective per-request logging policy derived exclusively from operator configuration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResolvedRequestLog {
    /// Effective logging mode for this request (`off` | `normal` | `debug`).
    pub mode: RequestLogMode,
    /// Whether outbound request headers/body may be stored in `request_log_debug`.
    ///
    /// Security invariant: outbound bodies carry gateway rewrites (persona / overlay),
    /// so only the operator's configured `debug` mode may enable them.
    pub capture_outbound: bool,
    /// Character/byte cap for individual inbound/outbound/response body previews.
    pub max_debug_body_chars: usize,
}

impl Default for ResolvedRequestLog {
    fn default() -> Self {
        Self {
            mode: RequestLogMode::Normal,
            capture_outbound: false,
            max_debug_body_chars: DEFAULT_MAX_DEBUG_BODY_CHARS,
        }
    }
}

impl ResolvedRequestLog {
    pub const fn is_off(self) -> bool {
        matches!(self.mode, RequestLogMode::Off)
    }

    pub const fn is_debug(self) -> bool {
        matches!(self.mode, RequestLogMode::Debug)
    }

    pub const fn as_str(self) -> &'static str {
        self.mode.as_str()
    }
}

/// Resolve operator-configured log mode from `RoutingSnapshot` + optional `KIN_REQUEST_LOG_MODE`.
///
/// Mirrors `src/server.mjs:888` + `src/lib/admin/routing-runtime.mjs:884`:
/// - `KIN_REQUEST_LOG_MODE` wins at boot (`routing.version <= 1`) so E2E/ops can force `off|debug`.
/// - Once `routing.json` is hot-updated via Panel PUT (`routing.version > 1`), `routing.logging.mode`
///   takes precedence.
/// - When `KIN_REQUEST_LOG_MODE` is unset, `routing.logging.mode` is always authoritative, falling
///   back to `normal`.
pub fn resolve_configured_log_mode(
    routing: &RoutingSnapshot,
    env_mode: Option<&str>,
) -> RequestLogMode {
    let routing_mode = routing
        .raw
        .get("logging")
        .and_then(|v| v.get("mode"))
        .and_then(Value::as_str)
        .and_then(RequestLogMode::parse);
    let parsed_env = env_mode.and_then(RequestLogMode::parse);
    if routing.version > 1 {
        routing_mode
            .or(parsed_env)
            .unwrap_or(RequestLogMode::Normal)
    } else {
        parsed_env
            .or(routing_mode)
            .unwrap_or(RequestLogMode::Normal)
    }
}

/// Pure, env-injected resolver for deterministic unit tests and production use.
pub fn resolve_request_log_with_env(
    routing: &RoutingSnapshot,
    _headers: &HeaderMap,
    env_mode: Option<&str>,
    env_max_debug_chars: Option<&str>,
) -> ResolvedRequestLog {
    let configured = resolve_configured_log_mode(routing, env_mode);
    let max_debug_body_chars = env_max_debug_chars
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_MAX_DEBUG_BODY_CHARS);
    ResolvedRequestLog {
        mode: configured,
        capture_outbound: configured == RequestLogMode::Debug,
        max_debug_body_chars,
    }
}

/// Resolve per-request logging policy from the live `RoutingSnapshot` and operator environment.
pub fn resolve_request_log(routing: &RoutingSnapshot, headers: &HeaderMap) -> ResolvedRequestLog {
    let env_mode = std::env::var("KIN_REQUEST_LOG_MODE").ok();
    let env_max = std::env::var("KIN_REQUEST_LOG_DEBUG_CHARS").ok();
    resolve_request_log_with_env(routing, headers, env_mode.as_deref(), env_max.as_deref())
}

fn truncate_chars(s: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return "";
    }
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

const REDACTED_SECRET: &str = "***REDACTED***";

static RE_PEM_PRIVATE_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?is)-----BEGIN(?: [A-Z0-9]+)* PRIVATE KEY-----.*?(?:-----END(?: [A-Z0-9]+)* PRIVATE KEY-----|$)",
    )
    .unwrap()
});
static RE_CREDENTIALED_URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b([a-z][a-z0-9+.-]*://)[^/@\s]+@").unwrap());
static RE_BEARER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bBearer[ \t]+[A-Za-z0-9._~+/=-]+").unwrap()
});
static RE_SECRET_QUERY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)([?&](?:api[_-]?key|key|access[_-]?token|refresh[_-]?token|id[_-]?token|token|password|passwd|secret|credential)=)[^&#"'\\\s]+"#,
    )
    .unwrap()
});
static RE_SECRET_ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)((?:^|[,{;\s])["']?(?:authorization|password|passwd|passphrase|secret|credentials?|private[_-]?key|api[_-]?key|access[_-]?token|refresh[_-]?token|id[_-]?token|auth[_-]?token|session[_-]?(?:token|key)|client[_-]?secret|[a-z][a-z0-9_-]{0,127}token|token)["']?\s*[:=]\s*)("(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|[^,;&}\s]+)"#,
    )
    .unwrap()
});
static RE_KNOWN_SECRET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\b(?:",
        r"sk-[A-Za-z0-9_-]{8,}",
        r"|(?:rk|pk)_live_[A-Za-z0-9]{16,}",
        r"|[a-z]{2,4}_sk_[A-Za-z0-9_-]{20,}",
        r"|gh[pousr]_[A-Za-z0-9]{30,}",
        r"|github_pat_[A-Za-z0-9_]{36,}",
        r"|glpat-[A-Za-z0-9_-]{20,}",
        r"|AIza[0-9A-Za-z_-]{24,}",
        r"|xox[abposr]-[0-9A-Za-z-]{10,}",
        r"|(?:AKIA|ASIA)[0-9A-Z]{16}",
        r"|(?:hf|gsk)_[A-Za-z0-9]{24,}",
        r"|xai-[A-Za-z0-9_-]{24,}",
        r"|npm_[A-Za-z0-9]{30,}",
        r"|ya29\.[A-Za-z0-9_-]{20,}",
        r"|1//[0-9A-Za-z_-]{16,}",
        r"|eyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}",
        r")\b",
    ))
    .unwrap()
});

/// Mask structured-text assignments, private keys, credentialed URLs, and common token families.
pub fn redact_secrets_str(input: &str) -> String {
    let out = RE_PEM_PRIVATE_KEY.replace_all(input, REDACTED_SECRET);
    let out = RE_CREDENTIALED_URL.replace_all(&out, "$1***REDACTED***@");
    let out = RE_BEARER.replace_all(&out, "Bearer ***REDACTED***");
    let out = RE_SECRET_QUERY.replace_all(&out, "$1***REDACTED***");
    let out = RE_SECRET_ASSIGNMENT.replace_all(&out, |captures: &regex::Captures<'_>| {
        let secret = &captures[2];
        let quote = match secret.as_bytes().first() {
            Some(b'"') => "\"",
            Some(b'\'') => "'",
            _ if captures[1].trim_end().ends_with(':') => "\"",
            _ => "",
        };
        format!("{}{quote}{REDACTED_SECRET}{quote}", &captures[1])
    });
    RE_KNOWN_SECRET
        .replace_all(&out, REDACTED_SECRET)
        .into_owned()
}

fn is_sensitive_header(lower_key: &str) -> bool {
    matches!(
        lower_key,
        "authorization"
            | "proxy-authorization"
            | "x-api-key"
            | "x-goog-api-key"
            | "cookie"
            | "set-cookie"
            | "x-panel-token"
            | "x-internal-token"
            | "x-scheduler-token"
    )
}

fn redact_header_value(lower_key: &str, raw_value: &str) -> String {
    if is_sensitive_header(lower_key) || is_sensitive_body_key(lower_key) {
        "***REDACTED***".to_owned()
    } else {
        let masked = redact_secrets_str(raw_value);
        truncate_chars(&masked, HEADER_VALUE_MAX_CHARS).to_owned()
    }
}

/// Redact an HTTP `HeaderMap` for `request_log_debug` storage (`redactHeaders` parity).
pub fn redact_header_map(headers: &HeaderMap) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in headers {
        let key = k.as_str().to_ascii_lowercase();
        let Ok(raw) = v.to_str() else {
            continue;
        };
        let sanitized = redact_header_value(&key, raw);
        match out.get_mut(&key) {
            Some(Value::Array(arr)) => arr.push(Value::String(sanitized)),
            Some(prev) => {
                let first = std::mem::replace(prev, Value::Null);
                *prev = Value::Array(vec![first, Value::String(sanitized)]);
            }
            None => {
                out.insert(key, Value::String(sanitized));
            }
        }
    }
    out
}

/// Redact a `BTreeMap<String, String>` header map for `request_log_debug` storage.
pub fn redact_headers_btree(headers: &BTreeMap<String, String>) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in headers {
        let key = k.trim().to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        out.insert(key.clone(), Value::String(redact_header_value(&key, v)));
    }
    out
}

/// Redact a JSON header map (e.g. from CRAG `kin_outbound_headers` SSE event).
pub fn redact_headers_json(raw: &Value) -> Option<Map<String, Value>> {
    let obj = raw
        .get("headers")
        .and_then(Value::as_object)
        .or_else(|| raw.as_object())?;
    let mut out = Map::new();
    for (k, v) in obj {
        let key = k.trim().to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        if is_sensitive_header(&key) || is_sensitive_body_key(&key) {
            out.insert(key, Value::String("***REDACTED***".to_owned()));
        } else if let Some(s) = v.as_str() {
            out.insert(key.clone(), Value::String(redact_header_value(&key, s)));
        } else if let Some(arr) = v.as_array() {
            let items: Vec<Value> = arr
                .iter()
                .map(|item| match item.as_str() {
                    Some(s) => Value::String(redact_header_value(&key, s)),
                    None => item.clone(),
                })
                .collect();
            out.insert(key, Value::Array(items));
        } else {
            out.insert(key, v.clone());
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

fn is_image_data_key(key: &str) -> bool {
    matches!(key, "data" | "base64" | "b64_json")
}

/// Replace inline base64 image payloads with compact byte-length placeholders
/// (`redactImagePayloads` parity in `request-log.mjs:509-538`).
pub fn redact_image_payloads(value: &Value) -> Value {
    redact_image_payloads_depth(value, 0)
}

fn redact_image_payloads_depth(value: &Value, depth: usize) -> Value {
    if depth >= REDACT_MAX_DEPTH {
        return Value::String("[MaxDepth]".to_owned());
    }
    match value {
        Value::Array(arr) => Value::Array(
            arr.iter()
                .map(|v| redact_image_payloads_depth(v, depth + 1))
                .collect(),
        ),
        Value::Object(map) => {
            let ty = map.get("type").and_then(Value::as_str).unwrap_or("");
            let is_image = matches!(ty, "image" | "input_image" | "image_url")
                || map.contains_key("source")
                || map.contains_key("image_url");
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if is_image_data_key(k) {
                    if let Some(s) = v.as_str() {
                        if s.len() > 32 {
                            out.insert(k.clone(), Value::String(format!("…[{} bytes]", s.len())));
                            continue;
                        }
                    }
                }
                if is_image && k == "source" {
                    if let Some(src) = v.as_object() {
                        let bytes = src.get("data").and_then(Value::as_str).map_or(0, str::len);
                        out.insert(
                            k.clone(),
                            json!({
                                "type": src.get("type").and_then(Value::as_str).unwrap_or("base64"),
                                "media_type": src.get("media_type").cloned().unwrap_or(Value::Null),
                                "url": src.get("url").is_some_and(|u| !u.is_null() && u.as_str() != Some("")),
                                "bytes": bytes,
                            }),
                        );
                        continue;
                    }
                }
                if is_image && k == "image_url" {
                    if let Some(iu) = v.as_object() {
                        out.insert(
                            k.clone(),
                            json!({
                                "url": iu.get("url").is_some_and(|u| !u.is_null() && u.as_str() != Some("")),
                                "detail": iu.get("detail").cloned().unwrap_or(Value::Null),
                            }),
                        );
                        continue;
                    }
                }
                out.insert(k.clone(), redact_image_payloads_depth(v, depth + 1));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn is_sensitive_body_key(key: &str) -> bool {
    let mut normalized = String::with_capacity(key.len() + 4);
    for ch in key.chars() {
        if ch.is_ascii_uppercase() {
            if !normalized.is_empty() && !normalized.ends_with('_') {
                normalized.push('_');
            }
            normalized.push(ch.to_ascii_lowercase());
        } else if ch.is_ascii_alphanumeric() {
            normalized.push(ch.to_ascii_lowercase());
        } else if !normalized.is_empty() && !normalized.ends_with('_') {
            normalized.push('_');
        }
    }
    let normalized = normalized.trim_matches('_');
    let compact: String = normalized.chars().filter(|ch| *ch != '_').collect();
    if [
        "apikey",
        "privatekey",
        "clientsecret",
        "accesstoken",
        "refreshtoken",
        "idtoken",
        "authtoken",
    ]
    .contains(&compact.as_str())
    {
        return true;
    }
    if normalized == "token" || normalized.ends_with("_token") {
        return true;
    }
    [
        "authorization",
        "proxy_authorization",
        "password",
        "passwd",
        "passphrase",
        "secret",
        "cookie",
        "set_cookie",
        "credential",
        "credentials",
        "private_key",
        "api_key",
        "access_token",
        "refresh_token",
        "id_token",
        "auth_token",
        "bearer_token",
        "session_token",
        "session_key",
        "client_secret",
        "oauth_client_secret",
    ]
    .iter()
    .any(|phrase| {
        normalized == *phrase
            || normalized.starts_with(&format!("{phrase}_"))
            || normalized.ends_with(&format!("_{phrase}"))
            || normalized.contains(&format!("_{phrase}_"))
    })
}

fn redact_secret_values(value: &Value, depth: usize) -> Value {
    if depth >= REDACT_MAX_DEPTH {
        return Value::String("[MaxDepth]".to_owned());
    }
    match value {
        Value::String(s) => Value::String(redact_secrets_str(s)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| redact_secret_values(item, depth + 1))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (key, nested) in map {
                let value = if is_sensitive_body_key(key) {
                    Value::String(REDACTED_SECRET.to_owned())
                } else {
                    redact_secret_values(nested, depth + 1)
                };
                out.insert(key.clone(), value);
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Produce a compact sanitized snapshot of an inbound request body
/// (`sanitizeRequestBodySnapshot` parity in `request-log.mjs:540-604`).
pub fn sanitize_request_body_snapshot(value: &Value) -> Value {
    let snap = sanitize_snapshot_inner(value, 0);
    if let Ok(raw) = serde_json::to_string(&snap) {
        let char_len = raw.chars().count();
        if char_len > SNAP_MAX_TOTAL {
            return json!({
                "_truncated": true,
                "_chars": char_len,
                "preview": truncate_chars(&raw, SNAP_MAX_TOTAL),
            });
        }
        if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
            return parsed;
        }
    }
    snap
}

fn sanitize_snapshot_inner(value: &Value, depth: usize) -> Value {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
        Value::String(s) => {
            let redacted = redact_secrets_str(s);
            let char_len = redacted.chars().count();
            if char_len > SNAP_MAX_STRING {
                Value::String(format!(
                    "{}…[{char_len}]",
                    truncate_chars(&redacted, SNAP_MAX_STRING)
                ))
            } else {
                Value::String(redacted)
            }
        }
        Value::Array(arr) => {
            if depth >= SNAP_MAX_DEPTH {
                return Value::String("[MaxDepth]".to_owned());
            }
            let mut items: Vec<Value> = arr
                .iter()
                .take(SNAP_MAX_ARRAY)
                .map(|v| sanitize_snapshot_inner(v, depth + 1))
                .collect();
            if arr.len() > SNAP_MAX_ARRAY {
                items.push(Value::String(format!(
                    "…[{} more]",
                    arr.len() - SNAP_MAX_ARRAY
                )));
            }
            Value::Array(items)
        }
        Value::Object(map) => {
            if depth >= SNAP_MAX_DEPTH {
                return Value::String("[MaxDepth]".to_owned());
            }
            let ty = map.get("type").and_then(Value::as_str).unwrap_or("");
            let is_image = matches!(ty, "image" | "input_image" | "image_url")
                || map.contains_key("source")
                || map.contains_key("image_url");
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if is_sensitive_body_key(k) {
                    out.insert(k.clone(), Value::String(REDACTED_SECRET.to_owned()));
                    continue;
                }
                if k == "encrypted_content" {
                    let n = v.as_str().map_or(0, str::len);
                    out.insert(k.clone(), Value::String(format!("…[{n} chars]")));
                    continue;
                }
                if k == "tools" {
                    if let Some(arr) = v.as_array() {
                        let summarized: Vec<Value> = arr
                            .iter()
                            .take(SNAP_MAX_ARRAY)
                            .map(|t| {
                                let t_type =
                                    t.get("type").and_then(Value::as_str).unwrap_or("function");
                                let t_name = t.get("name").and_then(Value::as_str).or_else(|| {
                                    t.get("function")
                                        .and_then(|f| f.get("name"))
                                        .and_then(Value::as_str)
                                });
                                json!({ "type": t_type, "name": t_name })
                            })
                            .collect();
                        out.insert(k.clone(), Value::Array(summarized));
                        continue;
                    }
                }
                if is_image_data_key(k) {
                    if let Some(s) = v.as_str() {
                        if s.len() > 32 {
                            out.insert(k.clone(), Value::String(format!("…[{} bytes]", s.len())));
                            continue;
                        }
                    }
                }
                if is_image && k == "source" {
                    if let Some(src) = v.as_object() {
                        let bytes = src.get("data").and_then(Value::as_str).map_or(0, str::len);
                        out.insert(
                            k.clone(),
                            json!({
                                "type": src.get("type").and_then(Value::as_str).unwrap_or("base64"),
                                "media_type": src.get("media_type").cloned().unwrap_or(Value::Null),
                                "url": src.get("url").is_some_and(|u| !u.is_null() && u.as_str() != Some("")),
                                "bytes": bytes,
                            }),
                        );
                        continue;
                    }
                }
                out.insert(k.clone(), sanitize_snapshot_inner(v, depth + 1));
            }
            Value::Object(out)
        }
    }
}

fn system_instruction_len(value: Option<&Value>) -> usize {
    let Some(v) = value else {
        return 0;
    };
    if let Some(s) = v.as_str() {
        return s.chars().count();
    }
    if let Some(arr) = v.as_array() {
        return arr
            .iter()
            .map(|b| {
                b.as_str()
                    .or_else(|| b.get("text").and_then(Value::as_str))
                    .map_or(0, |s| s.chars().count())
            })
            .sum();
    }
    if let Some(parts) = v.get("parts").and_then(Value::as_array) {
        return parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .map(|s| s.chars().count())
            .sum();
    }
    0
}

/// Summarize structural metadata of a request body (`summarizeBody` parity in `request-log.mjs:312-355`).
pub fn summarize_body(body: &Value) -> Value {
    let Some(obj) = body.as_object() else {
        return json!({ "empty": true });
    };
    let messages = obj
        .get("messages")
        .and_then(Value::as_array)
        .or_else(|| obj.get("contents").and_then(Value::as_array));
    let roles: Vec<String> = match messages {
        Some(arr) if arr.len() <= SUMMARIZE_MAX_ROLES => arr
            .iter()
            .filter_map(|m| m.get("role").and_then(Value::as_str).map(str::to_owned))
            .collect(),
        Some(arr) => {
            let half = SUMMARIZE_MAX_ROLES / 2;
            arr.iter()
                .take(half)
                .chain(arr.iter().skip(arr.len().saturating_sub(half)))
                .filter_map(|m| m.get("role").and_then(Value::as_str).map(str::to_owned))
                .collect()
        }
        None => Vec::new(),
    };
    let gc = obj
        .get("generationConfig")
        .or_else(|| obj.get("generation_config"));
    let system_len = system_instruction_len(obj.get("system"))
        .max(system_instruction_len(
            obj.get("systemInstruction")
                .or_else(|| obj.get("system_instruction")),
        ))
        .max(system_instruction_len(obj.get("instructions")));
    let has_thinking = obj.get("thinking").is_some_and(|v| !v.is_null())
        || obj.get("reasoning").is_some_and(|v| !v.is_null())
        || obj.get("reasoning_effort").is_some_and(|v| !v.is_null())
        || gc
            .and_then(|g| g.get("thinkingConfig").or_else(|| g.get("thinking_config")))
            .is_some_and(|v| !v.is_null());
    let max_tokens = obj
        .get("max_tokens")
        .or_else(|| obj.get("max_output_tokens"))
        .or_else(|| obj.get("max_completion_tokens"))
        .or_else(|| {
            gc.and_then(|g| {
                g.get("maxOutputTokens")
                    .or_else(|| g.get("max_output_tokens"))
            })
        })
        .cloned()
        .unwrap_or(Value::Null);
    let messages_count = match messages {
        Some(arr) => arr.len(),
        None => match obj.get("input") {
            Some(Value::Array(arr)) => arr.len(),
            Some(v) if !v.is_null() => 1,
            _ => 0,
        },
    };
    let tools_count = obj
        .get("tools")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let mut top_level_keys: Vec<&str> = obj.keys().map(String::as_str).collect();
    top_level_keys.sort_unstable();

    json!({
        "model": obj.get("model").cloned().unwrap_or(Value::Null),
        "stream": obj.get("stream").and_then(Value::as_bool).unwrap_or(false),
        "max_tokens": max_tokens,
        "messages_count": messages_count,
        "roles": roles,
        "tools_count": tools_count,
        "has_thinking": has_thinking,
        "system_len": system_len,
        "top_level_keys": top_level_keys,
    })
}

/// Redact images & secrets and clamp serialized JSON body to `max_chars`
/// (`clampBody` parity in `request-log.mjs:606-621`).
pub fn clamp_debug_body(value: &Value, max_chars: usize) -> (Value, bool) {
    let cleaned = redact_secret_values(&redact_image_payloads(value), 0);
    let raw = match serde_json::to_string(&cleaned) {
        Ok(s) => s,
        Err(_) => r#"{"error":"redact_failed"}"#.to_owned(),
    };
    let char_len = raw.chars().count();
    if char_len <= max_chars {
        let val = serde_json::from_str::<Value>(&raw)
            .unwrap_or_else(|_| json!({ "_raw": truncate_chars(&raw, max_chars) }));
        (val, false)
    } else {
        (
            json!({
                "_truncated": true,
                "_chars": char_len,
                "preview": truncate_chars(&raw, max_chars),
            }),
            true,
        )
    }
}

/// Bounded client-facing response tap (allocated ONLY when `ResolvedRequestLog::is_debug()`).
#[derive(Clone, Debug)]
pub struct DebugResponseCapture {
    pub status: u16,
    pub headers: Map<String, Value>,
    buf: Vec<u8>,
    pub bytes: usize,
    pub truncated: bool,
    max_bytes: usize,
}

impl DebugResponseCapture {
    pub fn new(status: u16, headers: &HeaderMap, max_bytes: usize) -> Self {
        Self {
            status,
            headers: redact_header_map(headers),
            buf: Vec::new(),
            bytes: 0,
            truncated: false,
            max_bytes,
        }
    }

    pub fn from_bytes(status: u16, headers: &HeaderMap, body: &[u8], max_bytes: usize) -> Self {
        let mut cap = Self::new(status, headers, max_bytes);
        cap.push_bytes(body);
        cap
    }

    pub fn from_captured_sse(
        status: u16,
        headers: &HeaderMap,
        captured: CapturedSseResponse,
    ) -> Self {
        let bytes_len = captured.body.len();
        Self {
            status,
            headers: redact_header_map(headers),
            buf: captured.body.into_bytes(),
            bytes: captured.bytes,
            truncated: captured.truncated,
            max_bytes: bytes_len,
        }
    }

    pub fn push_bytes(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        self.bytes = self.bytes.saturating_add(chunk.len());
        if self.truncated {
            return;
        }
        let room = self.max_bytes.saturating_sub(self.buf.len());
        if chunk.len() <= room {
            self.buf.extend_from_slice(chunk);
        } else {
            if room > 0 {
                self.buf.extend_from_slice(&chunk[..room]);
            }
            self.truncated = true;
        }
    }

    pub fn into_json(self) -> Value {
        let mut valid_len = self.buf.len();
        while valid_len > 0 && std::str::from_utf8(&self.buf[..valid_len]).is_err() {
            if self.buf.len().saturating_sub(valid_len) >= 4 {
                break;
            }
            valid_len -= 1;
        }
        let raw_text =
            if valid_len == self.buf.len() || std::str::from_utf8(&self.buf[..valid_len]).is_ok() {
                String::from_utf8_lossy(&self.buf[..valid_len]).into_owned()
            } else {
                String::from_utf8_lossy(&self.buf).into_owned()
            };
        let body = if !self.truncated {
            match serde_json::from_str::<Value>(&raw_text) {
                Ok(parsed) => redact_secret_values(&parsed, 0),
                Err(_) => Value::String(redact_secrets_str(&raw_text)),
            }
        } else {
            Value::String(redact_secrets_str(&raw_text))
        };
        json!({
            "status": self.status,
            "headers": if self.headers.is_empty() { Value::Null } else { Value::Object(self.headers) },
            "body": body,
            "bytes": self.bytes,
            "truncated": self.truncated,
        })
    }
}

/// Optional outbound request snapshot captured ONLY when `ResolvedRequestLog::capture_outbound` is true.
#[derive(Clone, Debug, Default)]
pub struct DebugOutboundCapture {
    pub body: Option<Value>,
    pub body_source: Option<&'static str>,
    pub headers: Option<BTreeMap<String, String>>,
    pub cli_final_headers: Option<Value>,
}

/// Input bundle for constructing a `RequestDebugRow` aligned with `request-log.mjs:_buildDebugRecord`.
pub struct DebugRecordInput<'a> {
    pub log_cfg: ResolvedRequestLog,
    pub inbound_headers: &'a HeaderMap,
    pub inbound_body: Option<&'a Value>,
    pub outbound: Option<DebugOutboundCapture>,
    pub response: Option<DebugResponseCapture>,
    pub hop_meta: Option<Value>,
}

/// Build a redacted, size-bounded `RequestDebugRow` ready for `LogSink::enqueue_debug`.
pub fn build_request_debug_row(
    usage_row: &UsageLogRow,
    input: DebugRecordInput<'_>,
) -> RequestDebugRow {
    let mut record = match serde_json::to_value(usage_row) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    };
    record.insert("ts".to_owned(), Value::String(usage_row.created_at.clone()));

    let redacted_in_headers = redact_header_map(input.inbound_headers);
    record.insert("headers".to_owned(), Value::Object(redacted_in_headers));

    if let Some(in_body) = input.inbound_body {
        record.insert("inbound_summary".to_owned(), summarize_body(in_body));
        record.insert(
            "request_body_snapshot".to_owned(),
            sanitize_request_body_snapshot(in_body),
        );
        let (clamped_in, _) = clamp_debug_body(in_body, input.log_cfg.max_debug_body_chars);
        record.insert("inbound_body".to_owned(), clamped_in);
    } else {
        record.insert("inbound_summary".to_owned(), Value::Null);
        record.insert("request_body_snapshot".to_owned(), Value::Null);
        record.insert("inbound_body".to_owned(), Value::Null);
    }

    let hop_meta = input.hop_meta.unwrap_or_else(|| {
        let mut hm = Map::new();
        if let Some(ref via) = usage_row.via {
            hm.insert("via".to_owned(), Value::String(via.clone()));
        }
        if let Some(ref vm_id) = usage_row.vm_id {
            hm.insert("vm_id".to_owned(), Value::String(vm_id.clone()));
        }
        if let Some(ref acct) = usage_row.account_id {
            hm.insert("account_id".to_owned(), Value::String(acct.clone()));
        }
        if let Some(ref up_model) = usage_row.upstream_model {
            hm.insert("upstream_model".to_owned(), Value::String(up_model.clone()));
        }
        if let Some(attempts) = usage_row.attempt_count {
            hm.insert("attempt_count".to_owned(), json!(attempts));
        }
        if hm.is_empty() {
            Value::Null
        } else {
            Value::Object(hm)
        }
    });
    record.insert("hop_meta".to_owned(), hop_meta);
    record.insert(
        "via".to_owned(),
        usage_row
            .via
            .as_ref()
            .map(|v| Value::String(v.clone()))
            .unwrap_or(Value::Null),
    );

    if input.log_cfg.capture_outbound {
        if let Some(outbound) = input.outbound {
            let env_headers = outbound
                .headers
                .as_ref()
                .map(redact_headers_btree)
                .filter(|m| !m.is_empty());
            let cli_final = outbound
                .cli_final_headers
                .as_ref()
                .and_then(redact_headers_json);
            if let Some(final_hdrs) = cli_final {
                record.insert("outbound_headers".to_owned(), Value::Object(final_hdrs));
                record.insert(
                    "outbound_headers_source".to_owned(),
                    Value::String("cli_final".to_owned()),
                );
                record.insert(
                    "worker_envelope_headers".to_owned(),
                    env_headers.map(Value::Object).unwrap_or(Value::Null),
                );
            } else if let Some(gw_hdrs) = env_headers {
                record.insert("outbound_headers".to_owned(), Value::Object(gw_hdrs));
                record.insert(
                    "outbound_headers_source".to_owned(),
                    Value::String("gateway".to_owned()),
                );
                record.insert("worker_envelope_headers".to_owned(), Value::Null);
            } else {
                record.insert("outbound_headers".to_owned(), Value::Null);
                record.insert("outbound_headers_source".to_owned(), Value::Null);
                record.insert("worker_envelope_headers".to_owned(), Value::Null);
            }

            if let Some(out_body) = outbound.body {
                let (clamped_out, truncated) =
                    clamp_debug_body(&out_body, input.log_cfg.max_debug_body_chars);
                record.insert("outbound_body".to_owned(), clamped_out);
                record.insert(
                    "outbound_body_source".to_owned(),
                    Value::String(outbound.body_source.unwrap_or("gateway").to_owned()),
                );
                record.insert("outbound_body_truncated".to_owned(), Value::Bool(truncated));
            } else {
                record.insert("outbound_body".to_owned(), Value::Null);
                record.insert("outbound_body_source".to_owned(), Value::Null);
                record.insert("outbound_body_truncated".to_owned(), Value::Bool(false));
            }
        } else {
            record.insert("outbound_headers".to_owned(), Value::Null);
            record.insert("outbound_headers_source".to_owned(), Value::Null);
            record.insert("worker_envelope_headers".to_owned(), Value::Null);
            record.insert("outbound_body".to_owned(), Value::Null);
            record.insert("outbound_body_source".to_owned(), Value::Null);
            record.insert("outbound_body_truncated".to_owned(), Value::Bool(false));
        }
    } else {
        record.insert("outbound_headers".to_owned(), Value::Null);
        record.insert("outbound_headers_source".to_owned(), Value::Null);
        record.insert("worker_envelope_headers".to_owned(), Value::Null);
        record.insert("outbound_body".to_owned(), Value::Null);
        record.insert("outbound_body_source".to_owned(), Value::Null);
        record.insert("outbound_body_truncated".to_owned(), Value::Bool(false));
    }

    record.insert(
        "response".to_owned(),
        input
            .response
            .map(DebugResponseCapture::into_json)
            .unwrap_or(Value::Null),
    );

    let json_str =
        serde_json::to_string(&Value::Object(record)).unwrap_or_else(|_| "{}".to_owned());
    RequestDebugRow::with_truncated_json(
        usage_row.request_id.clone(),
        usage_row.created_at.clone(),
        &json_str,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    fn routing_with_mode(mode: Option<&str>, version: u64) -> RoutingSnapshot {
        let raw = match mode {
            Some(m) => json!({ "logging": { "mode": m } }),
            None => json!({}),
        };
        RoutingSnapshot {
            version,
            loaded_at_ms: 0,
            raw,
        }
    }

    #[test]
    fn resolve_log_mode_precedence_and_outbound_security_boundary() {
        let empty_hdrs = HeaderMap::new();

        // 1. Default normal when nothing configured.
        let r = resolve_request_log_with_env(&routing_with_mode(None, 0), &empty_hdrs, None, None);
        assert_eq!(r.mode, RequestLogMode::Normal);
        assert!(!r.capture_outbound);

        // 2. Operator routing.logging.mode = "debug" enables debug + capture_outbound.
        let r = resolve_request_log_with_env(
            &routing_with_mode(Some("debug"), 1),
            &empty_hdrs,
            None,
            None,
        );
        assert_eq!(r.mode, RequestLogMode::Debug);
        assert!(r.capture_outbound);

        // 3. Caller headers cannot elevate normal mode into durable body logging.
        let mut caller_dbg = HeaderMap::new();
        caller_dbg.insert("x-kin-debug", HeaderValue::from_static("1"));
        let r = resolve_request_log_with_env(
            &routing_with_mode(Some("normal"), 1),
            &caller_dbg,
            None,
            None,
        );
        assert_eq!(r.mode, RequestLogMode::Normal);
        assert!(!r.capture_outbound);

        // 4. Caller x-kin-log cannot override an operator-disabled logger.
        let mut caller_hdr = HeaderMap::new();
        caller_hdr.insert("x-kin-log", HeaderValue::from_static("debug"));
        let r = resolve_request_log_with_env(
            &routing_with_mode(Some("off"), 1),
            &caller_hdr,
            None,
            None,
        );
        assert_eq!(r.mode, RequestLogMode::Off);
        assert!(!r.capture_outbound);

        // 5. Boot env KIN_REQUEST_LOG_MODE wins at version <= 1, Panel hot-update (version > 1) wins after.
        let r_boot = resolve_request_log_with_env(
            &routing_with_mode(Some("normal"), 1),
            &empty_hdrs,
            Some("off"),
            None,
        );
        assert_eq!(r_boot.mode, RequestLogMode::Off);
        let r_hot = resolve_request_log_with_env(
            &routing_with_mode(Some("debug"), 2),
            &empty_hdrs,
            Some("off"),
            None,
        );
        assert_eq!(r_hot.mode, RequestLogMode::Debug);
        assert!(r_hot.capture_outbound);
    }

    #[test]
    fn redact_secrets_and_headers_masks_all_credential_shapes() {
        let s = "Bearer eyJabc.def-1 sk-ant-api03-secret1234567890 sk-kin-abcdef1234567890 https://alice:hunter2@x.test/path?key=AIzaSecret&ok=1 refresh_token=oauth-secret -----BEGIN PRIVATE KEY-----\nPEMSECRET\n-----END PRIVATE KEY----- AKIAABCDEFGHIJKLMNOP";
        let masked = redact_secrets_str(s);
        assert!(!masked.contains("eyJabc"));
        assert!(!masked.contains("secret1234567890"));
        assert!(!masked.contains("abcdef1234567890"));
        assert!(!masked.contains("AIzaSecret"));
        assert!(!masked.contains("alice"));
        assert!(!masked.contains("hunter2"));
        assert!(!masked.contains("oauth-secret"));
        assert!(!masked.contains("PEMSECRET"));
        assert!(!masked.contains("AKIAABCDEFGHIJKLMNOP"));
        assert!(masked.contains("Bearer ***REDACTED***"));
        assert!(masked.contains("?key=***REDACTED***&ok=1"));

        let mut hdrs = HeaderMap::new();
        hdrs.insert(
            "authorization",
            HeaderValue::from_static("Bearer top-secret"),
        );
        hdrs.insert(
            "x-api-key",
            HeaderValue::from_static("sk-kin-0123456789abcdef"),
        );
        hdrs.insert("x-goog-api-key", HeaderValue::from_static("AIzaSySecret"));
        hdrs.insert("cookie", HeaderValue::from_static("kin_panel_token=abc"));
        hdrs.insert(
            "x-corp-token",
            HeaderValue::from_static("organization-specific-token"),
        );
        hdrs.insert("user-agent", HeaderValue::from_static("claude-cli/2.1"));
        let red = redact_header_map(&hdrs);
        assert_eq!(red["authorization"], "***REDACTED***");
        assert_eq!(red["x-api-key"], "***REDACTED***");
        assert_eq!(red["x-goog-api-key"], "***REDACTED***");
        assert_eq!(red["cookie"], "***REDACTED***");
        assert_eq!(red["x-corp-token"], "***REDACTED***");
        assert_eq!(red["user-agent"], "claude-cli/2.1");
    }

    #[test]
    fn build_debug_row_enforces_capture_outbound_and_redacts_images_and_secrets() {
        let usage = UsageLogRow {
            id: "log_1".to_owned(),
            request_id: "req_dbg_1".to_owned(),
            created_at: "2026-12-08T15:00:00.000Z".to_owned(),
            log_mode: Some("debug".to_owned()),
            method: Some("POST".to_owned()),
            path: Some("/v1/messages".to_owned()),
            protocol: Some("anthropic.messages".to_owned()),
            model: Some("claude-sonnet-4-6".to_owned()),
            status: Some(200),
            via: Some("crag-uds".to_owned()),
            ..UsageLogRow::default()
        };
        let mut in_hdrs = HeaderMap::new();
        in_hdrs.insert(
            "x-api-key",
            HeaderValue::from_static("sk-kin-deadbeef12345678"),
        );
        in_hdrs.insert("user-agent", HeaderValue::from_static("test-agent"));
        let big_b64 = "A".repeat(64);
        let inbound_body = json!({
            "model": "claude-sonnet-4-6",
            "stream": false,
            "max_tokens": 128,
            "metadata": {
                "label": "preserved",
                "password": "generic-password",
                "refreshToken": "oauth-refresh-value",
                "custom_token": "organization-specific-token"
            },
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "text", "text": "Bearer my-secret-token" },
                    { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": big_b64 } }
                ]
            }]
        });
        let outbound_body = json!({ "model": "claude-sonnet-4-6", "system": "secret persona" });
        let mut out_hdrs = BTreeMap::new();
        out_hdrs.insert("authorization".to_owned(), "Bearer oauth-tok".to_owned());
        out_hdrs.insert("anthropic-version".to_owned(), "2023-06-01".to_owned());

        let mut resp_hdrs = HeaderMap::new();
        resp_hdrs.insert("content-type", HeaderValue::from_static("application/json"));
        let resp_cap = DebugResponseCapture::from_bytes(
            200,
            &resp_hdrs,
            br#"{"id":"msg_1","content":[{"type":"text","text":"hello"}],"refresh_token":"response-secret"}"#,
            200_000,
        );

        // Operator debug mode: outbound captured + redacted.
        let op_cfg = ResolvedRequestLog {
            mode: RequestLogMode::Debug,
            capture_outbound: true,
            max_debug_body_chars: 200_000,
        };
        let row = build_request_debug_row(
            &usage,
            DebugRecordInput {
                log_cfg: op_cfg,
                inbound_headers: &in_hdrs,
                inbound_body: Some(&inbound_body),
                outbound: Some(DebugOutboundCapture {
                    body: Some(outbound_body.clone()),
                    body_source: Some("gateway"),
                    headers: Some(out_hdrs.clone()),
                    cli_final_headers: None,
                }),
                response: Some(resp_cap.clone()),
                hop_meta: None,
            },
        );
        let parsed: Value = serde_json::from_str(&row.record_json).unwrap();
        assert_eq!(parsed["request_id"], "req_dbg_1");
        assert_eq!(parsed["log_mode"], "debug");
        assert_eq!(parsed["headers"]["x-api-key"], "***REDACTED***");
        assert_eq!(parsed["headers"]["user-agent"], "test-agent");
        assert_eq!(parsed["inbound_body"]["max_tokens"], 128);
        assert_eq!(parsed["inbound_body"]["metadata"]["label"], "preserved");
        assert_eq!(
            parsed["inbound_body"]["metadata"]["password"],
            "***REDACTED***"
        );
        assert_eq!(
            parsed["inbound_body"]["metadata"]["refreshToken"],
            "***REDACTED***"
        );
        assert_eq!(
            parsed["inbound_body"]["metadata"]["custom_token"],
            "***REDACTED***"
        );
        assert_eq!(
            parsed["inbound_body"]["messages"][0]["content"][0]["text"],
            "Bearer ***REDACTED***"
        );
        assert_eq!(
            parsed["inbound_body"]["messages"][0]["content"][1]["source"]["bytes"],
            64
        );
        assert_eq!(parsed["outbound_body"]["system"], "secret persona");
        assert_eq!(parsed["outbound_body_source"], "gateway");
        assert_eq!(
            parsed["outbound_headers"]["authorization"],
            "***REDACTED***"
        );
        assert_eq!(
            parsed["outbound_headers"]["anthropic-version"],
            "2023-06-01"
        );
        assert_eq!(parsed["response"]["status"], 200);
        assert_eq!(parsed["response"]["body"]["id"], "msg_1");
        assert_eq!(
            parsed["response"]["body"]["refresh_token"],
            "***REDACTED***"
        );

        // An explicit non-outbound debug policy still suppresses gateway rewrite data.
        let caller_cfg = ResolvedRequestLog {
            mode: RequestLogMode::Debug,
            capture_outbound: false,
            max_debug_body_chars: 200_000,
        };
        let caller_row = build_request_debug_row(
            &usage,
            DebugRecordInput {
                log_cfg: caller_cfg,
                inbound_headers: &in_hdrs,
                inbound_body: Some(&inbound_body),
                outbound: Some(DebugOutboundCapture {
                    body: Some(outbound_body),
                    body_source: Some("gateway"),
                    headers: Some(out_hdrs),
                    cli_final_headers: None,
                }),
                response: Some(resp_cap),
                hop_meta: None,
            },
        );
        let caller_parsed: Value = serde_json::from_str(&caller_row.record_json).unwrap();
        assert!(caller_parsed["inbound_body"].is_object());
        assert!(caller_parsed["response"].is_object());
        assert!(caller_parsed["outbound_body"].is_null());
        assert!(caller_parsed["outbound_headers"].is_null());
    }
}
