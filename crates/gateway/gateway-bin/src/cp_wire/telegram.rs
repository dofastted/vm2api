//! HOT-N1 (FIX2): notify/telegram-client.mjs, the whole Telegram sender.
//!
//! | Node | here |
//! |---|---|
//! | `escapeTelegramHtml` / `stripTelegramHtml` | [`escape_html`] / [`strip_html`] |
//! | `splitTelegramMessage(text, maxLen)` (UTF-16 lengths, line boundaries, hard cut of long lines) | [`split_message`] |
//! | `redactProxyUrl` / `proxyUrlHasCredentials` / `redactTelegramError` | [`redact_proxy_url`] / [`proxy_url_has_credentials`] / [`redact_error`] |
//! | `applyChatRateLimit` (module-global: private chat 1 msg/s, group 250 ms + 20 msg/min) | [`RateLimiter`] (one per process) |
//! | `sendTelegramMessage(cfg, message, opts)` (HTML / text body, chunks, `message_thread_id`, `disable_notification` for p2/info, 429 `retry_after` retries, error text) | [`send_message`] over a [`Post`] transport |
//! | direct: IPv4-only agent; `proxy_url`: `createProxyAgent` (http / https / socks5 / socks5h) | [`ReqwestPost`] (`local_address(0.0.0.0)` direct; `reqwest::Proxy::all` for a proxy) |

use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use std::collections::HashMap;

pub const TELEGRAM_MAX_CHARS: f64 = 4096.0;

fn js_str(v: Option<&Value>) -> String {
    vm2_core::jscompat_local::value::to_js_string(v)
}

fn truthy(v: Option<&Value>) -> bool {
    vm2_core::jscompat_local::value::truthy(v)
}

/// A JS number as JSON (integers without `.0`).
fn num(n: f64) -> Value {
    if n.is_finite() && n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 {
        json!(n as i64)
    } else {
        json!(n)
    }
}

/// `escapeTelegramHtml(text)`.
pub fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// `stripTelegramHtml(html)`.
pub fn strip_html(html: &str) -> String {
    static A: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"(?i)<a\s+href="([^"]*)"[^>]*>(.*?)</a>"#).unwrap()
    });
    static TAGS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)</?(?:b|strong|i|em|u|ins|s|strike|del|code|pre|blockquote)>")
            .unwrap()
    });
    let s = A.replace_all(html, "$2 ($1)");
    let s = TAGS.replace_all(&s, "");
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
}

/// `splitTelegramMessage(text, maxLen)`: lengths and cuts in UTF-16 code units like JS.
pub fn split_message(text: &str, max_len: Option<f64>) -> Vec<String> {
    // `Math.max(64, Math.floor(Number(maxLen) || 4096))`.
    let limit = max_len
        .filter(|m| *m != 0.0 && !m.is_nan())
        .unwrap_or(TELEGRAM_MAX_CHARS)
        .floor()
        .max(64.0);
    let input: Vec<u16> = text.encode_utf16().collect();
    if (input.len() as f64) <= limit {
        return vec![text.to_owned()];
    }
    let limit = if limit.is_finite() {
        limit as usize
    } else {
        usize::MAX
    };
    let s = |u: &[u16]| String::from_utf16_lossy(u);
    let lines: Vec<&[u16]> = input.split(|c| *c == u16::from(b'\n')).collect();
    let mut chunks: Vec<String> = Vec::new();
    let mut current: Vec<u16> = Vec::new();
    for line in lines {
        if line.len() > limit {
            if !current.is_empty() {
                chunks.push(s(&current));
                current.clear();
            }
            let mut rest = line;
            while rest.len() > limit {
                chunks.push(s(&rest[..limit]));
                rest = &rest[limit..];
            }
            current = rest.to_vec();
            continue;
        }
        let cand_len = if current.is_empty() {
            line.len()
        } else {
            current.len() + 1 + line.len()
        };
        if cand_len > limit {
            if !current.is_empty() {
                chunks.push(s(&current));
            }
            current = line.to_vec();
        } else {
            if !current.is_empty() {
                current.push(u16::from(b'\n'));
            }
            current.extend_from_slice(line);
        }
    }
    if !current.is_empty() {
        chunks.push(s(&current));
    }
    if chunks.is_empty() {
        vec![String::new()]
    } else {
        chunks
    }
}

/// `redactProxyUrl(raw)`.
pub fn redact_proxy_url(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    match url::Url::parse(s) {
        Ok(mut u) => {
            if !u.username().is_empty() || u.password().is_some() {
                let _ = u.set_username("***");
                let _ = u.set_password(Some("***"));
                u.to_string()
            } else {
                s.to_owned()
            }
        }
        Err(_) => "***".into(),
    }
}

/// `proxyUrlHasCredentials(raw)`.
pub fn proxy_url_has_credentials(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() {
        return false;
    }
    match url::Url::parse(s) {
        Ok(u) => !u.username().is_empty() || u.password().is_some_and(|p| !p.is_empty()),
        Err(_) => s.contains('@'),
    }
}

fn decode_uri_component(s: &str) -> Option<String> {
    percent_decode(s)
}

fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let h = b.get(i + 1..i + 3)?;
            let v = u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok()?;
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// `redactTelegramError(text, { bot_token, proxy_url })` (180 UTF-16 units).
pub fn redact_error(text: &str, token: &str, proxy_url: &str) -> String {
    static BOT: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"bot\d+:[A-Za-z0-9_-]{10,}").unwrap());
    static CRED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)([a-z][a-z0-9+.-]*://)([^:@/\s]+):([^@/\s]+)@").unwrap()
    });
    let mut out = if text.is_empty() {
        "telegram_failed".to_owned()
    } else {
        text.to_owned()
    };
    if !token.is_empty() {
        out = out.split(token).collect::<Vec<_>>().join("***");
    }
    if !proxy_url.is_empty() {
        out = out
            .split(proxy_url)
            .collect::<Vec<_>>()
            .join(&redact_proxy_url(proxy_url));
        if let Ok(u) = url::Url::parse(proxy_url) {
            if let Some(p) = u.password().filter(|p| !p.is_empty()) {
                // `decodeURIComponent` throwing ends the `try` before either split.
                if let Some(d) = decode_uri_component(p) {
                    out = out.split(d.as_str()).collect::<Vec<_>>().join("***");
                    out = out.split(p).collect::<Vec<_>>().join("***");
                }
            }
        }
    }
    let out = BOT.replace_all(&out, "bot***").into_owned();
    let out = CRED.replace_all(&out, "$1***:***@").into_owned();
    utf16_prefix(&out, 180)
}

fn utf16_prefix(s: &str, n: usize) -> String {
    let u: Vec<u16> = s.encode_utf16().collect();
    if u.len() <= n {
        s.to_owned()
    } else {
        String::from_utf16_lossy(&u[..n])
    }
}

/// `applyChatRateLimit` state (`lastSendByChat`, `groupWindowByChat`).
#[derive(Default)]
pub struct RateLimiter {
    last: parking_lot::Mutex<HashMap<String, f64>>,
    window: parking_lot::Mutex<HashMap<String, Vec<f64>>>,
}

impl RateLimiter {
    /// `resetTelegramRateLimiters()`.
    pub fn reset(&self) {
        self.last.lock().clear();
        self.window.lock().clear();
    }

    async fn apply(&self, chat: &str, clock: &dyn Clock) {
        if chat.is_empty() {
            return;
        }
        let now = clock.now();
        let group = chat.starts_with('-');
        let spacing = if group { 250.0 } else { 1000.0 };
        let last = self.last.lock().get(chat).copied().unwrap_or(0.0);
        if now - last < spacing {
            clock.sleep(spacing - (now - last)).await;
        }
        if group {
            let ts = clock.now();
            let recent: Vec<f64> = self
                .window
                .lock()
                .get(chat)
                .map(|v| v.iter().copied().filter(|t| ts - t < 60_000.0).collect())
                .unwrap_or_default();
            if recent.len() >= 20 {
                let wait = 250f64.max(60_000.0 - (ts - recent[0]));
                clock.sleep(wait.min(5000.0)).await;
            }
            let mut recent = recent;
            recent.push(clock.now());
            let keep = recent.len().saturating_sub(25);
            self.window
                .lock()
                .insert(chat.to_owned(), recent[keep..].to_vec());
        }
        self.last.lock().insert(chat.to_owned(), clock.now());
    }
}

/// Time source of a send (`opts.now` / `opts.sleep`).
pub trait Clock: Send + Sync {
    fn now(&self) -> f64;
    fn sleep(&self, ms: f64) -> BoxFuture<'_, ()>;
}

/// The real clock.
pub struct SystemClock;
impl Clock for SystemClock {
    fn now(&self) -> f64 {
        vm2_jscompat::time::now_millis()
    }
    fn sleep(&self, ms: f64) -> BoxFuture<'_, ()> {
        // `setTimeout(resolve, ms)`: NaN / ≤ 0 / > 2^31-1 run after 1 ms.
        let d = if (1.0..=2_147_483_647.0).contains(&ms) {
            ms
        } else {
            1.0
        };
        Box::pin(tokio::time::sleep(std::time::Duration::from_millis(
            d as u64,
        )))
    }
}

/// A transport failure (`fetch` threw): `codes` are `err.code`, `err.cause.code`, the first four
/// `err.cause.errors[].code`.
#[derive(Debug, Clone)]
pub struct NetError {
    pub codes: Vec<String>,
    pub message: String,
}

/// `fetchFn(url, { method: 'POST', json body, timeout: 10 s })` → `(status, raw text)`.
pub trait Post: Send + Sync {
    fn post<'a>(
        &'a self,
        url: &'a str,
        body: String,
    ) -> BoxFuture<'a, Result<(u16, String), NetError>>;
}

/// `sendTelegramMessage` options (`maxChars`, `maxRetries`, `skipRateLimit`, `enforceRateLimit`).
#[derive(Clone, Debug, Default)]
pub struct Opts {
    pub max_chars: Option<f64>,
    pub max_retries: Option<f64>,
    pub skip_rate_limit: bool,
    pub enforce_rate_limit: bool,
}

/// Resolved Telegram delivery target `(bot_token, chat_id, thread_id)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedTelegramTarget {
    pub bot_token: String,
    pub chat_id: String,
    pub thread_id: String,
    pub route_key: Option<&'static str>,
}

/// Resolve the Telegram target for `message` using optional `telegram.routes`
/// (`ops_alert`, `ops_summary`, `supplier_notice`), falling back to top-level
/// `bot_token` / `chat_id` / `thread_id`.
pub fn resolve_route_target(tg: Option<&Value>, message: &Value) -> ResolvedTelegramTarget {
    let g = |k: &str| tg.and_then(|t| t.get(k));
    let s_or_empty = |v: Option<&Value>| if truthy(v) { js_str(v) } else { String::new() };
    let default_token = s_or_empty(g("bot_token")).trim().to_owned();
    let default_chat = s_or_empty(g("chat_id")).trim().to_owned();
    let default_thread = s_or_empty(g("thread_id")).trim().to_owned();

    let explicit = message
        .get("telegram_route")
        .or_else(|| message.get("route"))
        .and_then(Value::as_str)
        .map(str::trim);
    let route_key: Option<&'static str> = match explicit {
        Some("ops_alert") => Some("ops_alert"),
        Some("ops_summary") => Some("ops_summary"),
        Some("supplier_notice") => Some("supplier_notice"),
        _ => {
            let category = message.get("category").and_then(Value::as_str);
            let severity = message.get("severity").and_then(Value::as_str);
            match (category, severity) {
                (Some("report" | "summary"), _) => Some("ops_summary"),
                (Some("incident"), _) | (_, Some("p0" | "p1")) => Some("ops_alert"),
                _ => None,
            }
        }
    };

    if let Some(rk) = route_key {
        if let Some(route_obj) = g("routes")
            .and_then(|r| r.get(rk))
            .and_then(Value::as_object)
        {
            let r_chat = s_or_empty(route_obj.get("chat_id")).trim().to_owned();
            let r_thread = s_or_empty(route_obj.get("thread_id")).trim().to_owned();
            let r_token = s_or_empty(route_obj.get("bot_token")).trim().to_owned();
            if !r_chat.is_empty() {
                let token = if r_token.is_empty() {
                    default_token
                } else {
                    r_token
                };
                return ResolvedTelegramTarget {
                    bot_token: token,
                    chat_id: r_chat,
                    thread_id: r_thread,
                    route_key: Some(rk),
                };
            }
        }
    }

    ResolvedTelegramTarget {
        bot_token: default_token,
        chat_id: default_chat,
        thread_id: default_thread,
        route_key: None,
    }
}

/// telegram-client.mjs:170 `sendTelegramMessage(cfg, message, opts)`. `message` is the Node
/// message object (`title`, `text`, `html`, `severity`, optional `telegram_route`). The proxy
/// (if any) is the transport's.
pub async fn send_message(
    cfg: &Value,
    message: &Value,
    opts: &Opts,
    post: &dyn Post,
    clock: &dyn Clock,
    rl: &RateLimiter,
) -> Result<Value, String> {
    let tg = cfg.get("telegram").filter(|v| truthy(Some(v)));
    let g = |k: &str| tg.and_then(|t| t.get(k));
    let s_or_empty = |v: Option<&Value>| if truthy(v) { js_str(v) } else { String::new() };
    let target = resolve_route_target(tg, message);
    let token = target.bot_token;
    let chat = target.chat_id;
    if token.is_empty() || chat.is_empty() {
        return Err("telegram_not_configured".into());
    }
    let proxy = s_or_empty(g("proxy_url")).trim().to_owned();
    let parse_mode = if truthy(g("parse_mode")) {
        js_str(g("parse_mode"))
    } else {
        "HTML".into()
    };
    let use_html = truthy(message.get("html")) && parse_mode.to_uppercase() == "HTML";
    let raw_body = if use_html {
        js_str(message.get("html"))
    } else if truthy(message.get("text")) {
        js_str(message.get("text"))
    } else if truthy(message.get("title")) {
        js_str(message.get("title"))
    } else {
        "KIN".into()
    };
    let chunks = split_message(
        &raw_body,
        Some(
            opts.max_chars
                .filter(|m| *m != 0.0 && !m.is_nan())
                .unwrap_or(TELEGRAM_MAX_CHARS),
        ),
    );
    let url = format!("https://api.telegram.org/bot{token}/sendMessage");
    // `Math.max(0, Math.min(4, Number(opts.maxRetries ?? 2)))`: NaN stays NaN (no retries).
    let max_retries = {
        let n = opts.max_retries.unwrap_or(2.0);
        if n.is_nan() {
            f64::NAN
        } else {
            n.clamp(0.0, 4.0)
        }
    };
    let thread_raw = target.thread_id;
    let thread_id = (!thread_raw.is_empty() && thread_raw.bytes().all(|b| b.is_ascii_digit()))
        .then(|| {
            vm2_core::jscompat_local::value::to_number(Some(&Value::String(thread_raw.clone())))
        });
    let severity = message.get("severity").and_then(Value::as_str);
    let disable_notification =
        truthy(g("disable_notification_low")) && matches!(severity, Some("p2" | "info"));
    let redact = |t: &str| redact_error(t, &token, &proxy);

    let mut message_ids: Vec<Value> = Vec::new();
    for (i, chunk) in chunks.iter().enumerate() {
        if !opts.skip_rate_limit && (i > 0 || opts.enforce_rate_limit) {
            rl.apply(&chat, clock).await;
        }
        let mut payload = Map::new();
        payload.insert("chat_id".into(), json!(chat));
        payload.insert("text".into(), json!(chunk));
        payload.insert("disable_web_page_preview".into(), json!(true));
        if use_html {
            payload.insert("parse_mode".into(), json!("HTML"));
        }
        if let Some(t) = thread_id.filter(|t| *t != 0.0 && !t.is_nan()) {
            payload.insert("message_thread_id".into(), num(t));
        }
        if disable_notification {
            payload.insert("disable_notification".into(), json!(true));
        }
        let body = serde_json::to_string(&Value::Object(payload)).unwrap_or_default();
        let mut attempt = 0f64;
        loop {
            let (status, raw) = match post.post(&url, body.clone()).await {
                Ok(r) => r,
                Err(e) => {
                    let mut seen: Vec<&str> = Vec::new();
                    for c in &e.codes {
                        let ok = !c.is_empty()
                            && c.len() <= 64
                            && c.bytes()
                                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
                        if ok && !seen.contains(&c.as_str()) {
                            seen.push(c);
                        }
                    }
                    let detail = seen.join(", ");
                    let m = if e.message.is_empty() {
                        "telegram_network_error".to_owned()
                    } else {
                        e.message.clone()
                    };
                    let text = if detail.is_empty() {
                        m
                    } else {
                        format!("{detail}: {m}")
                    };
                    return Err(redact(&text));
                }
            };
            let data: Value = if raw.is_empty() {
                json!({})
            } else {
                serde_json::from_str(&raw).unwrap_or_else(|_| json!({ "description": raw }))
            };
            if status == 429 && attempt < max_retries {
                let ra = data
                    .pointer("/parameters/retry_after")
                    .filter(|v| truthy(Some(v)));
                let n = match ra {
                    Some(v) => vm2_core::jscompat_local::value::to_number(Some(v)),
                    None => 2.0,
                };
                let secs = if n.is_nan() {
                    f64::NAN
                } else {
                    n.clamp(1.0, 30.0)
                };
                attempt += 1.0;
                clock.sleep(secs * 1000.0).await;
                continue;
            }
            let ok_status = (200..300).contains(&status);
            if !ok_status || data.get("ok") == Some(&Value::Bool(false)) {
                let d = data.get("description");
                let text = if truthy(d) {
                    js_str(d)
                } else {
                    format!("telegram_http_{status}")
                };
                return Err(redact(&text));
            }
            if let Some(id) = data.pointer("/result/message_id").filter(|v| !v.is_null()) {
                message_ids.push(id.clone());
            }
            break;
        }
    }
    Ok(json!({
        "ok": true,
        "channel": "telegram",
        "chat_id": chat,
        "chunks": chunks.len(),
        "parse_mode": if use_html { "HTML" } else { "TEXT" },
        "message_ids": message_ids,
    }))
}

/// The production transport: reqwest, 10 s timeout, IPv4 direct or through `proxy_url`.
pub struct ReqwestPost {
    client: reqwest::Client,
    /// Tests only (`VM2D_NOTIFY_TEST_ENDPOINT`): every request goes to `<endpoint>/telegram`.
    redirect_to: Option<String>,
}

impl ReqwestPost {
    /// `createProxyAgent(proxyUrl)` / the IPv4 `directAgent`. A bad proxy URL is the caller's
    /// error (`invalid_proxy_url`, redacted).
    pub fn new(proxy_url: &str, redirect_to: Option<String>) -> Result<Self, String> {
        let mut b = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none());
        let p = proxy_url.trim();
        if p.is_empty() {
            b = b.local_address(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
        } else {
            // proxy-agent.mjs:22: `new URL(proxyUrl)` (TypeError "Invalid URL"), then the scheme check.
            let u = url::Url::parse(p).map_err(|_| "Invalid URL".to_owned())?;
            if !matches!(u.scheme(), "http" | "https" | "socks5" | "socks5h") {
                return Err(format!("unsupported proxy scheme {}:", u.scheme()));
            }
            b = b.proxy(reqwest::Proxy::all(p).map_err(|e| e.to_string())?);
        }
        Ok(Self {
            client: b.build().map_err(|e| e.to_string())?,
            redirect_to,
        })
    }
}

impl Post for ReqwestPost {
    fn post<'a>(
        &'a self,
        url: &'a str,
        body: String,
    ) -> BoxFuture<'a, Result<(u16, String), NetError>> {
        Box::pin(async move {
            let target = match &self.redirect_to {
                Some(b) => format!("{}/telegram", b.trim_end_matches('/')),
                None => url.to_owned(),
            };
            let res = self
                .client
                .post(target)
                .header("content-type", "application/json")
                .body(body)
                .send()
                .await
                .map_err(|e| NetError {
                    codes: net_codes(&e),
                    message: e.to_string(),
                })?;
            let status = res.status().as_u16();
            let raw = res.text().await.map_err(|e| NetError {
                codes: net_codes(&e),
                message: e.to_string(),
            })?;
            Ok((status, raw))
        })
    }
}

/// Node-style error codes for a reqwest failure (`ETIMEDOUT`, `ECONNREFUSED`, …).
fn net_codes(e: &reqwest::Error) -> Vec<String> {
    let mut out = Vec::new();
    if e.is_timeout() {
        out.push("ETIMEDOUT".to_owned());
    }
    let mut src: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(e);
    while let Some(s) = src {
        if let Some(io) = s.downcast_ref::<std::io::Error>() {
            let c = match io.kind() {
                std::io::ErrorKind::ConnectionRefused => "ECONNREFUSED",
                std::io::ErrorKind::ConnectionReset => "ECONNRESET",
                std::io::ErrorKind::TimedOut => "ETIMEDOUT",
                std::io::ErrorKind::AddrNotAvailable => "EADDRNOTAVAIL",
                _ => "",
            };
            if !c.is_empty() {
                out.push(c.to_owned());
            }
        }
        src = s.source();
    }
    out
}

#[cfg(test)]
mod route_tests {
    use super::*;

    #[test]
    fn resolves_explicit_and_severity_routes_with_fallback() {
        let tg = json!({
            "bot_token": "tok-default",
            "chat_id": "-100default",
            "thread_id": "10",
            "routes": {
                "ops_alert": { "chat_id": "-100ops", "thread_id": "20" },
                "ops_summary": { "chat_id": "-100summary", "thread_id": "30" },
                "supplier_notice": { "chat_id": "-100supplier", "thread_id": "", "bot_token": "tok-sup" }
            }
        });

        let sup = resolve_route_target(Some(&tg), &json!({ "telegram_route": "supplier_notice" }));
        assert_eq!(sup.chat_id, "-100supplier");
        assert_eq!(sup.thread_id, "");
        assert_eq!(sup.bot_token, "tok-sup");
        assert_eq!(sup.route_key, Some("supplier_notice"));

        let alert = resolve_route_target(
            Some(&tg),
            &json!({ "severity": "p1", "category": "incident" }),
        );
        assert_eq!(alert.chat_id, "-100ops");
        assert_eq!(alert.thread_id, "20");
        assert_eq!(alert.bot_token, "tok-default");
        assert_eq!(alert.route_key, Some("ops_alert"));

        let report = resolve_route_target(
            Some(&tg),
            &json!({ "category": "report", "severity": "info" }),
        );
        assert_eq!(report.chat_id, "-100summary");
        assert_eq!(report.thread_id, "30");
        assert_eq!(report.route_key, Some("ops_summary"));

        // Fallback when no routes configured
        let plain_tg = json!({
            "bot_token": "tok-default",
            "chat_id": "-100default",
            "thread_id": "10"
        });
        let fb = resolve_route_target(Some(&plain_tg), &json!({ "telegram_route": "ops_alert" }));
        assert_eq!(fb.chat_id, "-100default");
        assert_eq!(fb.thread_id, "10");
        assert_eq!(fb.bot_token, "tok-default");
        assert_eq!(fb.route_key, None);
    }
}
