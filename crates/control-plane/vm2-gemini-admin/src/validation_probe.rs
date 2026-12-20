//! Container-side fallback probe for recovering 403 `validation_url` / `appeal_url` from
//! Cloud Code Assist (`v1internal`) through the environment's bound proxy.
//!
//! Used by [`crate::panel::GeminiPanel`] when the host daemon lacks `/resolve-validation-url`
//! (e.g. after a container-only control-plane upgrade) or returns no action URL.
//! Fail-closed: never issues a direct upstream connection if the bound proxy URL is missing
//! or invalid.

use crate::prefs::{safe_google_appeal_url, safe_google_validation_url};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use regex::Regex;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue, USER_AGENT};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::LazyLock;
use std::time::Duration;

const CODE_ASSIST_DAILY: &str = "https://daily-cloudcode-pa.googleapis.com/v1internal:";
const CODE_ASSIST_SANDBOX: &str = "https://daily-cloudcode-pa.sandbox.googleapis.com/v1internal:";
const CODE_ASSIST_PROD: &str = "https://cloudcode-pa.googleapis.com/v1internal:";
const OAUTH_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

const ANTIGRAVITY_VERSION: &str = "2.34.0";
const ANTIGRAVITY_HUB_CL: &str = "1026637980";
const ANTIGRAVITY_API_CLIENT: &str = "gl-node/22.21.1";
const MAX_PROBE_BODY_BYTES: usize = 65_536;
const TOKEN_REFRESH_SKEW_MS: i64 = 30_000;

const CONSUMER_DEFAULT_CLIENT_ID: &str =
    "1071006060591-tmhssin2h21lcre235vtolojh4g403ep.apps.googleusercontent.com";
const CLOUD_DEFAULT_CLIENT_ID: &str =
    "884354919052-36trc1jjb3tguiac32ov6cod268c5blh.apps.googleusercontent.com";
const ENTERPRISE_DEFAULT_CLIENT_ID: &str =
    "1098991175725-mdu1oe5cbbe1ckggsebobh94toiap657.apps.googleusercontent.com";

static MODEL_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9._-]{0,99}$").expect("model regex"));
static ACCESS_TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9._~+/-]{1,4096}={0,2}$").expect("access token regex"));
static REFRESH_TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^1//[0-9A-Za-z._~+/-]{6,2048}$").expect("refresh token regex"));
static NON_TEXT_MODEL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:image|imagen|tts|embedding|embed|banana|veo|audio|live|tab_)")
        .expect("non-text regex")
});
static BARE_CODENAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^gemini-(?:4-(?:hydrogen|neon|argon|carbon|helium)|helium)$")
        .expect("bare codename regex")
});
static NUM_PLACEHOLDER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"M[0-9]+").expect("num placeholder regex"));
static PROXY_EDGE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)<html|<!doctype|uberproxy|&uuml;berproxy|überproxy|cloudflare|cf-ray|just a moment",
    )
    .expect("proxy edge regex")
});
static ACTION_URL_TEXT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"https://(?:accounts\.google\.com|support\.google\.com|forms\.gle)/(?:\\u00[0-9a-fA-F]{2}|\\/|[^\s"'<>\\])+"#)
        .expect("action url regex")
});
static SAFE_REASON_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Z][A-Z0-9_]{1,63}$").expect("upstream reason regex"));

/// Configuration for the container-side Cloud Code Assist validation URL probe.
#[derive(Clone, Debug)]
pub struct ValidationProbeConfig {
    pub code_assist_bases: Vec<String>,
    pub oauth_token_url: String,
    pub allow_http_for_test: bool,
    pub test_resolve_overrides: Vec<(String, std::net::SocketAddr)>,
}

impl Default for ValidationProbeConfig {
    fn default() -> Self {
        Self {
            code_assist_bases: vec![
                CODE_ASSIST_DAILY.to_owned(),
                CODE_ASSIST_SANDBOX.to_owned(),
                CODE_ASSIST_PROD.to_owned(),
            ],
            oauth_token_url: OAUTH_TOKEN_URL.to_owned(),
            allow_http_for_test: false,
            test_resolve_overrides: Vec::new(),
        }
    }
}

impl ValidationProbeConfig {
    /// Creates a test configuration allowing local HTTP mock upstream endpoints.
    pub fn for_test(code_assist_bases: Vec<String>, oauth_token_url: impl Into<String>) -> Self {
        Self {
            code_assist_bases,
            oauth_token_url: oauth_token_url.into(),
            allow_http_for_test: true,
            test_resolve_overrides: Vec::new(),
        }
    }

    /// Binds a synthetic hostname (e.g. `proxy.example`) to a local test socket address.
    pub fn with_test_resolve(
        mut self,
        host: impl Into<String>,
        addr: std::net::SocketAddr,
    ) -> Self {
        self.test_resolve_overrides.push((host.into(), addr));
        self
    }
}

/// Extracted and sanitized recovery URLs from Cloud Code Assist.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolvedUrls {
    pub validation_url: Option<String>,
    pub appeal_url: Option<String>,
    pub upstream_reason: Option<String>,
}

impl ResolvedUrls {
    pub fn is_empty(&self) -> bool {
        self.validation_url.is_none() && self.appeal_url.is_none()
    }
}

/// In-memory per-environment cache entry kept by `GeminiPanel`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CachedActionUrls {
    pub run_id: Option<String>,
    pub email: Option<String>,
    pub validation_url: Option<String>,
    pub appeal_url: Option<String>,
    pub last_empty_attempt_ms: Option<i64>,
}

/// Normalizes a bound proxy URL fail-closed: only `socks5`, `socks5h`, `http`, and `https`
/// with a non-empty host, valid port (optional for http/https), and no whitespace/query/fragment.
/// Rewrites `socks5://` to `socks5h://` so DNS resolves on the proxy side.
pub fn normalize_strict_proxy_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 4096
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    if !matches!(scheme.as_str(), "socks5h" | "socks5" | "http" | "https") {
        return None;
    }
    if parsed.host_str().is_none_or(str::is_empty)
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    if parsed.port().is_none() && !matches!(scheme.as_str(), "http" | "https") {
        return None;
    }
    if scheme == "socks5" {
        let rest = trimmed
            .get("socks5://".len()..)
            .filter(|_| trimmed[..9].eq_ignore_ascii_case("socks5://"))?;
        return Some(format!("socks5h://{rest}"));
    }
    Some(trimmed.to_owned())
}

fn build_bound_proxy_client(
    cfg: &ValidationProbeConfig,
    proxy_url: &str,
) -> Option<reqwest::Client> {
    let strict_proxy = normalize_strict_proxy_url(proxy_url)?;
    let proxy = reqwest::Proxy::all(&strict_proxy).ok()?;
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(6))
        .timeout(Duration::from_secs(8))
        .proxy(proxy);
    if cfg.allow_http_for_test {
        for (host, addr) in &cfg.test_resolve_overrides {
            builder = builder.resolve(host, *addr);
        }
    }
    builder.build().ok()
}

fn endpoint_scheme_allowed(cfg: &ValidationProbeConfig, url: &str) -> bool {
    if url.starts_with("https://") {
        return true;
    }
    cfg.allow_http_for_test && url.starts_with("http://")
}

fn build_hub_user_agent(platform: Option<&str>) -> String {
    let os_type = match platform
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("win" | "win32" | "windows" | "windows_amd64") => "windows",
        _ => "linux",
    };
    format!(
        "antigravity/hub/{ANTIGRAVITY_VERSION} (aidev_client; os_type={os_type}; arch=amd64; cl={ANTIGRAVITY_HUB_CL})"
    )
}

fn code_assist_headers(access_token: &str, hub_ua: &str) -> Option<HeaderMap> {
    let mut headers = HeaderMap::new();
    let auth_val = HeaderValue::from_str(&format!("Bearer {access_token}")).ok()?;
    let ua_val = HeaderValue::from_str(hub_ua).ok()?;
    headers.insert(AUTHORIZATION, auth_val);
    headers.insert(USER_AGENT, ua_val);
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if hub_ua.contains("google-api-nodejs-client/") {
        headers.insert(
            "x-goog-api-client",
            HeaderValue::from_static(ANTIGRAVITY_API_CLIENT),
        );
    }
    Some(headers)
}

#[derive(Default)]
struct ParsedTokenMeta {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_at_ms: Option<i64>,
    project_id: Option<String>,
    email: Option<String>,
    oauth_client_id: Option<String>,
    oauth_client_key: Option<String>,
    auth_method: Option<String>,
    wif_provider: Option<String>,
    is_gcp_tos: Option<bool>,
}

fn clean_nonempty_str(v: Option<&Value>, max_len: usize) -> Option<String> {
    let s = v.and_then(Value::as_str)?.trim();
    if s.is_empty() {
        return None;
    }
    Some(crate::jsv::slice16(s, max_len))
}

fn decode_email_from_id_token(id_token: &str) -> Option<String> {
    let payload_b64 = id_token.split('.').nth(1)?;
    if payload_b64.is_empty() {
        return None;
    }
    let decoded = URL_SAFE_NO_PAD.decode(payload_b64).ok()?;
    let claims: Value = serde_json::from_slice(&decoded).ok()?;
    let email = claims.get("email").and_then(Value::as_str)?.trim();
    if email.is_empty() || email.len() > 254 || !email.contains('@') {
        return None;
    }
    Some(email.to_owned())
}

fn parse_expiry_ms(v: Option<&Value>) -> Option<i64> {
    let val = v?;
    if let Some(n) = val.as_f64().filter(|f| f.is_finite() && *f > 0.0) {
        return Some(if n >= 10_000_000_000.0 {
            n as i64
        } else {
            (n * 1000.0) as i64
        });
    }
    let raw = val.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    crate::jsv::date_parse(raw).map(|ms| ms as i64)
}

fn extract_token_meta(credential_reply: &Value, env: &Value) -> ParsedTokenMeta {
    let cred = credential_reply
        .get("credential")
        .filter(|v| v.is_object())
        .unwrap_or(credential_reply);
    let token_obj = cred.get("token").filter(|v| v.is_object()).unwrap_or(cred);
    let acc = env.get("account");

    let access_token = clean_nonempty_str(
        token_obj
            .get("access_token")
            .or_else(|| token_obj.get("accessToken"))
            .or_else(|| cred.get("access_token"))
            .or_else(|| cred.get("accessToken")),
        4096,
    )
    .filter(|t| ACCESS_TOKEN_RE.is_match(t));

    let refresh_token = clean_nonempty_str(
        token_obj
            .get("refresh_token")
            .or_else(|| token_obj.get("refreshToken"))
            .or_else(|| cred.get("refresh_token"))
            .or_else(|| cred.get("refreshToken")),
        2060,
    )
    .filter(|rt| REFRESH_TOKEN_RE.is_match(rt));

    let expires_at_ms = parse_expiry_ms(
        token_obj
            .get("expiry")
            .or_else(|| token_obj.get("expires_at"))
            .or_else(|| token_obj.get("expiresAt"))
            .or_else(|| cred.get("expiry"))
            .or_else(|| cred.get("expires_at"))
            .or_else(|| acc.and_then(|a| a.get("expires_at"))),
    );

    let project_id = clean_nonempty_str(
        cred.get("project_id")
            .or_else(|| acc.and_then(|a| a.get("project_id"))),
        128,
    );

    let id_token_email = token_obj
        .get("id_token")
        .or_else(|| cred.get("id_token"))
        .and_then(Value::as_str)
        .and_then(decode_email_from_id_token);

    let email = clean_nonempty_str(
        cred.get("email")
            .or_else(|| cred.get("principal_email"))
            .or_else(|| cred.get("id_token_email"))
            .or_else(|| acc.and_then(|a| a.get("email")))
            .or_else(|| acc.and_then(|a| a.get("principal_email"))),
        254,
    )
    .or(id_token_email);

    let oauth_client_id = clean_nonempty_str(
        cred.get("oauth_client_id")
            .or_else(|| cred.get("client_id"))
            .or_else(|| acc.and_then(|a| a.get("oauth_client_id"))),
        256,
    );
    let oauth_client_key = clean_nonempty_str(cred.get("oauth_client_key"), 64);
    let auth_method = clean_nonempty_str(cred.get("auth_method"), 64);
    let wif_provider = clean_nonempty_str(cred.get("wif_provider"), 512);
    let is_gcp_tos = cred.get("is_gcp_tos").and_then(Value::as_bool);

    ParsedTokenMeta {
        access_token,
        refresh_token,
        expires_at_ms,
        project_id,
        email,
        oauth_client_id,
        oauth_client_key,
        auth_method,
        wif_provider,
        is_gcp_tos,
    }
}

fn oauth_client_candidates(meta: &ParsedTokenMeta) -> Vec<(String, Option<String>)> {
    let read_env = |key: &str| {
        std::env::var(key)
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    };
    let configured = |id_key: &str, sec_key: &str, default_id: Option<&str>| {
        let id = read_env(id_key).or_else(|| default_id.map(str::to_owned))?;
        Some((id, read_env(sec_key)))
    };

    let consumer = configured(
        "KIN_GEMINI_OAUTH_CONSUMER_CLIENT_ID",
        "KIN_GEMINI_OAUTH_CONSUMER_CLIENT_SECRET",
        Some(CONSUMER_DEFAULT_CLIENT_ID),
    );
    let cloud = configured(
        "KIN_GEMINI_OAUTH_CLOUD_CLIENT_ID",
        "KIN_GEMINI_OAUTH_CLOUD_CLIENT_SECRET",
        Some(CLOUD_DEFAULT_CLIENT_ID),
    );
    let enterprise = configured(
        "KIN_GEMINI_OAUTH_ENTERPRISE_CLIENT_ID",
        "KIN_GEMINI_OAUTH_ENTERPRISE_CLIENT_SECRET",
        Some(ENTERPRISE_DEFAULT_CLIENT_ID),
    );
    let geminicli = configured(
        "KIN_GEMINI_OAUTH_GEMINICLI_CLIENT_ID",
        "KIN_GEMINI_OAUTH_GEMINICLI_CLIENT_SECRET",
        None,
    );

    let key = meta
        .oauth_client_key
        .as_deref()
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let method = meta
        .auth_method
        .as_deref()
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();

    let order: [&Option<(String, Option<String>)>; 4] = if key == "gemini_cli"
        || key == "geminicli"
        || method == "gemini_cli"
        || method == "geminicli"
    {
        [&geminicli, &consumer, &enterprise, &cloud]
    } else if matches!(
        key.as_str(),
        "cloud" | "gcp" | "antigravity_gcp" | "business_licensed_enterprise"
    ) || key.contains("gcp")
        || key.contains("vertex")
        || matches!(method.as_str(), "business_licensed_enterprise" | "gcp")
        || meta.is_gcp_tos == Some(true)
    {
        [&cloud, &enterprise, &consumer, &geminicli]
    } else if matches!(key.as_str(), "antigravity_enterprise" | "enterprise")
        || matches!(method.as_str(), "antigravity_enterprise" | "enterprise")
    {
        [&enterprise, &consumer, &cloud, &geminicli]
    } else {
        [&consumer, &cloud, &enterprise, &geminicli]
    };

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if let Some(hint_id) = meta.oauth_client_id.as_deref() {
        for cand in order.into_iter().flatten() {
            if cand.0 == hint_id && seen.insert(cand.0.clone()) {
                out.push(cand.clone());
                break;
            }
        }
        if seen.insert(hint_id.to_owned()) {
            out.push((hint_id.to_owned(), None));
        }
    }
    for cand in order.into_iter().flatten() {
        if seen.insert(cand.0.clone()) {
            out.push(cand.clone());
        }
    }
    out
}

async fn try_refresh_access_in_memory(
    cfg: &ValidationProbeConfig,
    client: &reqwest::Client,
    meta: &ParsedTokenMeta,
) -> Option<String> {
    if !endpoint_scheme_allowed(cfg, &cfg.oauth_token_url) || meta.wif_provider.is_some() {
        return None;
    }
    let rt = meta.refresh_token.as_deref()?;
    for (client_id, client_secret) in oauth_client_candidates(meta) {
        let mut form = vec![
            ("client_id", client_id.as_str()),
            ("grant_type", "refresh_token"),
            ("refresh_token", rt),
        ];
        if let Some(sec) = client_secret.as_deref() {
            form.push(("client_secret", sec));
        }
        let Ok(resp) = client.post(&cfg.oauth_token_url).form(&form).send().await else {
            continue;
        };
        let status = resp.status().as_u16();
        let Ok(body) = resp.bytes().await else {
            continue;
        };
        let val: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        if status == 200
            && let Some(at) = val.get("access_token").and_then(Value::as_str)
            && ACCESS_TOKEN_RE.is_match(at)
        {
            return Some(at.to_owned());
        }
        let err_code = val.get("error").and_then(Value::as_str).unwrap_or("");
        if matches!(status, 400 | 401 | 403)
            && matches!(
                err_code,
                "unauthorized_client" | "invalid_client" | "invalid_grant"
            )
        {
            continue;
        }
        break;
    }
    None
}

fn unwrap_error_dict(parsed: &Value) -> Option<&Value> {
    if parsed.is_object() {
        return Some(parsed);
    }
    if let Some(arr) = parsed.as_array() {
        if let Some(found) = arr
            .iter()
            .find(|item| item.get("error").is_some_and(Value::is_object))
        {
            return Some(found);
        }
        return arr.iter().find(|item| item.is_object());
    }
    None
}

fn parse_non200_payload(raw_bytes: &[u8]) -> (Value, String) {
    let slice = &raw_bytes[..raw_bytes.len().min(MAX_PROBE_BODY_BYTES)];
    if let Ok(parsed) = serde_json::from_slice::<Value>(slice)
        && let Some(unwrapped) = unwrap_error_dict(&parsed)
    {
        let raw_text = String::from_utf8_lossy(slice).into_owned();
        return (unwrapped.clone(), raw_text);
    }
    let text_val = String::from_utf8_lossy(slice).trim().to_owned();
    if text_val.contains("data:") {
        let mut fallback: Option<Value> = None;
        for line in text_val.lines() {
            let trimmed = line.trim();
            let Some(rest) = trimmed.strip_prefix("data:") else {
                continue;
            };
            let data_str = rest.trim();
            if data_str.is_empty() || data_str == "[DONE]" {
                continue;
            }
            let Ok(parsed) = serde_json::from_str::<Value>(data_str) else {
                continue;
            };
            if let Some(unwrapped) = unwrap_error_dict(&parsed) {
                if unwrapped.get("error").is_some_and(Value::is_object) {
                    return (unwrapped.clone(), text_val);
                }
                if fallback.is_none() {
                    fallback = Some(unwrapped.clone());
                }
            }
        }
        if let Some(fb) = fallback {
            return (fb, text_val);
        }
    }
    (Value::Null, text_val)
}

fn is_proxy_edge_response(status: u16, payload: &Value, raw_text: &str) -> bool {
    if !matches!(status, 401 | 403) {
        return false;
    }
    if payload.get("error").is_some_and(Value::is_object) {
        return false;
    }
    PROXY_EDGE_RE.is_match(raw_text)
}

fn unescape_action_url(raw: &str) -> String {
    raw.replace(r"\u0026", "&")
        .replace(r"\u003d", "=")
        .replace(r"\/", "/")
        .replace(r#"\""#, "\"")
        .trim_end_matches('\\')
        .trim()
        .to_owned()
}

fn extract_action_urls_from_text(raw: &str, out: &mut ResolvedUrls) {
    for mat in ACTION_URL_TEXT_RE.find_iter(raw) {
        let cand = unescape_action_url(mat.as_str());
        let val = Value::String(cand);
        if out.validation_url.is_none()
            && let Some(u) = safe_google_validation_url(Some(&val))
        {
            out.validation_url = Some(u);
            continue;
        }
        if out.appeal_url.is_none()
            && let Some(u) = safe_google_appeal_url(Some(&val))
        {
            out.appeal_url = Some(u);
        }
    }
}

/// Parses Cloud Code Assist 403 response bytes (JSON object, JSON array, SSE `data:`, or raw text)
/// and returns validated `validation_url` / `appeal_url`.
pub fn extract_action_urls_from_bytes(status: u16, raw_bytes: &[u8]) -> ResolvedUrls {
    let mut out = ResolvedUrls::default();
    if status != 403 {
        return out;
    }
    let (payload, raw_text) = parse_non200_payload(raw_bytes);
    if is_proxy_edge_response(status, &payload, &raw_text) {
        return out;
    }

    let err_obj = payload.get("error").filter(|v| v.is_object());
    if let Some(details) = err_obj
        .and_then(|e| e.get("details"))
        .and_then(Value::as_array)
    {
        for item in details {
            if !item.is_object() {
                continue;
            }
            if out.upstream_reason.is_none()
                && let Some(r) = item.get("reason").and_then(Value::as_str).map(str::trim)
            {
                let upper = r.to_ascii_uppercase();
                if SAFE_REASON_RE.is_match(&upper) {
                    out.upstream_reason = Some(upper);
                }
            }
            if let Some(meta) = item.get("metadata").and_then(Value::as_object) {
                for key in [
                    "validation_url",
                    "validationUrl",
                    "verification_url",
                    "verificationUrl",
                    "appeal_url",
                    "appealUrl",
                    "url",
                ] {
                    let v = meta.get(key);
                    if out.validation_url.is_none() {
                        out.validation_url = safe_google_validation_url(v);
                    }
                    if out.appeal_url.is_none() {
                        out.appeal_url = safe_google_appeal_url(v);
                    }
                }
            }
            if let Some(links) = item.get("links").and_then(Value::as_array) {
                for link in links {
                    let v = link.get("url");
                    if out.validation_url.is_none() {
                        out.validation_url = safe_google_validation_url(v);
                    }
                    if out.appeal_url.is_none() {
                        out.appeal_url = safe_google_appeal_url(v);
                    }
                }
            }
        }
    }
    if out.is_empty() {
        if let Some(msg) = err_obj
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
        {
            extract_action_urls_from_text(msg, &mut out);
        }
        if out.is_empty() {
            extract_action_urls_from_text(&raw_text, &mut out);
        }
    }
    if out.validation_url.is_some() && out.upstream_reason.is_none() {
        out.upstream_reason = Some("VALIDATION_REQUIRED".to_owned());
    }
    out
}

fn extract_validation_url_from_load_assist(data: &Value) -> ResolvedUrls {
    let mut out = ResolvedUrls::default();
    if let Some(entries) = data.get("ineligibleTiers").and_then(Value::as_array) {
        for entry in entries {
            if entry.get("reasonCode").and_then(Value::as_str) == Some("VALIDATION_REQUIRED")
                && let Some(u) = safe_google_validation_url(entry.get("validationUrl"))
            {
                out.validation_url = Some(u);
                out.upstream_reason = Some("VALIDATION_REQUIRED".to_owned());
                return out;
            }
        }
    }
    out
}

pub fn select_probe_generation_models(
    available_models: Option<&Value>,
    model_hint: Option<&str>,
) -> Vec<String> {
    let clean_hint = model_hint
        .map(str::trim)
        .map(|s| s.strip_prefix("models/").unwrap_or(s))
        .filter(|s| MODEL_NAME_RE.is_match(s))
        .map(str::to_owned);

    let mut entries: Vec<(String, &Value)> = available_models
        .and_then(|v| v.get("models"))
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .take(128)
                .filter(|(name, info)| {
                    if !MODEL_NAME_RE.is_match(name) || !info.is_object() {
                        return false;
                    }
                    let provider = info
                        .get("modelProvider")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_ascii_uppercase());
                    let is_google = match provider.as_deref() {
                        Some("MODEL_PROVIDER_GOOGLE") => true,
                        Some(_) => false,
                        None => {
                            !name.starts_with("claude-")
                                && !name.starts_with("gpt-")
                                && !name.starts_with("o1")
                                && !name.starts_with("o3")
                                && !name.starts_with("o4")
                        }
                    };
                    is_google && !NON_TEXT_MODEL_RE.is_match(name)
                })
                .map(|(k, v)| (k.clone(), v))
                .collect()
        })
        .unwrap_or_default();

    let available_set: HashSet<String> = entries.iter().map(|(k, _)| k.clone()).collect();
    let total_entries = entries.len();
    entries.sort_by_key(|(name, info)| {
        let lower = name.to_ascii_lowercase();
        let placeholder = info.get("model").and_then(Value::as_str).unwrap_or("");
        let is_alias = !placeholder.is_empty() && !NUM_PLACEHOLDER_RE.is_match(placeholder);
        let recommended_rank = if info.get("recommended").and_then(Value::as_bool) != Some(false) {
            0
        } else {
            1
        };
        let flash_low_rank = if lower.contains("flash") && lower.contains("low") {
            0
        } else {
            1
        };
        let flash_lite_rank = if lower.contains("flash-lite") { 0 } else { 1 };
        let flash_rank = if lower.contains("flash") { 0 } else { 1 };
        let low_rank = if lower.ends_with("-low") { 0 } else { 1 };
        (
            if is_alias && total_entries > 1 { 1 } else { 0 },
            recommended_rank,
            flash_low_rank,
            flash_lite_rank,
            flash_rank,
            low_rank,
            lower,
        )
    });

    let mut candidates = Vec::new();
    let push_unique = |list: &mut Vec<String>, candidate: String| {
        if MODEL_NAME_RE.is_match(&candidate) && !list.contains(&candidate) {
            list.push(candidate);
        }
    };
    for (name, _) in entries.iter().take(2) {
        push_unique(&mut candidates, name.clone());
    }
    if let Some(hint) = &clean_hint {
        if BARE_CODENAME_RE.is_match(hint) {
            let suffixed = format!("{hint}-low");
            if available_set.contains(&suffixed) || entries.is_empty() {
                push_unique(&mut candidates, suffixed);
            }
        }
        if available_set.contains(hint) {
            push_unique(&mut candidates, hint.clone());
        }
    }
    push_unique(&mut candidates, "gemini-3.8-flash-low".to_owned());
    push_unique(&mut candidates, "gemini-3.5-flash-lite".to_owned());
    if let Some(hint) = clean_hint {
        push_unique(&mut candidates, hint);
    }
    candidates.truncate(3);
    candidates
}

fn resolve_oa_user_agent(email: Option<&str>) -> &'static str {
    if let Some(em) = email
        && let Some((_, domain)) = em.rsplit_once('@')
    {
        let lower = domain.to_ascii_lowercase();
        if lower != "gmail.com" && lower != "googlemail.com" {
            return "jetski";
        }
    }
    "antigravity"
}

fn random_hex_id(bytes_len: usize) -> String {
    let mut buf = vec![0u8; bytes_len];
    if getrandom::getrandom(&mut buf).is_err() {
        return "0000000000000000".to_owned();
    }
    hex::encode(buf)
}

pub fn build_v1internal_envelope(project_id: &str, model: &str, user_agent: &str) -> Value {
    let conv_id = random_hex_id(8);
    let traj_id = random_hex_id(4);
    let ts_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    json!({
        "project": project_id,
        "requestId": format!("agent/{conv_id}/{ts_ms}/{traj_id}/1"),
        "request": {
            "contents": [{ "role": "user", "parts": [{ "text": "hi" }] }],
            "systemInstruction": {
                "role": "user",
                "parts": [{ "text": "You are Antigravity, a helpful assistant." }],
            },
            "generationConfig": { "maxOutputTokens": 10, "temperature": 0.0 },
            "sessionId": format!("probe-{conv_id}"),
        },
        "model": model,
        "userAgent": user_agent,
    })
}

async fn read_bounded_response(mut resp: reqwest::Response, max_bytes: usize) -> (u16, Vec<u8>) {
    let status = resp.status().as_u16();
    if status == 200 {
        // Check Content-Type; if SSE streaming, do not drain long SSE responses.
        let is_sse = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));
        if is_sse {
            let _ = resp.chunk().await;
            return (200, Vec::new());
        }
    }
    let mut out = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        let remain = max_bytes.saturating_sub(out.len());
        if remain == 0 {
            break;
        }
        let take = chunk.len().min(remain);
        out.extend_from_slice(&chunk[..take]);
        if out.len() >= max_bytes {
            break;
        }
    }
    (status, out)
}

async fn post_json_probe(
    cfg: &ValidationProbeConfig,
    client: &reqwest::Client,
    url: &str,
    headers: &HeaderMap,
    body: &Value,
    stream_accept: bool,
) -> (u16, Vec<u8>) {
    if !endpoint_scheme_allowed(cfg, url) {
        return (0, Vec::new());
    }
    let mut req = client.post(url).headers(headers.clone()).json(body);
    if stream_accept {
        req = req.header(ACCEPT, "text/event-stream");
    }
    let Ok(resp) = req.send().await else {
        return (0, Vec::new());
    };
    read_bounded_response(resp, MAX_PROBE_BODY_BYTES).await
}

/// Probes Cloud Code Assist (`v1internal`) through the environment's bound proxy to recover
/// `validation_url` / `appeal_url`. Fails closed if `proxy_url` or credentials are absent.
pub async fn probe_action_urls_via_proxy(
    cfg: &ValidationProbeConfig,
    proxy_url: &str,
    credential_reply: &Value,
    env: &Value,
    model_hint: Option<&str>,
    now_ms: i64,
) -> ResolvedUrls {
    let Some(client) = build_bound_proxy_client(cfg, proxy_url) else {
        return ResolvedUrls::default();
    };
    let meta = extract_token_meta(credential_reply, env);
    let mut refreshed_already = false;
    let mut access_token = meta.access_token.clone();
    let expired = access_token.is_none()
        || meta
            .expires_at_ms
            .is_some_and(|exp| exp <= now_ms + TOKEN_REFRESH_SKEW_MS);
    if expired && let Some(new_at) = try_refresh_access_in_memory(cfg, &client, &meta).await {
        access_token = Some(new_at);
        refreshed_already = true;
    }
    let Some(active_access) = access_token else {
        return ResolvedUrls::default();
    };

    let platform = env
        .get("computer_profile")
        .and_then(|cp| cp.get("platform"))
        .and_then(Value::as_str);
    let hub_ua = build_hub_user_agent(platform);
    let Some(mut headers) = code_assist_headers(&active_access, &hub_ua) else {
        return ResolvedUrls::default();
    };
    let effective_project = meta
        .project_id
        .clone()
        .unwrap_or_else(|| "aicode-consumers".to_owned());
    let oa_ua = resolve_oa_user_agent(meta.email.as_deref());

    // 1. fetchAvailableModels across configured bases (supports Daily -> Sandbox -> Prod).
    let mut models_val: Option<Value> = None;
    for (base_idx, base) in cfg.code_assist_bases.iter().enumerate() {
        let url = format!("{base}fetchAvailableModels");
        let bodies = [json!({ "project": effective_project }), json!({})];
        for body in &bodies {
            let (mut st, mut bytes) =
                post_json_probe(cfg, &client, &url, &headers, body, false).await;
            if st == 401 && !refreshed_already {
                refreshed_already = true;
                if let Some(new_at) = try_refresh_access_in_memory(cfg, &client, &meta).await
                    && let Some(new_h) = code_assist_headers(&new_at, &hub_ua)
                {
                    headers = new_h;
                    (st, bytes) = post_json_probe(cfg, &client, &url, &headers, body, false).await;
                }
            }
            if st == 403 {
                let urls = extract_action_urls_from_bytes(st, &bytes);
                if !urls.is_empty() {
                    return urls;
                }
            }
            if st == 200
                && let Ok(v) = serde_json::from_slice::<Value>(&bytes)
            {
                let has_models = v
                    .get("models")
                    .and_then(Value::as_object)
                    .is_some_and(|m| !m.is_empty());
                models_val = Some(v);
                if has_models {
                    break;
                }
                continue;
            }
            if st == 400 {
                continue;
            }
            if base_idx > 0
                && is_proxy_edge_response(st, &Value::Null, &String::from_utf8_lossy(&bytes))
            {
                break;
            }
            break;
        }
        if models_val
            .as_ref()
            .and_then(|v| v.get("models"))
            .and_then(Value::as_object)
            .is_some_and(|m| !m.is_empty())
        {
            break;
        }
    }

    // 2. Data-plane v1internal generation probe across configured bases.
    let candidate_models = select_probe_generation_models(models_val.as_ref(), model_hint);
    let mut stop_gen_probe = false;
    for candidate_model in candidate_models {
        if stop_gen_probe {
            break;
        }
        let gen_body = build_v1internal_envelope(&effective_project, &candidate_model, oa_ua);
        for (base_idx, base) in cfg.code_assist_bases.iter().enumerate() {
            let stream_url = format!("{base}streamGenerateContent?alt=sse");
            let (mut st, mut bytes) =
                post_json_probe(cfg, &client, &stream_url, &headers, &gen_body, true).await;
            if st == 401 && !refreshed_already {
                refreshed_already = true;
                if let Some(new_at) = try_refresh_access_in_memory(cfg, &client, &meta).await
                    && let Some(new_h) = code_assist_headers(&new_at, &hub_ua)
                {
                    headers = new_h;
                    (st, bytes) =
                        post_json_probe(cfg, &client, &stream_url, &headers, &gen_body, true).await;
                }
            }
            if st == 403 {
                let urls = extract_action_urls_from_bytes(st, &bytes);
                if !urls.is_empty() {
                    return urls;
                }
                let raw_str = String::from_utf8_lossy(&bytes);
                if !is_proxy_edge_response(
                    st,
                    &serde_json::from_slice(&bytes).unwrap_or(Value::Null),
                    &raw_str,
                ) {
                    stop_gen_probe = true;
                    break;
                }
                continue;
            }
            if st == 200 {
                stop_gen_probe = true;
                break;
            }
            if matches!(st, 400 | 404) {
                if base_idx == 0 {
                    let unary_url = format!("{base}generateContent");
                    let (u_st, u_bytes) =
                        post_json_probe(cfg, &client, &unary_url, &headers, &gen_body, false).await;
                    if u_st == 403 {
                        let urls = extract_action_urls_from_bytes(u_st, &u_bytes);
                        if !urls.is_empty() {
                            return urls;
                        }
                    }
                }
                break;
            }
        }
    }

    // 3. Fallback to retrieveUserQuotaSummary & loadCodeAssist.
    let project_body = json!({ "project": effective_project });
    for base in cfg.code_assist_bases.iter().take(2) {
        let url = format!("{base}retrieveUserQuotaSummary");
        let (st, bytes) = post_json_probe(cfg, &client, &url, &headers, &project_body, false).await;
        if st == 403 {
            let urls = extract_action_urls_from_bytes(st, &bytes);
            if !urls.is_empty() {
                return urls;
            }
        }
        if matches!(st, 200 | 401 | 403) {
            break;
        }
    }

    if let Some(first_base) = cfg.code_assist_bases.first() {
        let os_plat = match platform
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("win" | "win32" | "windows" | "windows_amd64") => "WINDOWS_AMD64",
            _ => "LINUX_AMD64",
        };
        let meta_body = json!({
            "metadata": {
                "ideName": "antigravity",
                "ideType": "ANTIGRAVITY",
                "ideVersion": ANTIGRAVITY_VERSION,
                "platform": os_plat,
                "pluginType": "GEMINI",
            }
        });
        let url = format!("{first_base}loadCodeAssist");
        let (st, bytes) = post_json_probe(cfg, &client, &url, &headers, &meta_body, false).await;
        if st == 200
            && let Ok(v) = serde_json::from_slice::<Value>(&bytes)
        {
            let urls = extract_validation_url_from_load_assist(&v);
            if !urls.is_empty() {
                return urls;
            }
        } else if st == 403 {
            let urls = extract_action_urls_from_bytes(st, &bytes);
            if !urls.is_empty() {
                return urls;
            }
        }
    }

    ResolvedUrls::default()
}
