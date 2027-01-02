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

mod console;
mod models;
mod mutations;

use console::{build_console_request, pick_scheduled_endpoint, send_console_request};
use models::{fetch_models_for_endpoint, fetch_upstream_models};
use mutations::{
    add_endpoint_key, create_endpoint, delete_endpoint, delete_endpoint_key, update_endpoint,
    update_endpoint_key,
};

pub const CLAUDE_OFFICIAL_URL: &str = "https://api.anthropic.com";
pub const OPENAI_OFFICIAL_URL: &str = "https://api.openai.com";
pub const GEMINI_OFFICIAL_URL: &str = "https://generativelanguage.googleapis.com";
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

fn redact_proxy_url(raw: &str) -> String {
    let raw = raw.trim();
    let (scheme, rest) = raw.split_once("://").map_or(("", raw), |(s, r)| (s, r));
    // Cut at the last '@' first so an unescaped '/' in a password does not truncate host parsing.
    let host = rest.rsplit_once('@').map_or(rest, |(_, h)| h);
    let host = host.split(['/', '?', '#']).next().unwrap_or("");
    if scheme.is_empty() {
        host.to_owned()
    } else {
        format!("{scheme}://{host}")
    }
}

pub(crate) type ProxyError = (StatusCode, &'static str, &'static str);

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

/// Always write `proxy_id` and `proxy_url` together so an old URL never outlives its proxy.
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

/// Direct ignores `HTTP_PROXY`, matching the gateway.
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

/// Some upstreams repeat the key in their error; it must not reach the panel or the logs.
fn hide_key(text: String, key: &str) -> String {
    if key.len() >= 8 && text.contains(key) {
        text.replace(key, "••••")
    } else {
        text
    }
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

// Keep /models view narrow: never expose credentials, headers, upstream URLs, or supplier info.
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
mod tests;
