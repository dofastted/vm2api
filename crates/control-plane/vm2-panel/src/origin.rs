//! Same-origin checks, CORS, client IP and request-URL normalization.
//!
//! Ported from `src/lib/admin/crag-shop.mjs:194-213` (`sameOriginPost`),
//! `src/lib/http/cors.mjs` (whole file), `src/lib/http/client-ip.mjs` (whole file) and
//! `src/lib/http/respond.mjs:289-303` (`parseRequestUrl`).

use crate::config::{Env, resolve_public_base_url};
use crate::jscompat_local::js_trim;
use crate::node_headers::NodeHeaders;
use regex::Regex;
use std::sync::LazyLock;
use url::Url;

pub const CORS_ALLOW_HEADERS: &str = "authorization, content-type, x-api-key, x-integration-token, x-goog-api-key, x-goog-api-client, anthropic-version, anthropic-beta, x-session-id, x-kin-rewrite, x-panel-token, x-request-id, x-kin-debug, x-kin-log, x-kin-vm, x-kin-backend, x-kin-queue, idempotency-key";
pub const CORS_ALLOW_METHODS: &str = "GET,POST,OPTIONS,PUT,DELETE,PATCH";

/// WHATWG `new URL(s).origin` for http(s) URLs; `None` when `new URL` would throw.
fn url_origin(s: &str) -> Option<(String, String)> {
    let u = Url::parse(s).ok()?;
    let scheme = format!("{}:", u.scheme());
    Some((scheme, u.origin().ascii_serialization()))
}

static HOST_FORBIDDEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^a-zA-Z0-9.:\[\]-]").expect("host regex"));

/// The browser's Fetch Metadata says the request was started by another origin
/// (`Sec-Fetch-Site: cross-site | same-site`). Only browsers send this header and they always send
/// it, so the console (`same-origin`), typed URLs (`none`), scripts and curl (absent) never match.
/// Used by the cross-site write gate (SECURITY.md S-1).
pub fn fetch_site_is_foreign(headers: &NodeHeaders) -> bool {
    headers.get("sec-fetch-site").is_some_and(|s| {
        let s = js_trim(s);
        s.eq_ignore_ascii_case("cross-site") || s.eq_ignore_ascii_case("same-site")
    })
}

/// `sameOriginPost(req, publicBaseUrl)`.
///
/// Fetch Metadata (`Sec-Fetch-Site`) must say `same-origin` when present; `Origin` must equal the
/// origin derived from `Host`. When TLS terminates at a front proxy, only the browser's Fetch
/// Metadata is trusted to upgrade `http://host` to `https://host`, never forwarding headers.
pub fn same_origin_post(
    headers: &NodeHeaders,
    encrypted: bool,
    public_base_url: Option<&str>,
) -> bool {
    let site = headers.get("sec-fetch-site");
    if let Some(s) = site {
        if s != "same-origin" {
            return false;
        }
    }
    let Some(origin) = headers.get("origin") else {
        return site == Some("same-origin");
    };
    let Some(host) = headers.get("host") else {
        return false;
    };
    if host.is_empty() || HOST_FORBIDDEN.is_match(host) {
        return false;
    }
    let Some((protocol, from_origin)) = url_origin(origin) else {
        return false;
    };
    if from_origin != origin || !(protocol == "http:" || protocol == "https:") {
        return false;
    }
    let direct_scheme = if encrypted { "https" } else { "http" };
    let Some((_, direct)) = url_origin(&format!("{direct_scheme}://{host}")) else {
        return false;
    };
    if origin == direct {
        return true;
    }
    let Some((_, https_host)) = url_origin(&format!("https://{host}")) else {
        return false;
    };
    if !encrypted && site == Some("same-origin") && origin == https_host {
        return true;
    }
    if site != Some("same-origin") {
        return false;
    }
    match public_base_url.filter(|b| !b.is_empty()) {
        None => false,
        Some(base) => match url_origin(base) {
            Some((_, base_origin)) => origin == base_origin,
            None => false,
        },
    }
}

static PUBLIC_INFERENCE_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^/(?:v1/|messages/?$|chat/completions$|completions$|responses$|alpha/search$|images/)",
    )
    .expect("public inference regex")
});

/// `isPublicInferencePath(pathname)`.
pub fn is_public_inference_path(pathname: &str) -> bool {
    PUBLIC_INFERENCE_PATH.is_match(pathname)
}

static CORS_SPLIT: LazyLock<Regex> = LazyLock::new(|| {
    // JS `\s` = WhiteSpace + LineTerminator (includes U+FEFF, excludes U+0085).
    Regex::new(r"[\t\n\x0B\x0C\r \u{A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF},]+")
        .expect("cors split regex")
});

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
    let (protocol, origin) = url_origin(&candidate)?;
    if protocol != "http:" && protocol != "https:" {
        return None;
    }
    Some(origin)
}

/// `parsePanelCorsOrigins(env)` (insertion ordered, deduplicated).
pub fn parse_panel_cors_origins(env: &Env) -> Vec<String> {
    let mut allowed: Vec<String> = Vec::new();
    let mut push = |o: String| {
        if !allowed.contains(&o) {
            allowed.push(o);
        }
    };
    for piece in CORS_SPLIT.split(env.get("PANEL_CORS_ORIGINS").unwrap_or("")) {
        if let Some(o) = normalize_http_origin(piece) {
            push(o);
        }
    }
    if let Some(base) = resolve_public_base_url(env) {
        if let Some((_, o)) = url_origin(&base) {
            push(o);
        }
    }
    allowed
}

/// Precomputed CORS policy (`parsePanelCorsOrigins` is evaluated once per process in Rust;
/// Node re-reads `process.env` per response, which never changes at runtime).
#[derive(Clone, Debug, Default)]
pub struct CorsPolicy {
    allowed: Vec<String>,
}

impl CorsPolicy {
    pub fn from_env(env: &Env) -> Self {
        Self {
            allowed: parse_panel_cors_origins(env),
        }
    }

    /// `corsHeadersForRequest(req, {}, env)` as ordered `(name, value)` pairs.
    /// `raw_url` is the request target as received (query is ignored).
    pub fn headers_for(&self, headers: &NodeHeaders, raw_url: &str) -> Vec<(&'static str, String)> {
        let origin = js_trim(headers.get_or_empty("origin"));
        let mut out = vec![
            (
                "access-control-allow-headers",
                CORS_ALLOW_HEADERS.to_owned(),
            ),
            (
                "access-control-allow-methods",
                CORS_ALLOW_METHODS.to_owned(),
            ),
        ];
        if !origin.is_empty() && self.allowed.iter().any(|a| a == origin) {
            out.push(("access-control-allow-origin", origin.to_owned()));
            out.push(("access-control-allow-credentials", "true".to_owned()));
            out.push(("vary", "Origin".to_owned()));
            return out;
        }
        let path = raw_url.split('?').next().unwrap_or("");
        if is_public_inference_path(path) {
            out.push(("access-control-allow-origin", "*".to_owned()));
            return out;
        }
        out.push(("vary", "Origin".to_owned()));
        out
    }

    pub fn allowed(&self) -> &[String] {
        &self.allowed
    }
}

fn normalize_ip(value: &str) -> String {
    let ip = js_trim(value);
    ip.strip_prefix("::ffff:").unwrap_or(ip).to_owned()
}

/// `clientIp(req)`: `X-Real-IP` -> first `X-Forwarded-For` -> socket address.
pub fn client_ip(headers: &NodeHeaders, remote_addr: Option<&str>) -> String {
    let real = js_trim(headers.get_or_empty("x-real-ip"));
    if !real.is_empty() {
        return normalize_ip(real);
    }
    let forwarded = js_trim(
        headers
            .get_or_empty("x-forwarded-for")
            .split(',')
            .next()
            .unwrap_or(""),
    );
    if !forwarded.is_empty() {
        return normalize_ip(forwarded);
    }
    normalize_ip(remote_addr.unwrap_or(""))
}

/// `cameThroughProxy(req)`.
pub fn came_through_proxy(headers: &NodeHeaders) -> bool {
    !js_trim(headers.get_or_empty("x-real-ip")).is_empty()
        || !js_trim(headers.get_or_empty("x-forwarded-for")).is_empty()
}

/// `parseRequestUrl(req)`: WHATWG URL resolution of the request target against `http://<host>`,
/// falling back to `http://127.0.0.1`. Returns `(pathname, search)`; `None` when both fail.
/// This normalizes dot segments, backslashes and percent-encoding exactly like Node, and is what
/// the ACL and the router see.
pub fn parse_request_url(raw_url: &str, host: Option<&str>) -> Option<(String, String)> {
    let raw = if raw_url.is_empty() { "/" } else { raw_url };
    let host = js_trim(host.unwrap_or(""));
    let mut bases = Vec::with_capacity(2);
    if !host.is_empty() {
        bases.push(format!("http://{host}"));
    }
    bases.push("http://127.0.0.1".to_owned());
    for base in bases {
        let Ok(base) = Url::parse(&base) else {
            continue;
        };
        if let Ok(u) = base.join(raw) {
            let search = match u.query() {
                Some(q) if !q.is_empty() => format!("?{q}"),
                _ => String::new(),
            };
            return Some((u.path().to_owned(), search));
        }
    }
    None
}
