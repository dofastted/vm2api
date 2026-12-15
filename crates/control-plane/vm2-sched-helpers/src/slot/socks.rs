//! Proxy URL serialisation — port of `vm/socks-address.mjs`, `proxyBlockedReason`
//! (`vm/proxy-policy.mjs`) and `boundProxyUrl` (`vm/egress.mjs:2145`).
//!
//! The URL ends up in `worker.json.proxy_url` (non-transparent slots) and is
//! compared by `isSlotProxyDesynced`, so it must serialise exactly like Node's
//! WHATWG `URL`; the `url` crate implements the same standard.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::slot::jscompat_local::json::{JsValue, js_string_to_number, js_trim};
use crate::slot::kind::str_or_empty;
use crate::slot::naming::is_local_egress_proxy;

fn is_ipv6(s: &str) -> bool {
    s.parse::<Ipv6Addr>().is_ok()
}

fn is_ipv4(s: &str) -> bool {
    s.parse::<Ipv4Addr>().is_ok()
}

/// `net.isIP`: 4, 6 or 0.
pub fn ip_family(s: &str) -> u8 {
    match s.parse::<IpAddr>() {
        Ok(IpAddr::V4(_)) if is_ipv4(s) => 4,
        Ok(IpAddr::V6(_)) => 6,
        _ => 0,
    }
}

/// `normalizeSocksHost(value)`.
pub fn normalize_socks_host(value: &str) -> String {
    let mut host = js_trim(value).to_string();
    if host.is_empty() {
        return String::new();
    }
    if host.starts_with('[')
        && host.ends_with(']')
        && host.len() >= 2
        && is_ipv6(&host[1..host.len() - 1])
    {
        host = host[1..host.len() - 1].to_string();
    }
    if is_ipv6(&host) {
        return match url::Url::parse(&format!("socks5://[{host}]")) {
            Ok(u) => u
                .host_str()
                .map(|h| h.trim_start_matches('[').trim_end_matches(']').to_string())
                .unwrap_or_default(),
            Err(_) => String::new(),
        };
    }
    if host.chars().any(|c| {
        crate::slot::jscompat_local::json::is_js_whitespace(c)
            || matches!(c, '[' | ']' | ':' | '/' | '@' | '?' | '#' | '\\')
    }) {
        return String::new();
    }
    host
}

/// `socksEndpoint(host, port)`; `port` is the JS value (number or string).
pub fn socks_endpoint(host: &str, port: &JsValue) -> String {
    let normalized = normalize_socks_host(host);
    let n = match port {
        JsValue::Number(n) => *n,
        JsValue::String(s) => js_string_to_number(s),
        JsValue::Bool(b) => f64::from(u8::from(*b)),
        JsValue::Null => 0.0,
        _ => f64::NAN,
    };
    if normalized.is_empty() || n.fract() != 0.0 || !(1.0..=65535.0).contains(&n) {
        return String::new();
    }
    let n = n as u32;
    if is_ipv6(&normalized) {
        format!("[{normalized}]:{n}")
    } else {
        format!("{normalized}:{n}")
    }
}

/// `encodeURIComponent`.
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            )
        {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Errors of URL serialisation.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ProxyUrlError {
    /// `new URL()` threw (Node message `Invalid URL`).
    #[error("Invalid URL")]
    UrlParse,
    #[error("invalid proxy URL")]
    Invalid,
    #[error("ipv6_disabled")]
    Ipv6Disabled,
}

/// `socksProxyUrl(proxy, scheme)`.
pub fn socks_proxy_url(proxy: Option<&JsValue>, scheme: &str) -> Result<String, ProxyUrlError> {
    let Some(p) = proxy.filter(|p| p.truthy()) else {
        return Ok(String::new());
    };
    if let Some(raw) = p.get("url").filter(|v| v.truthy()) {
        let u = url::Url::parse(&raw.to_js_string()).map_err(|_| ProxyUrlError::UrlParse)?;
        let http = u.scheme() == "http";
        let hostname = u.host_str().unwrap_or("");
        let port = match u.port() {
            Some(p) => JsValue::Number(f64::from(p)),
            None => JsValue::Number(if http { 80.0 } else { 1080.0 }),
        };
        let endpoint = socks_endpoint(hostname, &port);
        if (!http && !matches!(u.scheme(), "socks5" | "socks5h")) || endpoint.is_empty() {
            return Err(ProxyUrlError::Invalid);
        }
        let user = u.username();
        let pass = u.password().unwrap_or("");
        let auth = if !user.is_empty() || !pass.is_empty() {
            format!("{user}:{pass}@")
        } else {
            String::new()
        };
        return Ok(format!(
            "{}://{auth}{endpoint}",
            if http { "http" } else { scheme }
        ));
    }
    let endpoint = socks_endpoint(
        &str_or_empty(p.get("host")),
        p.get("port").unwrap_or(&JsValue::Null),
    );
    if endpoint.is_empty() {
        return Ok(String::new());
    }
    let auth = if p.get("username").is_some_and(JsValue::truthy) {
        format!(
            "{}:{}@",
            encode_uri_component(&str_or_empty(p.get("username"))),
            encode_uri_component(&str_or_empty(p.get("password")))
        )
    } else {
        String::new()
    };
    let is_http = str_or_empty(p.get("scheme")).to_lowercase() == "http";
    Ok(format!(
        "{}://{auth}{endpoint}",
        if is_http { "http" } else { scheme }
    ))
}

/// `socksProxyFamily(proxy)`.
pub fn socks_proxy_family(proxy: Option<&JsValue>) -> u8 {
    let Some(p) = proxy else {
        return 0;
    };
    let mut host = str_or_empty(p.get("host"));
    if let Some(raw) = p.get("url").filter(|v| v.truthy()) {
        match url::Url::parse(&raw.to_js_string()) {
            Ok(u) => host = u.host_str().unwrap_or("").to_string(),
            Err(_) => return 0,
        }
    }
    ip_family(&normalize_socks_host(&host))
}

/// `proxyBlockedReason(proxy, ipv6Enabled)`.
pub fn proxy_blocked_reason(proxy: Option<&JsValue>, ipv6_enabled: bool) -> Option<&'static str> {
    (socks_proxy_family(proxy) == 6 && !ipv6_enabled).then_some("ipv6_disabled")
}

/// `boundProxyUrl(proxy)`: `""` for local egress, policy check, then `socksProxyUrl(proxy)`.
pub fn bound_proxy_url(
    proxy: Option<&JsValue>,
    ipv6_enabled: bool,
) -> Result<String, ProxyUrlError> {
    if is_local_egress_proxy(proxy) {
        return Ok(String::new());
    }
    if proxy_blocked_reason(proxy, ipv6_enabled).is_some() {
        return Err(ProxyUrlError::Ipv6Disabled);
    }
    socks_proxy_url(proxy, "socks5h")
}

/// `socksProxyEndpoint(proxy)`: `host:port` only, never userinfo.
pub fn socks_proxy_endpoint(proxy: Option<&JsValue>) -> Option<String> {
    let p = proxy?;
    if p.get("host").is_some_and(JsValue::truthy) && p.get("port").is_some_and(JsValue::truthy) {
        let e = socks_endpoint(
            &str_or_empty(p.get("host")),
            p.get("port").unwrap_or(&JsValue::Null),
        );
        return (!e.is_empty()).then_some(e);
    }
    let raw = p.get("url").filter(|v| v.truthy())?;
    let u = url::Url::parse(&raw.to_js_string()).ok()?;
    let port = match u.port() {
        Some(p) => JsValue::Number(f64::from(p)),
        None => JsValue::Number(if u.scheme() == "http" { 80.0 } else { 1080.0 }),
    };
    let e = socks_endpoint(u.host_str().unwrap_or(""), &port);
    (!e.is_empty()).then_some(e)
}
