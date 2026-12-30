//! SSOT request log mode resolution, redaction, response capture, and
//! `request_log_debug` record assembly aligned with Node's
//! `src/lib/admin/request-log.mjs` and `src/lib/core/security.mjs`.

use crate::codex_degraded::{has_probe_session, redact_probe_audio};
use gateway_proto::CapturedSseResponse;
use gateway_store::{RequestDebugRow, RoutingSnapshot, UsageLogRow};
use http::HeaderMap;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

pub use gateway_store::DEFAULT_MAX_DEBUG_BODY_CHARS;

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

/// Effective per-request logging policy derived from operator config + request headers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResolvedRequestLog {
    /// Effective logging mode for this request (`off` | `normal` | `debug`).
    pub mode: RequestLogMode,
    /// Whether outbound request headers/body may be stored in `request_log_debug`.
    ///
    /// Security invariant (matching `request-log.mjs:1029-1032`):
    /// outbound bodies carry gateway rewrites (persona / overlay), so ONLY the
    /// operator's configured `debug` mode may enable them — NEVER caller
    /// `x-kin-debug: 1` or `x-kin-log: debug` headers alone.
    pub capture_outbound: bool,
    /// Unicode scalar cap for each inbound/outbound/response body preview.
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
    headers: &HeaderMap,
    env_mode: Option<&str>,
    env_max_debug_chars: Option<&str>,
) -> ResolvedRequestLog {
    let configured = resolve_configured_log_mode(routing, env_mode);
    let header_override = headers
        .get("x-kin-log")
        .and_then(|v| v.to_str().ok())
        .and_then(RequestLogMode::parse)
        .or_else(|| {
            headers
                .get("x-kin-debug")
                .and_then(|v| v.to_str().ok())
                .filter(|v| v.trim() == "1")
                .map(|_| RequestLogMode::Debug)
        });
    let mode = header_override.unwrap_or(configured);
    let max_debug_body_chars = gateway_store::resolve_debug_body_chars_with_env(
        routing.raw.get("logging"),
        env_max_debug_chars,
    );
    ResolvedRequestLog {
        mode,
        capture_outbound: configured == RequestLogMode::Debug && mode == RequestLogMode::Debug,
        max_debug_body_chars,
    }
}

/// Resolve per-request logging policy from the live `RoutingSnapshot`, request headers,
/// and `KIN_REQUEST_LOG_MODE` / `KIN_REQUEST_LOG_DEBUG_CHARS` environment variables.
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

fn starts_with_ascii_ci(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.len() >= needle.len() && haystack[..needle.len()].eq_ignore_ascii_case(needle)
}

fn is_bearer_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')
}

fn is_query_key_val_byte(b: u8) -> bool {
    !matches!(
        b,
        b'&' | b'"' | b'\'' | b'\\' | b' ' | b'\t' | b'\r' | b'\n'
    )
}

/// Mask credential-shaped substrings matching `src/lib/core/security.mjs:19-26` (`redactSecrets`):
/// - `sk-ant-[a-zA-Z0-9-]{8,}` -> `<first 14 chars>***REDACTED***`
/// - `sk-(?:kin|vm)-[a-fA-F0-9]{8,}` -> `<first 10 chars>***REDACTED***`
/// - `Bearer\s+[A-Za-z0-9._-]+` -> `Bearer ***REDACTED***`
/// - `([?&]key=)[^&"'\s\\]+` -> `$1***REDACTED***`
pub fn redact_secrets_str(input: &str) -> String {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        let rest = &bytes[i..];

        // 1. sk-ant-[a-zA-Z0-9-]{8,}
        if starts_with_ascii_ci(rest, b"sk-ant-") {
            let mut end = 7;
            while end < rest.len() && (rest[end].is_ascii_alphanumeric() || rest[end] == b'-') {
                end += 1;
            }
            if end - 7 >= 8 {
                let keep = end.min(14);
                out.push_str(&input[i..i + keep]);
                out.push_str("***REDACTED***");
                i += end;
                continue;
            }
        }

        // 2. sk-(?:kin|vm)-[a-fA-F0-9]{8,}
        if starts_with_ascii_ci(rest, b"sk-kin-") || starts_with_ascii_ci(rest, b"sk-vm-") {
            let prefix_len = if starts_with_ascii_ci(rest, b"sk-kin-") {
                7
            } else {
                6
            };
            let mut end = prefix_len;
            while end < rest.len() && rest[end].is_ascii_hexdigit() {
                end += 1;
            }
            if end - prefix_len >= 8 {
                let keep = end.min(10);
                out.push_str(&input[i..i + keep]);
                out.push_str("***REDACTED***");
                i += end;
                continue;
            }
        }

        // 3. Bearer\s+[A-Za-z0-9._-]+
        if starts_with_ascii_ci(rest, b"bearer") {
            let mut ws = 6;
            while ws < rest.len() && rest[ws].is_ascii_whitespace() {
                ws += 1;
            }
            if ws > 6 {
                let mut end = ws;
                while end < rest.len() && is_bearer_token_byte(rest[end]) {
                    end += 1;
                }
                if end > ws {
                    out.push_str("Bearer ***REDACTED***");
                    i += end;
                    continue;
                }
            }
        }

        // 4. ([?&]key=)[^&"'\s\\]+
        if (rest[0] == b'?' || rest[0] == b'&') && starts_with_ascii_ci(&rest[1..], b"key=") {
            let mut end = 5;
            while end < rest.len() && is_query_key_val_byte(rest[end]) {
                end += 1;
            }
            if end > 5 {
                out.push_str(&input[i..i + 5]);
                out.push_str("***REDACTED***");
                i += end;
                continue;
            }
        }

        // Advance safely by one UTF-8 scalar.
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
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
    if is_sensitive_header(lower_key) {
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
        if is_sensitive_header(&key) {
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
    let lower = key.to_ascii_lowercase();
    lower.contains("authorization")
        || lower.contains("token")
        || lower.contains("password")
        || lower.contains("secret")
        || lower.contains("cookie")
        || lower.contains("api_key")
        || lower.contains("api-key")
        || lower.contains("apikey")
}

/// Produce a compact sanitized snapshot of an inbound request body
/// (`sanitizeRequestBodySnapshot` parity in `request-log.mjs:540-604`).
pub fn sanitize_request_body_snapshot(value: &Value) -> Value {
    let redacted_pdf = redact_pdf_payloads(value);
    let snap = sanitize_snapshot_inner(&redacted_pdf, 0);
    if let Ok(raw) = serde_json::to_string(&snap) {
        let masked = redact_secrets_str(&raw);
        let char_len = masked.chars().count();
        if char_len > SNAP_MAX_TOTAL {
            return json!({
                "_truncated": true,
                "_chars": char_len,
                "preview": truncate_chars(&masked, SNAP_MAX_TOTAL),
            });
        }
        if let Ok(parsed) = serde_json::from_str::<Value>(&masked) {
            return parsed;
        }
    }
    snap
}

/// Remove inline PDF bytes before a body enters debug logs or evidence captures.
pub fn redact_pdf_payloads(value: &Value) -> Value {
    fn is_pdf_mime(value: &Value) -> bool {
        value
            .as_str()
            .and_then(|mime| mime.split(';').next())
            .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/pdf"))
    }

    fn is_pdf_data_url(value: &Value) -> bool {
        let Some(raw) = value.as_str() else {
            return false;
        };
        let Some((scheme, rest)) = raw.split_once(':') else {
            return false;
        };
        if !scheme.eq_ignore_ascii_case("data") {
            return false;
        }
        let Some((metadata, _)) = rest.split_once(',') else {
            return false;
        };
        let mut parts = metadata.split(';');
        parts.next().is_some_and(|mime| {
            mime.trim().eq_ignore_ascii_case("application/pdf")
                && parts.any(|part| part.trim().eq_ignore_ascii_case("base64"))
        })
    }

    fn recurse(value: &Value, inherited_pdf: bool, depth: usize) -> Value {
        if depth >= REDACT_MAX_DEPTH {
            return Value::String("[REDACTED MAX DEPTH]".to_owned());
        }
        match value {
            Value::Array(items) => Value::Array(
                items
                    .iter()
                    .map(|item| recurse(item, inherited_pdf, depth + 1))
                    .collect(),
            ),
            Value::Object(map) => {
                let own_pdf = inherited_pdf
                    || map.get("mimeType").is_some_and(is_pdf_mime)
                    || map.get("mime_type").is_some_and(is_pdf_mime)
                    || map.get("media_type").is_some_and(is_pdf_mime)
                    || map.get("type").and_then(Value::as_str) == Some("resource");
                let mut out = Map::with_capacity(map.len());
                for (key, child) in map {
                    let redact = (own_pdf && matches!(key.as_str(), "data" | "blob"))
                        || key == "file_data"
                        || (key == "file_url" && is_pdf_data_url(child));
                    if redact && child.is_string() {
                        out.insert(
                            key.clone(),
                            Value::String("[REDACTED PDF BASE64]".to_owned()),
                        );
                    } else {
                        out.insert(key.clone(), recurse(child, own_pdf, depth + 1));
                    }
                }
                Value::Object(out)
            }
            other => other.clone(),
        }
    }

    recurse(value, false, 0)
}

fn sanitize_snapshot_inner(value: &Value, depth: usize) -> Value {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
        Value::String(s) => {
            let char_len = s.chars().count();
            if char_len > SNAP_MAX_STRING {
                Value::String(format!(
                    "{}…[{char_len}]",
                    truncate_chars(s, SNAP_MAX_STRING)
                ))
            } else {
                Value::String(s.clone())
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
                    out.insert(k.clone(), Value::String("[REDACTED]".to_owned()));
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
    let cleaned = redact_image_payloads(&redact_pdf_payloads(value));
    let raw = match serde_json::to_string(&cleaned) {
        Ok(s) => redact_secrets_str(&s),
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
    max_chars: usize,
}

impl DebugResponseCapture {
    /// Chunks can split a scalar. Bound the raw tap by worst-case UTF-8 width, then
    /// enforce the exact character limit on the redacted preview at finalization.
    pub fn byte_budget(max_chars: usize) -> usize {
        max_chars.saturating_mul(4)
    }

    pub fn new(status: u16, headers: &HeaderMap, max_chars: usize) -> Self {
        Self {
            status,
            headers: redact_header_map(headers),
            buf: Vec::new(),
            bytes: 0,
            truncated: false,
            max_chars,
        }
    }

    pub fn from_bytes(status: u16, headers: &HeaderMap, body: &[u8], max_chars: usize) -> Self {
        let mut cap = Self::new(status, headers, max_chars);
        cap.push_bytes(body);
        cap
    }

    pub fn from_captured_sse(
        status: u16,
        headers: &HeaderMap,
        captured: CapturedSseResponse,
        max_chars: usize,
    ) -> Self {
        Self {
            status,
            headers: redact_header_map(headers),
            buf: captured.body.into_bytes(),
            bytes: captured.bytes,
            truncated: captured.truncated,
            max_chars,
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
        let room = Self::byte_budget(self.max_chars).saturating_sub(self.buf.len());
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
        let raw_text = match std::str::from_utf8(&self.buf) {
            Ok(text) => std::borrow::Cow::Borrowed(text),
            Err(err) if err.error_len().is_none() => {
                String::from_utf8_lossy(&self.buf[..err.valid_up_to()])
            }
            Err(_) => String::from_utf8_lossy(&self.buf),
        };
        let mut redacted = redact_secrets_str(&raw_text);
        let preview_len = truncate_chars(&redacted, self.max_chars).len();
        let truncated = self.truncated || preview_len < redacted.len();
        redacted.truncate(preview_len);
        let body = if !truncated {
            serde_json::from_str::<Value>(&redacted).unwrap_or(Value::String(redacted))
        } else {
            Value::String(redacted)
        };
        json!({
            "status": self.status,
            "headers": if self.headers.is_empty() { Value::Null } else { Value::Object(self.headers) },
            "body": body,
            "bytes": self.bytes,
            "truncated": truncated,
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

    let is_probe = has_probe_session(input.inbound_headers, None);
    let without_audio = |body: &Value| is_probe.then(|| redact_probe_audio(body));
    let probe_inbound = input.inbound_body.and_then(&without_audio);

    if let Some(in_body) = probe_inbound.as_ref().or(input.inbound_body) {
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
                let out_body = without_audio(&out_body).unwrap_or(out_body);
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
    fn audio_probe_clips_never_reach_the_request_log() {
        let body = json!({"input": [{"content": [
            {"type": "input_audio", "audio_url": "data:audio/wav;base64,UklGRsecretclip"}
        ]}]});
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-session-id",
            HeaderValue::from_static("audio-probe-vm-1-x"),
        );
        let log_cfg = resolve_request_log_with_env(
            &routing_with_mode(Some("debug"), 1),
            &headers,
            None,
            None,
        );
        let row = build_request_debug_row(
            &UsageLogRow::default(),
            DebugRecordInput {
                log_cfg,
                inbound_headers: &headers,
                inbound_body: Some(&body),
                outbound: Some(DebugOutboundCapture {
                    body: Some(body.clone()),
                    ..Default::default()
                }),
                response: None,
                hop_meta: None,
            },
        );
        assert!(row.record_json.contains("[audio "));
        assert!(!row.record_json.contains("UklGR"), "{}", row.record_json);
    }

    #[test]
    fn inline_pdf_base64_never_reaches_debug_request_or_outbound_logs() {
        let headers = HeaderMap::new();
        let body = json!({
            "contents": [{"role": "user", "parts": [{
                "inlineData": {"mimeType": "application/pdf", "data": "JVBERi0xLjQKPDF_SECRET%%EOF"}
            }]}]
        });
        let log_cfg = resolve_request_log_with_env(
            &routing_with_mode(Some("debug"), 1),
            &headers,
            None,
            None,
        );
        let row = build_request_debug_row(
            &UsageLogRow::default(),
            DebugRecordInput {
                log_cfg,
                inbound_headers: &headers,
                inbound_body: Some(&body),
                outbound: Some(DebugOutboundCapture {
                    body: Some(body.clone()),
                    ..Default::default()
                }),
                response: None,
                hop_meta: None,
            },
        );
        assert!(
            !row.record_json.contains("PDF_SECRET"),
            "{}",
            row.record_json
        );
        assert!(
            row.record_json.contains("REDACTED PDF BASE64"),
            "{}",
            row.record_json
        );
    }

    #[test]
    fn pdf_data_file_urls_are_redacted_and_deep_payloads_are_bounded() {
        let mut nested = json!("data:application/pdf;base64,SECRET");
        for _ in 0..REDACT_MAX_DEPTH + 2 {
            nested = json!({"next": nested});
        }
        let redacted = redact_pdf_payloads(&json!({
            "file_url": "data:application/pdf;base64,PDF_FILE_SECRET",
            "nested": nested,
            "ordinary": "https://example.test/document.pdf"
        }));
        let output = redacted.to_string();
        assert!(!output.contains("PDF_FILE_SECRET"), "{output}");
        assert!(output.contains("REDACTED PDF BASE64"), "{output}");
        assert!(output.contains("REDACTED MAX DEPTH"), "{output}");
        assert!(
            output.contains("https://example.test/document.pdf"),
            "{output}"
        );
    }

    #[test]
    fn debug_body_chars_follow_live_routing_for_all_three_bodies() {
        let headers = HeaderMap::new();
        let mut routing = routing_with_mode(Some("debug"), 1);
        let resolve =
            |r: &RoutingSnapshot, env| resolve_request_log_with_env(r, &headers, None, env);
        assert_eq!(resolve(&routing, None).max_debug_body_chars, 200_000);
        assert_eq!(
            resolve(&routing, Some("100000")).max_debug_body_chars,
            100_000
        );
        assert_eq!(
            resolve(&routing, Some("9999999")).max_debug_body_chars,
            500_000
        );
        routing.raw["logging"]["debug_body_chars"] = json!(50_000.0);
        assert_eq!(
            resolve(&routing, Some("100000")).max_debug_body_chars,
            50_000
        );
        routing.version += 1;
        routing.raw["logging"]["debug_body_chars"] = json!(1000);
        let log_cfg = resolve(&routing, Some("100000"));
        let prefix = format!("{}🦀", "中".repeat(999));
        let text = format!("{prefix}more");
        let body = json!({"text":text});
        let mut response = DebugResponseCapture::new(200, &headers, log_cfg.max_debug_body_chars);
        let (first, rest) = text.as_bytes().split_at(prefix.len() - 1);
        response.push_bytes(first);
        response.push_bytes(rest);
        let row = build_request_debug_row(
            &UsageLogRow::default(),
            DebugRecordInput {
                log_cfg,
                inbound_headers: &headers,
                inbound_body: Some(&body),
                outbound: Some(DebugOutboundCapture {
                    body: Some(body.clone()),
                    ..Default::default()
                }),
                response: Some(response),
                hop_meta: None,
            },
        );
        let saved: Value = serde_json::from_str(&row.record_json).unwrap();
        let inbound = &saved["inbound_body"];
        assert_eq!(inbound, &saved["outbound_body"]);
        assert_eq!(inbound["_truncated"], true);
        assert_eq!(inbound["_chars"], body.to_string().chars().count());
        assert_eq!(inbound["preview"].as_str().unwrap().chars().count(), 1000);
        assert_eq!(saved["response"]["body"], prefix);
        assert_eq!(saved["response"]["bytes"], text.len());
        assert_eq!(saved["response"]["truncated"], true);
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

        // 3. Caller x-kin-debug: 1 enables debug for inbound/response ONLY (capture_outbound = false!).
        let mut caller_dbg = HeaderMap::new();
        caller_dbg.insert("x-kin-debug", HeaderValue::from_static("1"));
        let r = resolve_request_log_with_env(
            &routing_with_mode(Some("normal"), 1),
            &caller_dbg,
            None,
            None,
        );
        assert_eq!(r.mode, RequestLogMode::Debug);
        assert!(
            !r.capture_outbound,
            "caller x-kin-debug header must NEVER enable capture_outbound"
        );

        // 4. Caller x-kin-log: debug also must NEVER enable capture_outbound.
        let mut caller_hdr = HeaderMap::new();
        caller_hdr.insert("x-kin-log", HeaderValue::from_static("debug"));
        let r = resolve_request_log_with_env(
            &routing_with_mode(Some("normal"), 1),
            &caller_hdr,
            None,
            None,
        );
        assert_eq!(r.mode, RequestLogMode::Debug);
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
        let s = "Bearer eyJabc.def-1 sk-ant-api03-secret1234567890 sk-kin-abcdef1234567890 https://x?key=AIzaSecret&ok=1";
        let masked = redact_secrets_str(s);
        assert!(!masked.contains("eyJabc"));
        assert!(!masked.contains("secret1234567890"));
        assert!(!masked.contains("abcdef1234567890"));
        assert!(!masked.contains("AIzaSecret"));
        assert!(masked.contains("Bearer ***REDACTED***"));
        assert!(masked.contains("sk-ant-api03-s***REDACTED***"));
        assert!(masked.contains("sk-kin-abc***REDACTED***"));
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
        hdrs.insert("user-agent", HeaderValue::from_static("claude-cli/2.1"));
        let red = redact_header_map(&hdrs);
        assert_eq!(red["authorization"], "***REDACTED***");
        assert_eq!(red["x-api-key"], "***REDACTED***");
        assert_eq!(red["x-goog-api-key"], "***REDACTED***");
        assert_eq!(red["cookie"], "***REDACTED***");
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
            br#"{"id":"msg_1","content":[{"type":"text","text":"hello"}]}"#,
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

        // Caller header-only debug mode (`capture_outbound == false`): outbound MUST be null!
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
