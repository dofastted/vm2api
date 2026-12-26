//! `panel` Wave 4.1 API-direct channels + console debug routes (10 remaining `todo` routes + live PG
//! upgrade of `GET /api/panel/api-endpoints`):
//! - `GET    /api/panel/api-endpoints` (upgraded from empty stub to live PG `api_endpoints`)
//! - `POST   /api/panel/api-endpoints/fetch-models`
//! - `POST   /api/panel/api-endpoints`
//! - `PATCH  /api/panel/api-endpoints/:id`
//! - `DELETE /api/panel/api-endpoints/:id`
//! - `POST   /api/panel/api-endpoints/:id/fetch-models`
//! - `POST   /api/panel/api-endpoints/:id/keys`
//! - `DELETE /api/panel/api-endpoints/:id/keys/:keyId`
//! - `PATCH  /api/panel/api-endpoints/:id/keys/:keyId`
//! - `POST   /api/panel/api/messages`
//! - `POST   /api/panel/anthropic/messages`
//!
//! 1:1 port of:
//! - `src/lib/admin/panel-routes.mjs:4178-4465`
//! - `src/lib/admin/api-endpoints.mjs`
//! - `src/lib/pool/api-presets.mjs`
//! - `src/lib/admin/anthropic-console.mjs`

use super::CpRoutesState;
use axum::Extension;
use axum::body::Body;
use axum::response::Response;
use axum::routing::{MethodRouter, delete, get, patch, post};
use gateway_store::{KeyEgress, ProxyDirectory, ProxyUnavailable};
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use vm2_crag::artifacts::random_hex_bytes;
use vm2_panel::app::IntegrationDelegated;
use vm2_panel::body::read_json_body_or_empty;
use vm2_panel::handlers::RequestMeta;
use vm2_panel::response::json as panel_json;
use vm2_panel::routes::spec::Method;
use vm2_panel::state::PanelState;
use vm2_schedcfg::api::{DEFAULT_MAX_CONCURRENCY, MAX_MAX_CONCURRENCY};
use vm2_store::repos::api_endpoints::{
    ApiEndpointKeyPatch, ApiEndpointKeyRecord, ApiEndpointModelRecord, ApiEndpointRecord,
};

pub const CLAUDE_OFFICIAL_URL: &str = "https://api.anthropic.com";
pub const OPENAI_OFFICIAL_URL: &str = "https://api.openai.com";
pub const GEMINI_OFFICIAL_URL: &str = "https://generativelanguage.googleapis.com";
const FETCH_MODELS_TIMEOUT: Duration = Duration::from_secs(30);
const CONSOLE_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_MESSAGE_CHARS: usize = 16_000;
const MAX_HEADER_PAIRS: usize = 24;
const MAX_KEYS: usize = 32;

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Get, "/api/panel/api-endpoints", get(list_endpoints)),
        (
            Method::Post,
            "/api/panel/api-endpoints/fetch-models",
            post(fetch_models_adhoc),
        ),
        (
            Method::Post,
            "/api/panel/api-endpoints",
            post(create_endpoint),
        ),
        (
            Method::Patch,
            "/api/panel/api-endpoints/:id",
            patch(update_endpoint),
        ),
        (
            Method::Delete,
            "/api/panel/api-endpoints/:id",
            delete(delete_endpoint),
        ),
        (
            Method::Post,
            "/api/panel/api-endpoints/:id/fetch-models",
            post(fetch_models_for_endpoint),
        ),
        (
            Method::Post,
            "/api/panel/api-endpoints/:id/keys",
            post(add_endpoint_key),
        ),
        (
            Method::Delete,
            "/api/panel/api-endpoints/:id/keys/:keyId",
            delete(delete_endpoint_key),
        ),
        (
            Method::Patch,
            "/api/panel/api-endpoints/:id/keys/:keyId",
            patch(update_endpoint_key),
        ),
        (
            Method::Post,
            "/api/panel/api/messages",
            post(console_messages),
        ),
        (
            Method::Post,
            "/api/panel/anthropic/messages",
            post(console_messages),
        ),
    ]
}

fn api_endpoint_presets() -> Value {
    json!([
        { "kind": "claude", "label": "Claude 官方", "base_url": CLAUDE_OFFICIAL_URL, "protocol": "anthropic" },
        { "kind": "openai", "label": "OpenAI 官方", "base_url": OPENAI_OFFICIAL_URL, "protocol": "openai" },
        { "kind": "gemini", "label": "Gemini 官方", "base_url": GEMINI_OFFICIAL_URL, "protocol": "gemini" },
        { "kind": "custom", "label": "自定义", "base_url": "", "protocol": "anthropic" },
    ])
}

fn nid(prefix: &str) -> String {
    format!("{prefix}{}", random_hex_bytes(6))
}

fn trim_base_url(url: &str) -> String {
    let s = url.trim().trim_end_matches('/');
    for suffix in ["/v1beta", "/V1BETA", "/v1", "/V1"] {
        if let Some(stripped) = s.strip_suffix(suffix) {
            return stripped.to_owned();
        }
    }
    s.to_owned()
}

fn is_http_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

fn normalize_kind(kind: Option<&str>, base_url: &str) -> &'static str {
    let k = kind.unwrap_or("").trim().to_ascii_lowercase();
    if k == "claude" || k == "anthropic" {
        return "claude";
    }
    if k == "openai" {
        return "openai";
    }
    if k == "gemini" || k == "google" {
        return "gemini";
    }
    let u = trim_base_url(base_url);
    if u == CLAUDE_OFFICIAL_URL {
        return "claude";
    }
    if u == OPENAI_OFFICIAL_URL {
        return "openai";
    }
    if u == GEMINI_OFFICIAL_URL {
        return "gemini";
    }
    "custom"
}

fn custom_protocol(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "anthropic" | "claude" => Some("anthropic"),
        "openai" => Some("openai"),
        "gemini" | "google" => Some("gemini"),
        _ => None,
    }
}

struct ResolvedPreset {
    kind: String,
    protocol: String,
    base_url: String,
    name: String,
}

fn resolve_preset(
    kind: Option<&str>,
    protocol: Option<&str>,
    base_url: Option<&str>,
    name: Option<&str>,
) -> ResolvedPreset {
    let base_raw = base_url.unwrap_or("");
    let k = normalize_kind(kind, base_raw);
    let (resolved_url, default_label, proto) = match k {
        "claude" => (CLAUDE_OFFICIAL_URL.to_owned(), "Claude 官方", "anthropic"),
        "openai" => (OPENAI_OFFICIAL_URL.to_owned(), "OpenAI 官方", "openai"),
        "gemini" => (GEMINI_OFFICIAL_URL.to_owned(), "Gemini 官方", "gemini"),
        // Migrated or restored rows may contain arbitrary protocol strings.
        _ => (
            trim_base_url(base_raw),
            "api",
            protocol.and_then(custom_protocol).unwrap_or("anthropic"),
        ),
    };
    let clean_name = name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_label);
    let truncated: String = clean_name.chars().take(80).collect();
    ResolvedPreset {
        kind: k.to_owned(),
        protocol: proto.to_owned(),
        base_url: resolved_url,
        name: if truncated.is_empty() {
            "api".to_owned()
        } else {
            truncated
        },
    }
}

fn resolve_request_preset(
    body: &Value,
    saved_kind: Option<&str>,
    saved_protocol: Option<&str>,
    saved_url: Option<&str>,
) -> Result<ResolvedPreset, Response> {
    let mut preset = resolve_preset(
        body.get("kind").and_then(Value::as_str).or(saved_kind),
        saved_protocol,
        body.get("base_url").and_then(Value::as_str).or(saved_url),
        body.get("name").and_then(Value::as_str),
    );
    if preset.kind != "custom" || body["protocol"].is_null() {
        return Ok(preset);
    }
    let raw = &body["protocol"];
    let Some(protocol) = raw.as_str().and_then(custom_protocol) else {
        let received = match raw {
            Value::Array(_) => "array".to_owned(),
            Value::Object(_) => "object".to_owned(),
            _ => raw.to_string(),
        };
        let message = format!(
            "不支持的 API 协议 {received}，可用协议为 anthropic（claude）、openai、gemini（google）"
        );
        return Err(panel_json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "message": message, "code": "invalid_protocol" } }),
        ));
    };
    preset.protocol = protocol.to_owned();
    Ok(preset)
}

fn normalize_auth_scheme(raw: Option<&str>) -> Option<&'static str> {
    let s = raw?.trim().to_ascii_lowercase().replace('-', "_");
    match s.as_str() {
        "authorization_bearer" | "bearer" | "authorization" => Some("authorization_bearer"),
        "x_api_key" | "apikey" | "api_key" => Some("x_api_key"),
        "x_goog_api_key" | "goog_api_key" | "google_api_key" => Some("x_goog_api_key"),
        _ => None,
    }
}

fn endpoint_auth_scheme(ep: &ApiEndpointRecord) -> &'static str {
    let preset = resolve_preset(Some(&ep.kind), Some(&ep.protocol), Some(&ep.base_url), None);
    if preset.protocol == "openai" {
        return "authorization_bearer";
    }
    let from_headers = ep
        .headers
        .get("auth_scheme")
        .or_else(|| ep.headers.get("authScheme"))
        .or_else(|| ep.headers.get("anthropic_apikey_auth_scheme"))
        .and_then(Value::as_str);
    if preset.protocol == "gemini" {
        return normalize_auth_scheme(from_headers).unwrap_or("x_goog_api_key");
    }
    normalize_auth_scheme(from_headers).unwrap_or("x_api_key")
}

fn strip_auth_scheme_headers(headers: &Map<String, Value>) -> Map<String, Value> {
    let mut next = headers.clone();
    next.shift_remove("auth_scheme");
    next.shift_remove("authScheme");
    next.shift_remove("anthropic_apikey_auth_scheme");
    next
}

fn headers_with_auth_scheme(
    headers: &Map<String, Value>,
    scheme: Option<&str>,
) -> Map<String, Value> {
    let mut next = strip_auth_scheme_headers(headers);
    if let Some(s) = scheme.map(str::trim).filter(|s| !s.is_empty()) {
        next.insert("auth_scheme".into(), Value::String(s.to_owned()));
    }
    next
}

fn mask_upstream_key(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.len() <= 8 {
        let head: String = chars.iter().take(2).collect();
        return format!("{head}…");
    }
    let head: String = chars.iter().take(4).collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

fn key_suffix(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    let start = chars.len().saturating_sub(4);
    chars[start..].iter().collect()
}

/// `max_concurrency` of a write body: `None` when absent, 400 unless an integer in range.
fn parse_max_concurrency(body: &Value) -> Result<Option<i32>, Response> {
    let Some(raw) = body.get("max_concurrency") else {
        return Ok(None);
    };
    match raw.as_u64() {
        Some(n) if (1..=u64::from(MAX_MAX_CONCURRENCY)).contains(&n) => Ok(Some(n as i32)),
        _ => Err(panel_json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": {
                "message": format!("max_concurrency must be an integer from 1 to {MAX_MAX_CONCURRENCY}"),
                "code": "invalid_max_concurrency",
            } }),
        )),
    }
}

pub fn public_endpoint_view(ep: &ApiEndpointRecord, reveal: bool) -> Value {
    let preset = resolve_preset(Some(&ep.kind), Some(&ep.protocol), Some(&ep.base_url), None);
    let base_url = if preset.base_url.is_empty() {
        ep.base_url.clone()
    } else {
        preset.base_url
    };
    let keys: Vec<Value> = ep
        .api_key_entries
        .iter()
        .map(|k| {
            json!({
                "id": k.id,
                "proxy_url": redact_proxy_url(&k.proxy_url),
                "proxy_id": k.proxy_id,
                "disabled": k.disabled,
                "cooldown_until": k.cooldown_until,
                "api_key": if reveal { k.api_key.clone() } else { mask_upstream_key(&k.api_key) },
                "key_suffix": key_suffix(&k.api_key),
            })
        })
        .collect();
    let models: Vec<Value> = ep
        .models
        .iter()
        .map(|m| {
            let mut o = Map::new();
            o.insert("id".into(), json!(m.id));
            o.insert("name".into(), json!(m.name));
            o.insert("alias".into(), json!(m.alias));
            o.insert("image".into(), json!(m.image));
            if let Some(ref levels) = m.thinking_levels {
                o.insert("thinking".into(), json!({ "levels": levels }));
            }
            Value::Object(o)
        })
        .collect();
    json!({
        "id": ep.id,
        "name": ep.name,
        "disabled": ep.disabled,
        "prefix": ep.prefix,
        "kind": preset.kind,
        "protocol": preset.protocol,
        "risk_review_enabled": ep.risk_review_enabled,
        "body_policy": if ep.body_policy == "persona" { "persona" } else { "caller" },
        "base_url": base_url,
        "headers": strip_auth_scheme_headers(&ep.headers),
        "auth_scheme": endpoint_auth_scheme(ep),
        "disable_cooling": ep.disable_cooling,
        "priority": ep.priority,
        "max_concurrency": ep.max_concurrency,
        "owner_user_id": ep.owner_user_id,
        "created_at": ep.created_at,
        "updated_at": ep.updated_at,
        "api_key_entries": keys,
        "models": models,
    })
}

fn validate_proxy_url(raw: &str) -> Result<String, ProxyError> {
    let val = raw.trim();
    if val.is_empty() {
        return Ok(String::new());
    }
    let parsed = url::Url::parse(val)
        .map_err(|_| (StatusCode::BAD_REQUEST, "invalid_proxy_url", "代理地址无效"))?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https" | "socks5" | "socks5h") {
        return Err((
            StatusCode::BAD_REQUEST,
            "invalid_proxy_url",
            "代理只支持 http、https、socks5",
        ));
    }
    if parsed.host_str().is_none() || (scheme.starts_with("socks5") && parsed.port().is_none()) {
        return Err((
            StatusCode::BAD_REQUEST,
            "invalid_proxy_url",
            "代理地址缺少主机或端口",
        ));
    }
    Ok(val.to_owned())
}

/// Proxy address without its account and password.
fn redact_proxy_url(raw: &str) -> String {
    let raw = raw.trim();
    let (scheme, rest) = raw.split_once("://").map_or(("", raw), |(s, r)| (s, r));
    // An unescaped `/` in a password must not end the search early: cut at the last `@` first.
    let host = rest.rsplit_once('@').map_or(rest, |(_, h)| h);
    let host = host.split(['/', '?', '#']).next().unwrap_or("");
    if scheme.is_empty() {
        host.to_owned()
    } else {
        format!("{scheme}://{host}")
    }
}

pub(crate) type ProxyError = (StatusCode, &'static str, &'static str);

/// Address a key's request goes through, empty for direct: the rule real requests follow.
pub(crate) async fn channel_proxy_url(
    store: &vm2_store::Store,
    proxy_id: &str,
    proxy_url: &str,
) -> Result<String, ProxyError> {
    let db = store.db().store_database();
    let proxies = ProxyDirectory::load(&db, std::iter::once(proxy_id))
        .await
        .map_err(|e| {
            tracing::warn!(error = %e, "channel proxy lookup failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "proxy_lookup_failed",
                "代理查询失败，请稍后再试",
            )
        })?;
    match proxies.egress(proxy_id, proxy_url) {
        KeyEgress::Direct => Ok(String::new()),
        KeyEgress::Proxy(url) => validate_proxy_url(&url),
        KeyEgress::Unavailable(why) => Err((
            StatusCode::BAD_REQUEST,
            match why {
                ProxyUnavailable::Deleted => "proxy_not_found",
                ProxyUnavailable::Disabled => "proxy_disabled",
                ProxyUnavailable::InvalidAddress => "invalid_proxy_url",
            },
            why.message(),
        )),
    }
}

/// (`proxy_id`, `proxy_url`) a key write asks for; `None` leaves the stored value alone. The two
/// are always written together, so an old address cannot outlive the proxy it came from.
async fn key_proxy_from_body(
    store: &vm2_store::Store,
    body: &Value,
) -> Result<(Option<String>, Option<String>), ProxyError> {
    let text = |k: &str| {
        body.get(k)
            .map(|v| v.as_str().unwrap_or("").trim().to_owned())
    };
    match (text("proxy_id"), text("proxy_url")) {
        (Some(id), _) if !id.is_empty() => {
            let url = channel_proxy_url(store, &id, "").await?;
            Ok((Some(id), Some(url)))
        }
        (None, None) => Ok((None, None)),
        (_, url) => Ok((
            Some(String::new()),
            Some(validate_proxy_url(&url.unwrap_or_default())?),
        )),
    }
}

fn proxy_error_response((status, code, message): ProxyError) -> Response {
    panel_json(
        status,
        &json!({ "ok": false, "error": { "message": message, "code": code } }),
    )
}

/// Client for a channel request. Direct ignores `HTTP_PROXY`, like the gateway does.
pub(crate) fn channel_http_client(
    proxy_url: &str,
    timeout: Duration,
) -> Result<reqwest::Client, String> {
    if !proxy_url.is_empty() {
        return CpRoutesState::build_http_client_with_proxy(Some(proxy_url), timeout)
            .map_err(|_| "代理地址无效".to_owned());
    }
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .map_err(|e| format!("http client build failed: {e}"))
}

fn build_upstream_auth_headers(
    protocol: &str,
    api_key: &str,
    extra: &Map<String, Value>,
    explicit_scheme: Option<&str>,
) -> reqwest::header::HeaderMap {
    use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
    let mut map: HashMap<String, String> = HashMap::new();
    let mut header_scheme: Option<String> = None;
    for (k, v) in extra {
        let lower = k.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "auth_scheme" | "authscheme" | "anthropic_apikey_auth_scheme"
        ) {
            if let Some(s) = v.as_str() {
                header_scheme = Some(s.to_owned());
            }
            continue;
        }
        let val_str = match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        map.insert(lower, val_str);
    }
    let key = api_key.trim().to_owned();
    let scheme = normalize_auth_scheme(explicit_scheme.or(header_scheme.as_deref()));

    if protocol == "openai" {
        map.insert("authorization".into(), format!("Bearer {key}"));
    } else if protocol == "gemini" {
        map.remove("x-api-key");
        map.remove("x-goog-api-key");
        map.remove("authorization");
        match scheme {
            Some("authorization_bearer") => {
                map.insert("authorization".into(), format!("Bearer {key}"));
            }
            Some("x_api_key") => {
                map.insert("x-api-key".into(), key);
            }
            _ => {
                map.insert("x-goog-api-key".into(), key);
            }
        }
    } else {
        if scheme == Some("authorization_bearer") {
            map.remove("x-api-key");
            map.insert("authorization".into(), format!("Bearer {key}"));
        } else {
            map.remove("authorization");
            map.insert("x-api-key".into(), key);
        }
        map.entry("anthropic-version".into())
            .or_insert_with(|| "2023-06-01".into());
    }

    let mut out = HeaderMap::new();
    for (k, v) in map {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(&v),
        ) {
            out.insert(name, val);
        }
    }
    out
}

fn skip_openai_model(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "whisper",
        "tts-",
        "dall-e",
        "chatgpt-image",
        "gpt-image",
        "text-embedding",
        "text-moderation",
        "omni-moderation",
        "davinci",
        "babbage",
        "curie",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

fn parse_upstream_models(payload: &Value, protocol: &str) -> Vec<Value> {
    let rows = payload
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| payload.get("models").and_then(Value::as_array))
        .or_else(|| payload.as_array());
    let Some(rows) = rows else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for row in rows {
        if protocol == "gemini" {
            if let Some(methods) = row
                .get("supportedGenerationMethods")
                .and_then(Value::as_array)
            {
                let supported = methods.iter().any(|m| {
                    matches!(
                        m.as_str(),
                        Some("generateContent") | Some("streamGenerateContent")
                    )
                });
                if !supported {
                    continue;
                }
            }
        }
        let raw_name = match row {
            Value::String(s) => s.trim().to_owned(),
            Value::Object(o) => o
                .get("id")
                .or_else(|| o.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_owned(),
            _ => String::new(),
        };
        let name = if protocol == "gemini" {
            raw_name
                .strip_prefix("models/")
                .or_else(|| raw_name.strip_prefix("MODELS/"))
                .unwrap_or(&raw_name)
                .to_owned()
        } else {
            raw_name
        };
        if name.is_empty() || (protocol == "openai" && skip_openai_model(&name)) {
            continue;
        }
        let key = name.to_ascii_lowercase();
        if !seen.insert(key) {
            continue;
        }
        let display_name = row
            .get("displayName")
            .or_else(|| row.get("display_name"))
            .or_else(|| row.get("id"))
            .and_then(Value::as_str)
            .unwrap_or(&name);
        out.push(json!({
            "name": name,
            "alias": name,
            "display_name": display_name,
        }));
    }
    out
}

/// Some upstreams repeat the key in their error; it must not reach the panel or the logs.
fn hide_key(text: String, key: &str) -> String {
    if key.len() >= 8 && text.contains(key) {
        text.replace(key, "••••")
    } else {
        text
    }
}

struct FetchModelsError {
    status: u16,
    code: String,
    message: String,
}

async fn fetch_upstream_models(
    preset: ResolvedPreset,
    api_key: &str,
    proxy_url: &str,
    headers: &Map<String, Value>,
    auth_scheme: Option<&str>,
) -> Result<Value, FetchModelsError> {
    let key = api_key.trim();
    if key.len() < 4 {
        return Err(FetchModelsError {
            status: 400,
            code: "key_required".into(),
            message: "需要上游 key 才能获取模型".into(),
        });
    }
    if !is_http_url(&preset.base_url) {
        return Err(FetchModelsError {
            status: 400,
            code: "invalid_base_url".into(),
            message: "base_url must be http(s)".into(),
        });
    }
    let client =
        channel_http_client(proxy_url, FETCH_MODELS_TIMEOUT).map_err(|e| FetchModelsError {
            status: 400,
            code: "invalid_proxy_url".into(),
            message: e,
        })?;
    let mut req_headers = build_upstream_auth_headers(&preset.protocol, key, headers, auth_scheme);
    req_headers.insert(
        reqwest::header::ACCEPT,
        reqwest::header::HeaderValue::from_static("application/json"),
    );

    let mut models = Vec::new();
    if preset.protocol == "gemini" {
        let mut page_token = String::new();
        let mut fallback_v1 = false;
        for page in 0..8 {
            let mut url = format!("{}/v1beta/models", preset.base_url);
            if !page_token.is_empty() {
                let enc: String =
                    url::form_urlencoded::byte_serialize(page_token.as_bytes()).collect();
                url.push_str(&format!("?pageToken={enc}"));
            }
            let resp = client
                .get(&url)
                .headers(req_headers.clone())
                .send()
                .await
                .map_err(|e| FetchModelsError {
                    status: 502,
                    code: "fetch_models_failed".into(),
                    message: e.to_string().chars().take(300).collect(),
                })?;
            let status = resp.status().as_u16();
            let text = hide_key(resp.text().await.unwrap_or_default(), key);
            let payload: Option<Value> = serde_json::from_str(&text).ok();
            let is_obj = payload.as_ref().is_some_and(Value::is_object);
            if page == 0 && (!is_obj || status == 404 || status == 405) {
                fallback_v1 = true;
                break;
            }
            if status >= 400 {
                let msg = payload
                    .as_ref()
                    .and_then(|p| {
                        p.get("error")
                            .and_then(|e| e.get("message"))
                            .or_else(|| p.get("message"))
                            .and_then(Value::as_str)
                    })
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("upstream {status}"));
                return Err(FetchModelsError {
                    status,
                    code: "fetch_models_failed".into(),
                    message: msg.chars().take(300).collect(),
                });
            }
            if let Some(ref p) = payload {
                models.extend(parse_upstream_models(p, "gemini"));
                if let Some(tok) = p
                    .get("nextPageToken")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    page_token = tok.to_owned();
                    continue;
                }
            }
            break;
        }
        if !fallback_v1 {
            return Ok(json!({
                "kind": preset.kind,
                "protocol": preset.protocol,
                "base_url": preset.base_url,
                "models": models,
            }));
        }
    }

    let mut after_id = String::new();
    for _ in 0..8 {
        let mut url = format!("{}/v1/models", preset.base_url);
        if !after_id.is_empty() {
            let enc: String = url::form_urlencoded::byte_serialize(after_id.as_bytes()).collect();
            url.push_str(&format!("?after_id={enc}"));
        }
        let resp = client
            .get(&url)
            .headers(req_headers.clone())
            .send()
            .await
            .map_err(|e| FetchModelsError {
                status: 502,
                code: "fetch_models_failed".into(),
                message: e.to_string().chars().take(300).collect(),
            })?;
        let status = resp.status().as_u16();
        let text = hide_key(resp.text().await.unwrap_or_default(), key);
        let payload: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if status >= 400 {
            let msg = payload
                .get("error")
                .and_then(|e| e.get("message"))
                .or_else(|| payload.get("message"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("upstream {status}"));
            return Err(FetchModelsError {
                status,
                code: "fetch_models_failed".into(),
                message: msg.chars().take(300).collect(),
            });
        }
        models.extend(parse_upstream_models(&payload, &preset.protocol));
        let has_more = payload
            .get("has_more")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let last_id = payload.get("last_id").and_then(Value::as_str).unwrap_or("");
        if !has_more || last_id.is_empty() || last_id == after_id {
            break;
        }
        after_id = last_id.to_owned();
    }

    Ok(json!({
        "kind": preset.kind,
        "protocol": preset.protocol,
        "base_url": preset.base_url,
        "models": models,
    }))
}

fn parse_models_input(endpoint_id: &str, items: &[Value]) -> Vec<ApiEndpointModelRecord> {
    let mut out = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        let name = item
            .get("name")
            .or_else(|| item.get("upstream_name"))
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let alias = item
            .get("alias")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(name);
        if name.is_empty() || alias.is_empty() {
            continue;
        }
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| s.starts_with("em_"))
            .map(str::to_owned)
            .unwrap_or_else(|| nid("em_"));
        let image = item.get("image").and_then(Value::as_bool).unwrap_or(false);
        let thinking = item
            .get("thinking")
            .and_then(|t| t.get("levels"))
            .or_else(|| item.get("thinking_levels"))
            .filter(|v| v.is_array())
            .cloned();
        out.push(ApiEndpointModelRecord {
            id,
            endpoint_id: endpoint_id.to_owned(),
            sort: idx as i32,
            name: name.to_owned(),
            alias: alias.to_owned(),
            image,
            thinking_levels: thinking,
        });
    }
    out
}

fn merge_model_lists(
    endpoint_id: &str,
    existing: &[ApiEndpointModelRecord],
    fetched: &[Value],
) -> Vec<ApiEndpointModelRecord> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for m in existing {
        let key = m.name.to_ascii_lowercase();
        if !m.name.is_empty() && seen.insert(key) {
            out.push(ApiEndpointModelRecord {
                sort: out.len() as i32,
                ..m.clone()
            });
        }
    }
    for row in fetched {
        let name = row
            .get("name")
            .or_else(|| row.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if name.is_empty() || !seen.insert(name.to_ascii_lowercase()) {
            continue;
        }
        let alias = row
            .get("alias")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(name);
        out.push(ApiEndpointModelRecord {
            id: nid("em_"),
            endpoint_id: endpoint_id.to_owned(),
            sort: out.len() as i32,
            name: name.to_owned(),
            alias: alias.to_owned(),
            image: row.get("image").and_then(Value::as_bool).unwrap_or(false),
            thinking_levels: None,
        });
    }
    out
}

struct SavedKeyInfo {
    api_key: String,
    proxy_id: String,
    proxy_url: String,
    base_url: String,
    protocol: String,
    headers: Map<String, Value>,
    auth_scheme: String,
}

async fn find_saved_endpoint_key(
    cp: &CpRoutesState,
    key_id: &str,
) -> vm2_store::error::Result<Option<SavedKeyInfo>> {
    let kid = key_id.trim();
    if kid.is_empty() {
        return Ok(None);
    }
    let eps = cp.vm2_store.api_endpoints().list_hydrated().await?;
    for ep in eps {
        for k in &ep.api_key_entries {
            if k.id == kid {
                return Ok(Some(SavedKeyInfo {
                    api_key: k.api_key.clone(),
                    proxy_id: k.proxy_id.clone(),
                    proxy_url: k.proxy_url.clone(),
                    base_url: ep.base_url.clone(),
                    protocol: ep.protocol.clone(),
                    headers: ep.headers.clone(),
                    auth_scheme: endpoint_auth_scheme(&ep).to_owned(),
                }));
            }
        }
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// 9 API-endpoint route handlers

pub(super) fn endpoint_supplier(
    body: &Value,
    owner: Option<&str>,
) -> Result<Option<Option<Value>>, Response> {
    vm2_hostports::stores::parse_supplier_tag_input(body, owner, "manual", CpRoutesState::now_ms())
        .map(|(present, clear, tag)| present.then_some(if clear { None } else { tag }))
        .map_err(|e| {
            panel_json(
                StatusCode::BAD_REQUEST,
                &json!({"ok":false,"error":{"code":e.code,"message":e.message}}),
            )
        })
}

pub(super) fn save_endpoint_supplier(
    tags: &vm2_hostports::stores::SupplierTagStore,
    id: &str,
    change: Option<Option<Value>>,
    body: &Value,
) -> Option<Value> {
    match change {
        Some(Some(tag)) => tags.set_from_body("endpoint", id, &tag, body),
        Some(None) => tags.remove("endpoint", id),
        None => tags.get("endpoint", id),
    }
}

fn attach_endpoint_supplier(mut view: Value, tag: Option<Value>) -> Value {
    if let Some(m) = view.as_object_mut() {
        let supplier_id = tag
            .as_ref()
            .and_then(|t| t.get("supplier_id").cloned())
            .unwrap_or(Value::Null);
        let supplier_name = tag
            .as_ref()
            .and_then(|t| t.get("supplier_name").cloned())
            .unwrap_or(Value::Null);
        m.insert("supplier".into(), tag.unwrap_or(Value::Null));
        m.insert("supplier_id".into(), supplier_id);
        m.insert("supplier_name".into(), supplier_name);
    }
    view
}

fn available_key<'a>(ep: &'a ApiEndpointRecord, now: &str) -> Option<&'a ApiEndpointKeyRecord> {
    ep.api_key_entries.iter().find(|key| {
        !key.disabled
            && (ep.disable_cooling
                || key
                    .cooldown_until
                    .as_deref()
                    .is_none_or(|until| until <= now))
    })
}

// Only send the channel and model fields needed by /models. Credentials, headers,
// upstream URLs and supplier information do not belong in this view.
fn model_view(ep: &ApiEndpointRecord, now: &str, resolve: impl Fn(&str) -> Option<Value>) -> Value {
    let models: Vec<Value> = ep
        .models
        .iter()
        .map(|m| {
            let price = resolve(&m.name).or_else(|| {
                let requested = gateway_upstream::api_endpoint_model_id(&ep.prefix, &m.alias);
                if requested.is_empty() || requested == m.name {
                    return None;
                }
                resolve(&requested)
            });
            let pricing = price.map(|hit| {
                json!({
                    "id": hit["id"], "platform": hit["platform"], "source": hit["source"],
                    "effective": hit["price"],
                })
            });
            json!({"name":m.name, "alias":m.alias, "pricing":pricing})
        })
        .collect();
    json!({"id":ep.id, "name":ep.name, "protocol":ep.protocol, "prefix":ep.prefix,
        "disabled":ep.disabled, "available": !ep.disabled && available_key(ep, now).is_some(), "models":models})
}

/// `GET /api/panel/api-endpoints` (live PG rows + `API_ENDPOINT_PRESETS`)
async fn list_endpoints(
    axum::extract::State(state): axum::extract::State<PanelState>,
    Extension(cp): Extension<Arc<CpRoutesState>>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let prices = if url::form_urlencoded::parse(meta.search.trim_start_matches('?').as_bytes())
        .any(|(k, v)| k == "view" && v == "models")
    {
        let Some(pc) = state.p10.as_ref().and_then(|d| d.prices.as_deref()) else {
            return panel_json(
                StatusCode::SERVICE_UNAVAILABLE,
                &json!({"ok":false,"error":{"code":"price_catalog_unavailable"}}),
            );
        };
        Some(pc)
    } else {
        None
    };
    let now = CpRoutesState::now_iso();
    let filter_owner = url::form_urlencoded::parse(meta.search.trim_start_matches('?').as_bytes())
        .find(|(k, _)| k == "owner_user_id")
        .map(|(_, v)| v.trim().to_owned())
        .filter(|s| !s.is_empty());
    let filter_supplier =
        url::form_urlencoded::parse(meta.search.trim_start_matches('?').as_bytes())
            .find(|(k, _)| k == "supplier_id")
            .map(|(_, v)| v.trim().to_owned())
            .filter(|s| !s.is_empty());
    let all = match cp.vm2_store.api_endpoints().list_hydrated().await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, "list api_endpoints failed");
            return panel_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "ok": false, "error": { "message": "failed to load endpoints" } }),
            );
        }
    };
    let items: Vec<Value> = all
        .iter()
        .filter(|ep| {
            filter_owner
                .as_deref()
                .is_none_or(|want| ep.owner_user_id.as_deref() == Some(want))
        })
        .filter_map(|ep| {
            let tag = cp.supplier_tags.get("endpoint", &ep.id);
            if let Some(want_sup) = filter_supplier.as_deref()
                && tag
                    .as_ref()
                    .and_then(|t| t.get("supplier_id"))
                    .and_then(Value::as_str)
                    != Some(want_sup)
            {
                return None;
            }
            if let Some(pc) = prices {
                return Some(model_view(ep, &now, |id| pc.resolve(id)));
            }
            Some(attach_endpoint_supplier(
                public_endpoint_view(ep, false),
                tag,
            ))
        })
        .collect();
    panel_json(
        StatusCode::OK,
        &json!({
            "ok": true,
            "items": items,
            "presets": api_endpoint_presets(),
        }),
    )
}

/// `POST /api/panel/api-endpoints/fetch-models`
async fn fetch_models_adhoc(Extension(cp): Extension<Arc<CpRoutesState>>, body: Body) -> Response {
    let body = read_json_body_or_empty(body, 8192).await;
    let saved = match body.get("key_id").and_then(Value::as_str) {
        Some(kid) => match find_saved_endpoint_key(&cp, kid).await {
            Ok(saved) => saved,
            Err(e) => {
                tracing::warn!(error = %e, "load api endpoint key failed");
                return panel_json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({ "ok": false, "error": { "message": "failed to load endpoints", "code": "endpoint_lookup_failed" } }),
                );
            }
        },
        None => None,
    };
    let preset = match resolve_request_preset(
        &body,
        None,
        saved.as_ref().map(|s| s.protocol.as_str()),
        saved.as_ref().map(|s| s.base_url.as_str()),
    ) {
        Ok(preset) => preset,
        Err(response) => return response,
    };
    // Proxy fields in the request describe an unsaved choice; without them the saved key's apply.
    let field = |k: &str| body.get(k).map(|v| v.as_str().unwrap_or(""));
    let (proxy_id, custom_url) = match (field("proxy_id"), field("proxy_url"), &saved) {
        (None, None, Some(k)) => (k.proxy_id.as_str(), k.proxy_url.as_str()),
        (id, url, _) => (id.unwrap_or(""), url.unwrap_or("")),
    };
    let proxy_url = match channel_proxy_url(&cp.vm2_store, proxy_id, custom_url).await {
        Ok(url) => url,
        Err(e) => return proxy_error_response(e),
    };
    let headers = body
        .get("headers")
        .and_then(Value::as_object)
        .cloned()
        .or_else(|| saved.as_ref().map(|s| s.headers.clone()))
        .unwrap_or_default();
    let api_key = body
        .get("api_key")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| saved.as_ref().map(|s| s.api_key.as_str()))
        .unwrap_or("");
    let auth_scheme = body
        .get("auth_scheme")
        .or_else(|| body.get("authScheme"))
        .and_then(Value::as_str)
        .or_else(|| saved.as_ref().map(|s| s.auth_scheme.as_str()));

    match fetch_upstream_models(preset, api_key, &proxy_url, &headers, auth_scheme).await {
        Ok(mut res) => {
            if let Some(obj) = res.as_object_mut() {
                obj.insert("ok".into(), json!(true));
            }
            panel_json(StatusCode::OK, &res)
        }
        Err(e) => {
            let status = if e.status > 0 && e.status < 600 {
                StatusCode::from_u16(e.status).unwrap_or(StatusCode::BAD_REQUEST)
            } else {
                StatusCode::BAD_REQUEST
            };
            panel_json(
                status,
                &json!({ "ok": false, "error": { "message": e.message, "code": e.code } }),
            )
        }
    }
}

/// `POST /api/panel/api-endpoints`
async fn create_endpoint(
    Extension(cp): Extension<Arc<CpRoutesState>>,
    delegated: Option<Extension<IntegrationDelegated>>,
    body: Body,
) -> Response {
    let body = read_json_body_or_empty(body, 1 << 20).await;
    let (channel_proxy_id, channel_proxy_url) =
        match key_proxy_from_body(&cp.vm2_store, &body).await {
            Ok((id, url)) => (id.unwrap_or_default(), url.unwrap_or_default()),
            Err(e) => return proxy_error_response(e),
        };
    // Every key is checked before anything is written.
    let mut new_keys = Vec::new();
    for entry in body
        .get("api_key_entries")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let api_key = entry
            .get("api_key")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if api_key.len() < 4 {
            return panel_json(
                StatusCode::BAD_REQUEST,
                &json!({ "ok": false, "error": { "message": "api_key too short", "code": "key_too_short" } }),
            );
        }
        // A key that does not mention a proxy takes the channel's; an empty one means direct.
        let (proxy_id, proxy_url) = match key_proxy_from_body(&cp.vm2_store, entry).await {
            Ok((Some(id), Some(url))) => (id, url),
            Ok(_) => (channel_proxy_id.clone(), channel_proxy_url.clone()),
            Err(e) => return proxy_error_response(e),
        };
        new_keys.push(ApiEndpointKeyRecord {
            id: nid("ek_"),
            endpoint_id: String::new(),
            api_key: api_key.to_owned(),
            proxy_url,
            proxy_id,
            disabled: entry
                .get("disabled")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            cooldown_until: None,
            created_at: CpRoutesState::now_iso(),
        });
    }

    if let Some(rv) = body.get("risk_review_enabled") {
        if !rv.is_boolean() {
            return panel_json(
                StatusCode::BAD_REQUEST,
                &json!({ "ok": false, "error": { "message": "risk_review_enabled must be a boolean", "code": "invalid_risk_review" } }),
            );
        }
    }
    let body_policy = match body.get("body_policy") {
        None => "caller".to_owned(),
        Some(Value::String(s)) if s == "caller" || s == "persona" => s.clone(),
        _ => {
            return panel_json(
                StatusCode::BAD_REQUEST,
                &json!({ "ok": false, "error": { "message": "body_policy must be one of caller, persona", "code": "invalid_body_policy" } }),
            );
        }
    };

    let max_concurrency = match parse_max_concurrency(&body) {
        Ok(cap) => cap.unwrap_or(DEFAULT_MAX_CONCURRENCY as i32),
        Err(response) => return response,
    };

    let preset = match resolve_request_preset(&body, None, None, None) {
        Ok(preset) => preset,
        Err(response) => return response,
    };
    if !is_http_url(&preset.base_url) {
        return panel_json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "message": "base_url must be http(s)", "code": "invalid_base_url" } }),
        );
    }

    let raw_headers = body
        .get("headers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let scheme = body
        .get("auth_scheme")
        .or_else(|| body.get("authScheme"))
        .and_then(Value::as_str);
    let now_iso = CpRoutesState::now_iso();
    let ep_id = nid("ep_");
    let rec = ApiEndpointRecord {
        id: ep_id.clone(),
        name: preset.name,
        disabled: body
            .get("disabled")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        prefix: body
            .get("prefix")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned(),
        base_url: preset.base_url,
        headers: headers_with_auth_scheme(&raw_headers, scheme),
        disable_cooling: body
            .get("disable_cooling")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        priority: body.get("priority").and_then(Value::as_i64).unwrap_or(0) as i32,
        max_concurrency,
        kind: preset.kind,
        protocol: preset.protocol,
        risk_review_enabled: body
            .get("risk_review_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        body_policy,
        owner_user_id: body
            .get("owner_user_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        created_at: now_iso.clone(),
        updated_at: now_iso.clone(),
        api_key_entries: Vec::new(),
        models: Vec::new(),
    };

    let repo = cp.vm2_store.api_endpoints();
    let supplier = match endpoint_supplier(&body, rec.owner_user_id.as_deref()) {
        Ok(change) => change,
        Err(response) => return response,
    };
    match repo.insert_endpoint(&rec).await {
        Ok(c) => {
            c.publish(cp.vm2_store.cache().as_ref());
        }
        Err(e) => {
            return panel_json(
                StatusCode::BAD_REQUEST,
                &json!({ "ok": false, "error": { "message": e.to_string(), "code": "create_failed" } }),
            );
        }
    }

    if let Some(models_arr) = body.get("models").and_then(Value::as_array) {
        if !models_arr.is_empty() {
            let parsed = parse_models_input(&ep_id, models_arr);
            if let Ok(c) = repo.replace_models(&ep_id, &parsed).await {
                c.publish(cp.vm2_store.cache().as_ref());
            }
        }
    }

    for mut key in new_keys {
        key.endpoint_id = ep_id.clone();
        match repo.insert_key(&key).await {
            Ok(c) => {
                c.publish(cp.vm2_store.cache().as_ref());
            }
            Err(e) => {
                return panel_json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({ "ok": false, "error": { "message": e.to_string(), "code": "key_create_failed" } }),
                );
            }
        }
    }

    let hydrated = repo
        .get_hydrated(&ep_id)
        .await
        .ok()
        .flatten()
        .unwrap_or(rec);
    let saved_tag = save_endpoint_supplier(&cp.supplier_tags, &ep_id, supplier, &body);
    cp.notify_topology_resync(
        "api_endpoints_create",
        &["api_endpoints", "api_endpoint_keys", "api_endpoint_models"],
    );
    let reveal = delegated.is_none();
    panel_json(
        StatusCode::CREATED,
        &json!({ "ok": true, "item": attach_endpoint_supplier(public_endpoint_view(&hydrated, reveal), saved_tag) }),
    )
}

/// `PATCH /api/panel/api-endpoints/:id`
async fn update_endpoint(
    Extension(cp): Extension<Arc<CpRoutesState>>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let id = meta.path.rsplit('/').next().unwrap_or("").to_owned();
    let body = read_json_body_or_empty(body, 1 << 20).await;
    let (key_proxy_id, key_proxy_url) = match key_proxy_from_body(&cp.vm2_store, &body).await {
        Ok(v) => v,
        Err(e) => return proxy_error_response(e),
    };

    let repo = cp.vm2_store.api_endpoints();
    let Some(mut rec) = repo.get_hydrated(&id).await.ok().flatten() else {
        return panel_json(
            StatusCode::NOT_FOUND,
            &json!({ "ok": false, "error": { "message": "endpoint not found" } }),
        );
    };

    if let Some(name) = body.get("name").and_then(Value::as_str) {
        let t: String = name.trim().chars().take(80).collect();
        if !t.is_empty() {
            rec.name = t;
        }
    }
    if let Some(d) = body.get("disabled").and_then(Value::as_bool) {
        rec.disabled = d;
    }
    if let Some(rv) = body.get("risk_review_enabled") {
        let Some(b) = rv.as_bool() else {
            return panel_json(
                StatusCode::BAD_REQUEST,
                &json!({ "ok": false, "error": { "message": "risk_review_enabled must be a boolean", "code": "invalid_risk_review" } }),
            );
        };
        rec.risk_review_enabled = b;
    }
    if let Some(bp) = body.get("body_policy") {
        match bp.as_str() {
            Some("caller") | Some("persona") => rec.body_policy = bp.as_str().unwrap().to_owned(),
            _ => {
                return panel_json(
                    StatusCode::BAD_REQUEST,
                    &json!({ "ok": false, "error": { "message": "body_policy must be one of caller, persona", "code": "invalid_body_policy" } }),
                );
            }
        }
    }
    if let Some(pref) = body.get("prefix").and_then(Value::as_str) {
        rec.prefix = pref.trim().to_owned();
    }
    if body.get("kind").is_some()
        || body.get("protocol").is_some()
        || body.get("base_url").is_some()
    {
        let preset = match resolve_request_preset(
            &body,
            Some(&rec.kind),
            Some(&rec.protocol),
            Some(&rec.base_url),
        ) {
            Ok(preset) => preset,
            Err(response) => return response,
        };
        if !is_http_url(&preset.base_url) {
            return panel_json(
                StatusCode::BAD_REQUEST,
                &json!({ "ok": false, "error": { "message": "base_url must be http(s)", "code": "invalid_base_url" } }),
            );
        }
        rec.kind = preset.kind;
        rec.protocol = preset.protocol;
        rec.base_url = preset.base_url;
    }
    if let Some(hdrs) = body.get("headers").and_then(Value::as_object) {
        rec.headers = hdrs.clone();
    }
    if body.get("auth_scheme").is_some() || body.get("authScheme").is_some() {
        let s = body
            .get("auth_scheme")
            .or_else(|| body.get("authScheme"))
            .and_then(Value::as_str);
        rec.headers = headers_with_auth_scheme(&rec.headers, s);
    }
    if let Some(dc) = body.get("disable_cooling").and_then(Value::as_bool) {
        rec.disable_cooling = dc;
    }
    if let Some(p) = body.get("priority").and_then(Value::as_i64) {
        rec.priority = p as i32;
    }
    match parse_max_concurrency(&body) {
        Ok(Some(cap)) => rec.max_concurrency = cap,
        Ok(None) => {}
        Err(response) => return response,
    }
    if body
        .as_object()
        .is_some_and(|o| o.contains_key("owner_user_id"))
    {
        rec.owner_user_id = body
            .get("owner_user_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
    }
    rec.updated_at = CpRoutesState::now_iso();

    let supplier = match endpoint_supplier(&body, rec.owner_user_id.as_deref()) {
        Ok(change) => change,
        Err(response) => return response,
    };
    if let Err(e) = repo.update_endpoint(&rec).await {
        return panel_json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "message": e.to_string() } }),
        );
    }

    if let Some(models_arr) = body.get("models").and_then(Value::as_array) {
        let parsed = parse_models_input(&id, models_arr);
        let _ = repo.replace_models(&id, &parsed).await;
    }
    if let Some(fetched) = body.get("fetched_models").and_then(Value::as_array) {
        if let Some(cur) = repo.get_hydrated(&id).await.ok().flatten() {
            let merged = merge_model_lists(&id, &cur.models, fetched);
            let _ = repo.replace_models(&id, &merged).await;
        }
    }

    let key_id = body
        .get("key_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let api_key = body
        .get("api_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if !key_id.is_empty() {
        let patch = ApiEndpointKeyPatch {
            api_key: (!api_key.is_empty()).then(|| api_key.to_owned()),
            proxy_url: key_proxy_url,
            proxy_id: key_proxy_id,
            disabled: None,
            cooldown_until: None,
        };
        let _ = repo.update_key(key_id, &patch).await;
    } else if api_key.len() >= 4 {
        let krec = ApiEndpointKeyRecord {
            id: nid("ek_"),
            endpoint_id: id.clone(),
            api_key: api_key.to_owned(),
            proxy_url: key_proxy_url.unwrap_or_default(),
            proxy_id: key_proxy_id.unwrap_or_default(),
            disabled: false,
            cooldown_until: None,
            created_at: CpRoutesState::now_iso(),
        };
        let _ = repo.insert_key(&krec).await;
    }

    let saved = repo.get_hydrated(&id).await.ok().flatten().unwrap_or(rec);
    let saved_tag = save_endpoint_supplier(&cp.supplier_tags, &id, supplier, &body);
    cp.notify_topology_resync(
        "api_endpoints_update",
        &["api_endpoints", "api_endpoint_keys", "api_endpoint_models"],
    );
    panel_json(
        StatusCode::OK,
        &json!({ "ok": true, "item": attach_endpoint_supplier(public_endpoint_view(&saved, false), saved_tag) }),
    )
}

/// `DELETE /api/panel/api-endpoints/:id`
async fn delete_endpoint(
    Extension(cp): Extension<Arc<CpRoutesState>>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let id = meta.path.rsplit('/').next().unwrap_or("").to_owned();
    let repo = cp.vm2_store.api_endpoints();
    match repo.remove_endpoint(&id).await {
        Ok(c) if *c.value() => {
            c.publish(cp.vm2_store.cache().as_ref());
            let _ = cp.supplier_tags.remove("endpoint", &id);
            cp.notify_topology_resync(
                "api_endpoints_delete",
                &["api_endpoints", "api_endpoint_keys", "api_endpoint_models"],
            );
            panel_json(StatusCode::OK, &json!({ "ok": true, "deleted": id }))
        }
        Ok(_) => panel_json(
            StatusCode::NOT_FOUND,
            &json!({ "ok": false, "error": { "message": "endpoint not found" } }),
        ),
        Err(e) => panel_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "ok": false, "error": { "message": e.to_string() } }),
        ),
    }
}

/// `POST /api/panel/api-endpoints/:id/fetch-models`
async fn fetch_models_for_endpoint(
    Extension(cp): Extension<Arc<CpRoutesState>>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let id = meta.path.split('/').nth(4).unwrap_or("").to_owned();
    let body = read_json_body_or_empty(body, 8192).await;
    let repo = cp.vm2_store.api_endpoints();
    let Some(ep) = repo.get_hydrated(&id).await.ok().flatten() else {
        return panel_json(
            StatusCode::NOT_FOUND,
            &json!({ "ok": false, "error": { "message": "endpoint not found" } }),
        );
    };
    let req_key_id = body.get("key_id").and_then(Value::as_str);
    let Some(key) = ep
        .api_key_entries
        .iter()
        .find(|k| !k.disabled && req_key_id.is_none_or(|want| k.id == want))
        .cloned()
    else {
        return panel_json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "message": "需要上游 key 才能获取模型", "code": "key_required" } }),
        );
    };

    let proxy_url = match channel_proxy_url(&cp.vm2_store, &key.proxy_id, &key.proxy_url).await {
        Ok(url) => url,
        Err(e) => return proxy_error_response(e),
    };
    let fetched_res = match fetch_upstream_models(
        resolve_preset(Some(&ep.kind), Some(&ep.protocol), Some(&ep.base_url), None),
        &key.api_key,
        &proxy_url,
        &ep.headers,
        None,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            let status = if e.status > 0 && e.status < 600 {
                StatusCode::from_u16(e.status).unwrap_or(StatusCode::BAD_REQUEST)
            } else {
                StatusCode::BAD_REQUEST
            };
            return panel_json(
                status,
                &json!({ "ok": false, "error": { "message": e.message, "code": e.code } }),
            );
        }
    };
    let models = fetched_res
        .get("models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let apply = body.get("apply").and_then(Value::as_bool) != Some(false);
    let saved = if apply {
        let Some(current) = repo.get_hydrated(&id).await.ok().flatten() else {
            return panel_json(
                StatusCode::NOT_FOUND,
                &json!({ "ok": false, "error": { "message": "endpoint not found" } }),
            );
        };
        let current_key = current
            .api_key_entries
            .iter()
            .find(|k| k.id == key.id && !k.disabled);
        let unchanged = current.base_url == ep.base_url
            && current.kind == ep.kind
            && current.protocol == ep.protocol
            && current.headers == ep.headers
            && current_key.is_some_and(|ck| {
                ck.api_key == key.api_key
                    && ck.proxy_id == key.proxy_id
                    && ck.proxy_url == key.proxy_url
            });
        if !unchanged {
            return panel_json(
                StatusCode::CONFLICT,
                &json!({ "ok": false, "error": { "message": "渠道配置已变更，请重新获取模型", "code": "endpoint_changed" } }),
            );
        }
        let merged = merge_model_lists(&id, &current.models, &models);
        if let Ok(c) = repo.replace_models(&id, &merged).await {
            c.publish(cp.vm2_store.cache().as_ref());
        }
        cp.notify_topology_resync("api_endpoints_fetch_models", &["api_endpoint_models"]);
        repo.get_hydrated(&id)
            .await
            .ok()
            .flatten()
            .unwrap_or(current)
    } else {
        ep
    };

    panel_json(
        StatusCode::OK,
        &json!({
            "ok": true,
            "fetched": models.len(),
            "item": public_endpoint_view(&saved, false),
            "models": models,
        }),
    )
}

/// `POST /api/panel/api-endpoints/:id/keys`
async fn add_endpoint_key(
    Extension(cp): Extension<Arc<CpRoutesState>>,
    Extension(meta): Extension<RequestMeta>,
    delegated: Option<Extension<IntegrationDelegated>>,
    body: Body,
) -> Response {
    let id = meta.path.split('/').nth(4).unwrap_or("").to_owned();
    let body = read_json_body_or_empty(body, 8192).await;
    let repo = cp.vm2_store.api_endpoints();
    if repo.get_hydrated(&id).await.ok().flatten().is_none() {
        return panel_json(
            StatusCode::NOT_FOUND,
            &json!({ "ok": false, "error": { "message": "endpoint not found", "code": "endpoint_not_found" } }),
        );
    }
    let api_key = body
        .get("api_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if api_key.len() < 4 {
        return panel_json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "message": "api_key too short", "code": "key_too_short" } }),
        );
    }
    let (proxy_id, proxy_url) = match key_proxy_from_body(&cp.vm2_store, &body).await {
        Ok(v) => v,
        Err(e) => return proxy_error_response(e),
    };
    let key_rec = ApiEndpointKeyRecord {
        id: nid("ek_"),
        endpoint_id: id.clone(),
        api_key: api_key.to_owned(),
        proxy_url: proxy_url.unwrap_or_default(),
        proxy_id: proxy_id.unwrap_or_default(),
        disabled: body
            .get("disabled")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        cooldown_until: None,
        created_at: CpRoutesState::now_iso(),
    };
    let inserted = match repo.insert_key(&key_rec).await {
        Ok(c) => {
            let val = c.value().clone();
            c.publish(cp.vm2_store.cache().as_ref());
            val
        }
        Err(e) => {
            return panel_json(
                StatusCode::BAD_REQUEST,
                &json!({ "ok": false, "error": { "message": e.to_string() } }),
            );
        }
    };
    cp.notify_topology_resync("api_endpoints_add_key", &["api_endpoint_keys"]);
    let reveal = delegated.is_none();
    let item = repo
        .get_hydrated(&id)
        .await
        .ok()
        .flatten()
        .and_then(|ep| {
            let view = public_endpoint_view(&ep, reveal);
            view.get("api_key_entries")
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter()
                        .find(|k| k.get("id").and_then(Value::as_str) == Some(inserted.id.as_str()))
                        .cloned()
                })
        })
        .unwrap_or_else(|| json!(inserted));
    panel_json(StatusCode::CREATED, &json!({ "ok": true, "item": item }))
}

/// `DELETE /api/panel/api-endpoints/:id/keys/:keyId`
async fn delete_endpoint_key(
    Extension(cp): Extension<Arc<CpRoutesState>>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let kid = meta.path.rsplit('/').next().unwrap_or("").to_owned();
    let repo = cp.vm2_store.api_endpoints();
    match repo.remove_key(&kid).await {
        Ok(c) if *c.value() => {
            c.publish(cp.vm2_store.cache().as_ref());
            cp.notify_topology_resync("api_endpoints_delete_key", &["api_endpoint_keys"]);
            panel_json(StatusCode::OK, &json!({ "ok": true, "deleted": kid }))
        }
        Ok(_) => panel_json(
            StatusCode::NOT_FOUND,
            &json!({ "ok": false, "error": { "message": "key not found" } }),
        ),
        Err(e) => panel_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "ok": false, "error": { "message": e.to_string() } }),
        ),
    }
}

/// `PATCH /api/panel/api-endpoints/:id/keys/:keyId`
async fn update_endpoint_key(
    Extension(cp): Extension<Arc<CpRoutesState>>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let kid = meta.path.rsplit('/').next().unwrap_or("").to_owned();
    let body = read_json_body_or_empty(body, 8192).await;
    let obj = body.as_object();
    let (proxy_id, proxy_url) = match key_proxy_from_body(&cp.vm2_store, &body).await {
        Ok(v) => v,
        Err(e) => return proxy_error_response(e),
    };
    let patch = ApiEndpointKeyPatch {
        api_key: body
            .get("api_key")
            .and_then(Value::as_str)
            .map(str::to_owned),
        proxy_url,
        proxy_id,
        disabled: body.get("disabled").and_then(Value::as_bool),
        cooldown_until: if obj.is_some_and(|o| o.contains_key("cooldown_until")) {
            Some(
                body.get("cooldown_until")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            )
        } else {
            None
        },
    };
    let repo = cp.vm2_store.api_endpoints();
    let updated = match repo.update_key(&kid, &patch).await {
        Ok(c) => {
            let val = c.value().clone();
            c.publish(cp.vm2_store.cache().as_ref());
            val
        }
        Err(e) => {
            return panel_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "ok": false, "error": { "message": e.to_string() } }),
            );
        }
    };
    let Some(krec) = updated else {
        return panel_json(
            StatusCode::NOT_FOUND,
            &json!({ "ok": false, "error": { "message": "key not found" } }),
        );
    };
    cp.notify_topology_resync("api_endpoints_update_key", &["api_endpoint_keys"]);
    let item = repo
        .get_hydrated(&krec.endpoint_id)
        .await
        .ok()
        .flatten()
        .and_then(|ep| {
            let view = public_endpoint_view(&ep, false);
            view.get("api_key_entries")
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter()
                        .find(|k| k.get("id").and_then(Value::as_str) == Some(kid.as_str()))
                        .cloned()
                })
        })
        .unwrap_or(Value::Null);
    panel_json(StatusCode::OK, &json!({ "ok": true, "item": item }))
}

// ---------------------------------------------------------------------------
// Panel console debug messages (`POST /api/panel/{api,anthropic}/messages`)

struct ConsoleError {
    status: u16,
    code: String,
    message: String,
}

impl ConsoleError {
    fn new(status: u16, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
        }
    }
}

fn validate_custom_headers(raw: Option<&Value>) -> Result<Map<String, Value>, ConsoleError> {
    let Some(v) = raw else {
        return Ok(Map::new());
    };
    if v.is_null() || v.as_str() == Some("") {
        return Ok(Map::new());
    }
    let Some(obj) = v.as_object() else {
        return Err(ConsoleError::new(
            400,
            "invalid_headers",
            "自定义头必须是对象",
        ));
    };
    if obj.len() > MAX_HEADER_PAIRS {
        return Err(ConsoleError::new(400, "invalid_headers", "自定义头过多"));
    }
    let mut out = Map::new();
    for (k, val) in obj {
        let name = k.trim();
        let val_s = match val {
            Value::Null => String::new(),
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        if name.is_empty()
            || name.contains('\r')
            || name.contains('\n')
            || name.contains(':')
            || val_s.contains('\r')
            || val_s.contains('\n')
        {
            return Err(ConsoleError::new(
                400,
                "invalid_headers",
                "自定义头含无效字符",
            ));
        }
        out.insert(name.to_owned(), Value::String(val_s));
    }
    Ok(out)
}

fn pick_scheduled_endpoint(
    endpoints: &[ApiEndpointRecord],
    requested_model: &str,
) -> Result<(ApiEndpointRecord, ApiEndpointKeyRecord, String), ConsoleError> {
    let want = requested_model.trim();
    if want.is_empty() {
        return Err(ConsoleError::new(400, "model_required", "先填模型"));
    }
    let now_iso = CpRoutesState::now_iso();
    let mut matched_model = false;
    for ep in endpoints {
        if ep.disabled {
            continue;
        }
        let upstream_model = ep.models.iter().find_map(|m| {
            let aliased = if ep.prefix.is_empty() {
                m.alias.clone()
            } else {
                format!("{}{}", ep.prefix, m.alias)
            };
            if aliased.eq_ignore_ascii_case(want)
                || m.alias.eq_ignore_ascii_case(want)
                || m.name.eq_ignore_ascii_case(want)
            {
                Some(m.name.clone())
            } else {
                None
            }
        });
        let Some(upstream_model) = upstream_model else {
            continue;
        };
        matched_model = true;
        if let Some(k) = available_key(ep, &now_iso) {
            return Ok((ep.clone(), k.clone(), upstream_model));
        }
    }
    if matched_model {
        Err(ConsoleError::new(
            503,
            "api_pool_exhausted",
            "没有可用的 API 上游",
        ))
    } else {
        Err(ConsoleError::new(
            404,
            "model_not_found",
            "未找到匹配的 API 模型",
        ))
    }
}

fn extract_reply_text(body: &Value) -> String {
    if let Some(content) = body.get("content") {
        if let Some(s) = content.as_str() {
            if !s.is_empty() {
                return s.to_owned();
            }
        }
        if let Some(arr) = content.as_array() {
            let joined: String = arr
                .iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect();
            if !joined.is_empty() {
                return joined;
            }
        }
    }
    if let Some(output) = body.get("output").and_then(Value::as_array) {
        let mut s = String::new();
        for item in output {
            if let Some(c) = item.get("content").and_then(Value::as_str) {
                s.push_str(c);
            } else if let Some(arr) = item.get("content").and_then(Value::as_array) {
                for b in arr {
                    if let Some(t) = b.get("text").and_then(Value::as_str) {
                        s.push_str(t);
                    }
                }
            }
        }
        if !s.is_empty() {
            return s;
        }
    }
    if let Some(cands) = body.get("candidates").and_then(Value::as_array) {
        let mut s = String::new();
        for c in cands {
            if let Some(parts) = c
                .get("content")
                .and_then(|co| co.get("parts"))
                .and_then(Value::as_array)
            {
                for p in parts {
                    if p.get("thought").and_then(Value::as_bool) == Some(true) {
                        continue;
                    }
                    if let Some(t) = p.get("text").and_then(Value::as_str) {
                        s.push_str(t);
                    }
                }
            }
        }
        if !s.is_empty() {
            return s;
        }
    }
    String::new()
}

struct ConsoleReq {
    url: String,
    fallback_url: Option<String>,
    headers: reqwest::header::HeaderMap,
    body: Value,
    proxy_url: String,
    api_key: String,
    meta: Map<String, Value>,
}

async fn send_console_request(req: ConsoleReq) -> Result<Value, ConsoleError> {
    let client = channel_http_client(&req.proxy_url, CONSOLE_TIMEOUT)
        .map_err(|e| ConsoleError::new(502, "api_kernel_transport", e))?;

    let send_one = |url: String| {
        let c = client.clone();
        let hdrs = req.headers.clone();
        let payload = req.body.clone();
        let meta = req.meta.clone();
        let api_key = req.api_key.clone();
        async move {
            let resp = c
                .post(&url)
                .headers(hdrs)
                .json(&payload)
                .send()
                .await
                .map_err(|e| {
                    ConsoleError::new(
                        502,
                        "api_kernel_transport",
                        e.to_string().chars().take(300).collect::<String>(),
                    )
                })?;
            let status = resp.status().as_u16();
            let raw_text = hide_key(resp.text().await.unwrap_or_default(), &api_key);
            let parsed = serde_json::from_str::<Value>(&raw_text).ok();
            let is_json = parsed
                .as_ref()
                .is_some_and(|v| v.is_object() || v.is_array());
            let body = if is_json {
                parsed.unwrap()
            } else {
                json!({ "raw": raw_text })
            };
            let ok = (200..300).contains(&status) && is_json;
            let err_msg = if ok {
                String::new()
            } else {
                body.get("error")
                    .and_then(|e| e.get("message"))
                    .or_else(|| body.get("message"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        if !is_json {
                            format!("上游返回非 JSON 响应（HTTP {status}）")
                        } else {
                            format!("上游返回 {status}")
                        }
                    })
                    .chars()
                    .take(500)
                    .collect()
            };
            let mut out = meta;
            out.insert("ok".into(), json!(ok));
            out.insert("status".into(), json!(status));
            out.insert("text".into(), json!(extract_reply_text(&body)));
            out.insert("error".into(), json!(err_msg));
            out.insert("body".into(), body);
            Ok::<Value, ConsoleError>(Value::Object(out))
        }
    };

    let primary = send_one(req.url).await?;
    let p_ok = primary.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let p_status = primary.get("status").and_then(Value::as_u64).unwrap_or(502);
    let p_raw = primary
        .get("body")
        .and_then(|b| b.get("raw"))
        .and_then(Value::as_str)
        .is_some();
    if let Some(fb_url) = req.fallback_url {
        if !p_ok && (p_status == 404 || p_status == 405 || p_raw) {
            let fallback = send_one(fb_url).await?;
            if fallback.get("ok").and_then(Value::as_bool) == Some(true) {
                return Ok(fallback);
            }
            let f_status = fallback
                .get("status")
                .and_then(Value::as_u64)
                .unwrap_or(502);
            let f_raw = fallback
                .get("body")
                .and_then(|b| b.get("raw"))
                .and_then(Value::as_str)
                .is_some();
            if f_status == 404 || f_status == 405 || f_raw {
                let mut merged = primary;
                if let Some(o) = merged.as_object_mut() {
                    o.insert(
                        "error".into(),
                        json!(format!(
                            "原生 Gemini 端点（/v1beta 与 /v1）均未返回有效响应（HTTP {p_status} / {f_status}），请检查反代是否转发 /v1beta/ 或升级上游网关"
                        )),
                    );
                }
                return Ok(merged);
            }
            return Ok(fallback);
        }
    }
    Ok(primary)
}

#[allow(clippy::too_many_arguments)]
fn build_console_request(
    scheduled: bool,
    model: &str,
    requested_model: &str,
    message: &str,
    max_tokens: i64,
    protocol: &str,
    api_key: &str,
    explicit_scheme: Option<&str>,
    base_url: &str,
    proxy_url: String,
    extra_headers: &Map<String, Value>,
    endpoint_id: Option<&str>,
    endpoint_name: Option<&str>,
    key_id: Option<&str>,
) -> Result<ConsoleReq, ConsoleError> {
    if model.is_empty() {
        return Err(ConsoleError::new(400, "model_required", "先填模型"));
    }
    if message.is_empty() {
        return Err(ConsoleError::new(400, "message_required", "先填消息"));
    }
    if message.chars().count() > MAX_MESSAGE_CHARS {
        return Err(ConsoleError::new(400, "message_too_long", "消息过长"));
    }
    if !(1..=8192).contains(&max_tokens) {
        return Err(ConsoleError::new(
            400,
            "invalid_max_tokens",
            "max_tokens 需要 1 到 8192 的整数",
        ));
    }
    if !matches!(protocol, "anthropic" | "openai" | "gemini") {
        return Err(ConsoleError::new(
            400,
            "invalid_protocol",
            "不支持的 API 协议",
        ));
    }
    if api_key.is_empty() {
        return Err(ConsoleError::new(400, "api_key_required", "先填 API key"));
    }
    let norm_scheme = normalize_auth_scheme(explicit_scheme);
    let scheme = match protocol {
        "openai" => "authorization_bearer",
        "gemini" => norm_scheme.unwrap_or("x_goog_api_key"),
        _ => {
            if norm_scheme == Some("authorization_bearer") {
                "authorization_bearer"
            } else {
                "x_api_key"
            }
        }
    };
    let trimmed_base = trim_base_url(if base_url.trim().is_empty() {
        match protocol {
            "openai" => OPENAI_OFFICIAL_URL,
            "gemini" => GEMINI_OFFICIAL_URL,
            _ => CLAUDE_OFFICIAL_URL,
        }
    } else {
        base_url
    });
    if !is_http_url(&trimmed_base) {
        return Err(ConsoleError::new(
            400,
            "invalid_base_url",
            "地址必须是 http 或 https",
        ));
    }

    let mut headers = build_upstream_auth_headers(protocol, api_key, extra_headers, Some(scheme));
    headers.insert(
        reqwest::header::CONTENT_TYPE,
        reqwest::header::HeaderValue::from_static("application/json"),
    );
    headers.insert(
        reqwest::header::ACCEPT,
        reqwest::header::HeaderValue::from_static("application/json"),
    );

    let clean_gem_model = model
        .trim()
        .strip_prefix("models/")
        .or_else(|| model.trim().strip_prefix("MODELS/"))
        .unwrap_or(model.trim());
    let enc_gem: String =
        url::form_urlencoded::byte_serialize(clean_gem_model.as_bytes()).collect();
    let (url, fallback_url, body) = match protocol {
        "openai" => (
            format!("{trimmed_base}/v1/responses"),
            None,
            json!({
                "model": model,
                "max_output_tokens": max_tokens,
                "input": message,
                "stream": false,
            }),
        ),
        "gemini" => (
            format!("{trimmed_base}/v1beta/models/{enc_gem}:generateContent"),
            Some(format!(
                "{trimmed_base}/v1/models/{enc_gem}:generateContent"
            )),
            json!({
                "contents": [{ "role": "user", "parts": [{ "text": message }] }],
                "generationConfig": { "maxOutputTokens": max_tokens },
            }),
        ),
        _ => (
            format!("{trimmed_base}/v1/messages?beta=true"),
            None,
            json!({
                "model": model,
                "max_tokens": max_tokens,
                "messages": [{ "role": "user", "content": message }],
            }),
        ),
    };

    let mut meta = Map::new();
    meta.insert(
        "mode".into(),
        json!(if scheduled { "scheduled" } else { "direct" }),
    );
    meta.insert("protocol".into(), json!(protocol));
    meta.insert("auth_scheme".into(), json!(scheme));
    meta.insert("endpoint_id".into(), json!(endpoint_id));
    meta.insert("endpoint_name".into(), json!(endpoint_name));
    meta.insert("key_id".into(), json!(key_id));
    meta.insert("requested_model".into(), json!(requested_model));
    meta.insert("upstream_model".into(), json!(model));
    meta.insert("proxy".into(), json!(!proxy_url.is_empty()));

    Ok(ConsoleReq {
        url,
        fallback_url,
        headers,
        body,
        proxy_url,
        api_key: api_key.to_owned(),
        meta,
    })
}

/// `POST /api/panel/api/messages` and `POST /api/panel/anthropic/messages`
async fn console_messages(Extension(cp): Extension<Arc<CpRoutesState>>, body: Body) -> Response {
    let input = read_json_body_or_empty(body, 64 * 1024).await;
    match run_anthropic_console(&cp, &input).await {
        Ok(data) => panel_json(StatusCode::OK, &json!({ "ok": true, "data": data })),
        Err(e) => {
            let status = if e.status > 0 && e.status < 600 {
                StatusCode::from_u16(e.status).unwrap_or(StatusCode::BAD_REQUEST)
            } else {
                StatusCode::BAD_REQUEST
            };
            panel_json(
                status,
                &json!({ "ok": false, "error": { "message": e.message, "code": e.code } }),
            )
        }
    }
}

async fn run_anthropic_console(cp: &CpRoutesState, input: &Value) -> Result<Value, ConsoleError> {
    let message = input
        .get("message")
        .or_else(|| input.get("prompt"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let max_tokens = match input.get("max_tokens").or_else(|| input.get("maxTokens")) {
        None | Some(Value::Null) => 256,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(-1),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(-1),
        _ => -1,
    };

    if input.get("mode").and_then(Value::as_str) == Some("scheduled") {
        let req_model = input
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let endpoints = cp
            .vm2_store
            .api_endpoints()
            .list_hydrated()
            .await
            .map_err(|_| ConsoleError::new(503, "scheduler_unavailable", "API 调度不可用"))?;
        let (ep, key, upstream_model) = pick_scheduled_endpoint(&endpoints, req_model)?;
        let proxy_url = channel_proxy_url(&cp.vm2_store, &key.proxy_id, &key.proxy_url)
            .await
            .map_err(|(st, code, msg)| ConsoleError::new(st.as_u16(), code, msg))?;
        let req = build_console_request(
            true,
            &upstream_model,
            req_model,
            message,
            max_tokens,
            &ep.protocol,
            &key.api_key,
            Some(endpoint_auth_scheme(&ep)),
            &ep.base_url,
            proxy_url,
            &ep.headers,
            Some(&ep.id),
            Some(&ep.name),
            Some(&key.id),
        )?;
        return send_console_request(req).await;
    }

    let extra_headers = validate_custom_headers(input.get("headers"))?;
    let input_model = input
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let is_keys_array = input.get("keys").is_some_and(Value::is_array);
    let listed: Vec<Value> = match input.get("keys").and_then(Value::as_array) {
        Some(arr) => arr.clone(),
        None => vec![input.clone()],
    };

    struct DirectKeyItem {
        row: usize,
        label: String,
        api_key: String,
        proxy_id: String,
        proxy_url: String,
        base_url: String,
        auth_scheme: String,
        protocol: String,
    }

    let mut keys = Vec::new();
    for (row_idx, item) in listed.iter().enumerate() {
        let src_obj = item.as_object();
        let saved = match src_obj
            .and_then(|o| o.get("key_id").or_else(|| o.get("keyId")))
            .and_then(Value::as_str)
        {
            Some(kid) => find_saved_endpoint_key(cp, kid)
                .await
                .map_err(|_| ConsoleError::new(503, "endpoint_lookup_failed", "读取密钥失败"))?,
            None => None,
        };
        let api_key = match item {
            Value::String(s) => s.trim().to_owned(),
            Value::Object(o) => o
                .get("api_key")
                .or_else(|| o.get("apiKey"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| saved.as_ref().map(|s| s.api_key.clone()))
                .unwrap_or_default(),
            _ => String::new(),
        };
        if api_key.is_empty() {
            continue;
        }
        let pick_field = |snake: &str, camel: &str, fallback: &str| -> String {
            if let Some(o) = src_obj {
                if let Some(v) = o.get(snake) {
                    return v.as_str().unwrap_or("").trim().to_owned();
                }
                if let Some(v) = o.get(camel) {
                    return v.as_str().unwrap_or("").trim().to_owned();
                }
            }
            fallback.trim().to_owned()
        };
        let raw_label = src_obj
            .and_then(|o| o.get("label"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let label: String = if raw_label.is_empty() {
            format!("key {}", keys.len() + 1)
        } else {
            raw_label.chars().take(40).collect()
        };
        let default_proto = saved
            .as_ref()
            .map(|s| s.protocol.as_str())
            .or_else(|| input.get("protocol").and_then(Value::as_str))
            .unwrap_or("anthropic");
        // An explicit proxy choice in the request replaces the saved one, address included.
        let names_proxy =
            src_obj.is_some_and(|o| o.contains_key("proxy_id") || o.contains_key("proxyId"));
        keys.push(DirectKeyItem {
            row: row_idx,
            label,
            api_key,
            proxy_url: saved
                .as_ref()
                .filter(|_| !names_proxy)
                .map(|s| s.proxy_url.clone())
                .unwrap_or_default(),
            proxy_id: pick_field(
                "proxy_id",
                "proxyId",
                saved.as_ref().map(|s| s.proxy_id.as_str()).unwrap_or(""),
            ),
            base_url: pick_field(
                "base_url",
                "baseUrl",
                saved
                    .as_ref()
                    .map(|s| s.base_url.as_str())
                    .or_else(|| {
                        input
                            .get("base_url")
                            .or_else(|| input.get("baseUrl"))
                            .and_then(Value::as_str)
                    })
                    .unwrap_or(""),
            ),
            auth_scheme: pick_field(
                "auth_scheme",
                "authScheme",
                saved
                    .as_ref()
                    .map(|s| s.auth_scheme.as_str())
                    .or_else(|| {
                        input
                            .get("auth_scheme")
                            .or_else(|| input.get("authScheme"))
                            .and_then(Value::as_str)
                    })
                    .unwrap_or(""),
            ),
            protocol: pick_field("protocol", "protocol", default_proto),
        });
    }
    if keys.is_empty() {
        return Err(ConsoleError::new(400, "api_key_required", "先填 API key"));
    }
    if keys.len() > MAX_KEYS {
        return Err(ConsoleError::new(
            400,
            "too_many_keys",
            format!("一次最多 {MAX_KEYS} 把 key"),
        ));
    }
    let key_index = input.get("key_index").and_then(|v| {
        v.as_u64()
            .map(|n| n as usize)
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<usize>().ok()))
    });
    let selected: Vec<&DirectKeyItem> = match key_index {
        Some(idx) => keys.iter().filter(|k| k.row == idx).collect(),
        None => keys.iter().collect(),
    };
    if selected.is_empty() {
        return Err(ConsoleError::new(
            400,
            "key_not_found",
            "要测试的 key 不存在",
        ));
    }

    let mut items = Vec::with_capacity(selected.len());
    for k in selected {
        let proxy_res = channel_proxy_url(&cp.vm2_store, &k.proxy_id, &k.proxy_url).await;
        let run_res = match proxy_res {
            Ok(proxy_url) => {
                match build_console_request(
                    false,
                    input_model,
                    input_model,
                    message,
                    max_tokens,
                    &k.protocol,
                    &k.api_key,
                    (!k.auth_scheme.is_empty()).then_some(k.auth_scheme.as_str()),
                    &k.base_url,
                    proxy_url,
                    &extra_headers,
                    None,
                    None,
                    None,
                ) {
                    Ok(req) => send_console_request(req).await,
                    Err(e) => Err(e),
                }
            }
            Err((st, code, msg)) => Err(ConsoleError::new(st.as_u16(), code, msg)),
        };
        match run_res {
            Ok(mut val) => {
                if let Some(o) = val.as_object_mut() {
                    o.insert("label".into(), json!(k.label));
                    o.insert("row".into(), json!(k.row));
                    o.insert("key_id".into(), Value::Null);
                }
                items.push(val);
            }
            Err(e) => {
                let st = if e.status > 0 && e.status < 600 {
                    e.status
                } else {
                    502
                };
                items.push(json!({
                    "label": k.label,
                    "row": k.row,
                    "ok": false,
                    "status": st,
                    "text": "",
                    "error": e.message.chars().take(300).collect::<String>(),
                    "proxy": !k.proxy_id.is_empty() || !k.proxy_url.is_empty(),
                    "key_id": Value::Null,
                }));
            }
        }
    }

    if items.len() == 1 && key_index.is_none() && !is_keys_array {
        return Ok(items.into_iter().next().unwrap());
    }
    let ready = items
        .iter()
        .filter(|i| i.get("ok").and_then(Value::as_bool) == Some(true))
        .count();
    let status = items
        .iter()
        .find(|i| i.get("ok").and_then(Value::as_bool) != Some(true))
        .or_else(|| items.first())
        .and_then(|i| i.get("status").and_then(Value::as_u64))
        .unwrap_or(200);
    let summary_text = items
        .iter()
        .map(|i| {
            let lbl = i.get("label").and_then(Value::as_str).unwrap_or("");
            if i.get("ok").and_then(Value::as_bool) == Some(true) {
                let t = i
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("可用");
                format!("{lbl}: {t}")
            } else {
                let e = i.get("error").and_then(Value::as_str).unwrap_or("");
                format!("{lbl}: {e}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let err_summary = if ready == items.len() {
        String::new()
    } else {
        format!("{}/{} 把 key 不可用", items.len() - ready, items.len())
    };
    Ok(json!({
        "ok": ready == items.len(),
        "status": status,
        "text": summary_text,
        "error": err_summary,
        "mode": "direct",
        "items": items,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cp_routes::integration_v1::tests::{dispatch_store, test_pg_url};

    #[tokio::test]
    async fn max_concurrency_accepts_only_integers_in_range() {
        assert_eq!(parse_max_concurrency(&json!({})).unwrap(), None);
        for ok in [1, 2, 20, 1024] {
            let body = json!({ "max_concurrency": ok });
            assert_eq!(parse_max_concurrency(&body).unwrap(), Some(ok));
        }
        for bad in [
            json!(0),
            json!(-1),
            json!(1025),
            json!(i64::MAX),
            json!(2.5),
            json!("5"),
            json!(true),
            Value::Null,
        ] {
            let res = parse_max_concurrency(&json!({ "max_concurrency": bad })).unwrap_err();
            assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{bad}");
            let bytes = axum::body::to_bytes(res.into_body(), 4096).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["error"]["code"], "invalid_max_concurrency", "{bad}");
        }
    }

    #[test]
    fn channel_key_view_hides_proxy_credentials() {
        for (raw, want) in [
            ("http://u:p@h:1", "http://h:1"),
            ("socks5://u:p/w@h:1/x?y", "socks5://h:1"),
            ("u:p@h:1", "h:1"),
            ("http://h:1", "http://h:1"),
            ("", ""),
        ] {
            assert_eq!(redact_proxy_url(raw), want);
        }
        let echoed = "Incorrect API key provided: sk-fake-12345".to_owned();
        assert_eq!(
            hide_key(echoed, "sk-fake-12345"),
            "Incorrect API key provided: ••••"
        );
    }

    /// Create, read, update and an update that leaves the field alone, over a migrated schema.
    #[tokio::test]
    async fn max_concurrency_round_trips_through_the_store_and_public_view() {
        let Some(url) = test_pg_url() else { return };
        let (store, pool, cleanup) = dispatch_store(&url, "ep_cap").await;
        pool.get()
            .await
            .unwrap()
            .batch_execute(
                "INSERT INTO api_endpoints (id, name, base_url) VALUES ('ep_old', 'old', 'http://a.test')",
            )
            .await
            .unwrap();
        let repo = store.api_endpoints();
        let old = repo.get_hydrated("ep_old").await.unwrap().unwrap();
        assert_eq!(public_endpoint_view(&old, false)["max_concurrency"], 20);

        let mut rec = ApiEndpointRecord {
            id: "ep_new".into(),
            max_concurrency: 7,
            ..old
        };
        let created = repo.insert_endpoint(&rec).await.unwrap();
        assert_eq!(created.value().max_concurrency, 7);
        rec.max_concurrency = 9;
        let _ = repo.update_endpoint(&rec).await.unwrap();
        let mut saved = repo.get_hydrated("ep_new").await.unwrap().unwrap();
        assert_eq!(public_endpoint_view(&saved, false)["max_concurrency"], 9);
        saved.name = "renamed".into();
        let _ = repo.update_endpoint(&saved).await.unwrap();
        let caps: Vec<(String, i32)> = repo
            .list_hydrated()
            .await
            .unwrap()
            .into_iter()
            .map(|e| (e.name, e.max_concurrency))
            .collect();
        assert!(caps.contains(&("renamed".into(), 9)), "{caps:?}");
        assert!(caps.contains(&("old".into(), 20)), "{caps:?}");
        cleanup.await;
    }

    /// Panel tests and model fetches must reach the same verdict as real requests.
    #[tokio::test]
    async fn key_proxy_writes_and_lookups_follow_the_request_rule() {
        let Some(url) = test_pg_url() else { return };
        let (store, pool, cleanup) = dispatch_store(&url, "ep_key_proxy").await;
        pool.get()
            .await
            .unwrap()
            .batch_execute(
                "INSERT INTO proxies (id, protocol, host, port, username, password, status, enabled, deleted_at) VALUES
                    ('px-a', 'http', '10.0.0.1', 8001, 'user', 'secret', 'dead', 1, NULL),
                    ('px-off', 'http', '10.0.0.2', 8002, NULL, NULL, 'healthy', 0, NULL),
                    ('px-soft', 'http', '10.0.0.3', 8003, NULL, NULL, 'healthy', 1, '2026-12-01T00:00:00Z'),
                    ('px-local', 'local', 'local', 0, NULL, NULL, 'healthy', 1, NULL)
                 ON CONFLICT (id) DO NOTHING;
                 INSERT INTO api_endpoints (id, name, base_url) VALUES ('ep_1', 'one', 'http://a.test');
                 INSERT INTO api_endpoint_keys (id, endpoint_id, api_key, proxy_url, proxy_id, created_at)
                 VALUES ('ek_1', 'ep_1', 'sk-fake-1', 'http://user:secret@10.0.0.9:9', 'px-a', '01');",
            )
            .await
            .unwrap();

        let a = "http://user:secret@10.0.0.1:8001";
        for (id, custom, want) in [
            ("px-a", "http://10.0.0.9:9", Ok(a)),
            ("px-local", "", Ok("")),
            ("", "http://10.0.0.9:9", Ok("http://10.0.0.9:9")),
            ("", "", Ok("")),
            ("px-off", "", Err("proxy_disabled")),
            ("px-soft", "", Err("proxy_not_found")),
            ("px-gone", "http://10.0.0.9:9", Err("proxy_not_found")),
        ] {
            let got = channel_proxy_url(&store, id, custom).await;
            let got = got
                .as_deref()
                .map(|u| u.trim_end_matches('/'))
                .map_err(|e| e.1);
            assert_eq!(got, want, "{id:?} {custom:?}");
        }

        let some = |id: &str, url: &str| (Some(id.to_owned()), Some(url.to_owned()));
        for (body, want) in [
            (json!({ "disabled": true }), (None, None)),
            (
                json!({ "proxy_id": "px-a" }),
                some("px-a", &format!("{a}/")),
            ),
            (json!({ "proxy_id": "" }), some("", "")),
            (json!({ "proxy_id": null }), some("", "")),
            (json!({ "proxy_url": "http://h:1" }), some("", "http://h:1")),
        ] {
            let got = key_proxy_from_body(&store, &body).await.unwrap();
            assert_eq!(got, want, "{body}");
        }
        assert!(
            key_proxy_from_body(&store, &json!({ "proxy_id": "px-gone" }))
                .await
                .is_err()
        );

        let mut ep = store
            .api_endpoints()
            .get_hydrated("ep_1")
            .await
            .unwrap()
            .unwrap();
        let view = public_endpoint_view(&ep, true);
        assert_eq!(view["api_key_entries"][0]["proxy_url"], "http://10.0.0.9:9");
        ep.models = parse_models_input(
            &ep.id,
            &[
                json!({"name":"custom", "alias":"deepseek-chat"}),
                json!({"name":"unknown"}),
            ],
        );
        let prices = gateway_upstream::PriceCatalog::new();
        prices.update_from_settings_json(
            Some(&json!({"openai/deepseek-chat":{"input":1,"output":2,"cache_read":0.1}})),
            None,
        );
        let models = |ep: &ApiEndpointRecord| {
            model_view(ep, "2026-12-26T00:00:00Z", |id| {
                let hit = prices.resolve_price(id, 0)?;
                Some(
                    json!({"id":hit.id, "platform":hit.platform, "source":hit.source, "price":hit.price}),
                )
            })
        };
        let result = models(&ep);
        assert_eq!(result["available"], true);
        assert_eq!(result["models"][0]["pricing"]["effective"]["output"], 2.0);
        assert_eq!(result["models"][0]["pricing"]["source"], "override");
        assert!(result["models"][1]["pricing"].is_null());
        ep.prefix = "relay".into();
        let prefixed = models(&ep);
        assert_eq!(
            prefixed["models"][0]["pricing"],
            result["models"][0]["pricing"]
        );
        assert_eq!(prefixed["models"][0]["pricing"]["id"], "deepseek-chat");
        assert!(prefixed["models"][1]["pricing"].is_null());
        for key in ["api_key_entries", "headers", "base_url", "supplier"] {
            assert!(result.get(key).is_none());
        }
        ep.api_key_entries[0].cooldown_until = Some("2026-12-27T00:00:00Z".into());
        assert_eq!(models(&ep)["available"], false);
        ep.disable_cooling = true;
        assert_eq!(models(&ep)["available"], true);
        ep.disabled = true;
        assert_eq!(models(&ep)["available"], false);
        cleanup.await;
    }
}
