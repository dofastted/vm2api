//! Exit geolocation through the proxy — `lookupProxyGeo` / `lookupProxyGeoV6` / `normalizeGeoPayload`
//! (vm/proxy-geo.mjs). The request leaves through the proxy (`socks5h`: the exit resolves the
//! name), so the answer describes the exit IP the upstream sees. Production endpoints are the
//! defaults below; tests run them against loopback fakes (the dialer refuses anything else).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Map, Value, json};

use crate::agent::{HttpTunnelError, ProxyKind, ProxyUrl, http_connect, socks_connect};
use crate::httpc::{Head, HeadError, read_body, request_bytes, send_and_read_head};
use crate::nodeio::{BoxStream, Dialer, NodeError};
use crate::tls::{Trust, verified_handshake};

pub const DEFAULT_GEO_ENDPOINT: &str = "http://ip-api.com/json/?fields=status,message,query,country,countryCode,regionName,city,timezone,isp";
pub const DEFAULT_GEO_HTTPS_FALLBACK: &str = "https://ipapi.co/json/";
pub const DEFAULT_GEO_TIMEOUT_MS: u64 = 8000;
pub const DEFAULT_GEO_V6_IP_ENDPOINT: &str = "https://ipv6.icanhazip.com";
pub const DEFAULT_GEO_V6_LOOKUP_ENDPOINT: &str = "http://ip-api.com/json/{ip}?fields=status,message,query,country,countryCode,regionName,city,timezone,isp";

/// `{ ok: true, geo }` / `{ ok: false, error }` as a JSON value (Node's shape).
pub type GeoResult = Value;

fn ok_geo(geo: Value) -> Value {
    json!({ "ok": true, "geo": geo })
}
fn err(e: impl Into<String>) -> Value {
    json!({ "ok": false, "error": e.into() })
}

/// The env overrides `lookupProxyGeo*` read (`KIN_PROXY_GEO_URL`, `KIN_PROXY_GEO_V6_IP_URL`,
/// `KIN_PROXY_GEO_V6_URL`, `KIN_PROXY_GEO_V6_LOOKUP_MODE`).
#[derive(Clone, Debug, Default)]
pub struct GeoEnv {
    pub geo_url: Option<String>,
    pub v6_ip_url: Option<String>,
    pub v6_url: Option<String>,
    pub v6_lookup_mode: Option<String>,
}

impl GeoEnv {
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Self {
        let nz = |k: &str| get(k).filter(|v| !v.is_empty());
        Self {
            geo_url: nz("KIN_PROXY_GEO_URL"),
            v6_ip_url: nz("KIN_PROXY_GEO_V6_IP_URL"),
            v6_url: nz("KIN_PROXY_GEO_V6_URL"),
            v6_lookup_mode: nz("KIN_PROXY_GEO_V6_LOOKUP_MODE"),
        }
    }
}

/// `geoLookup` / `geoV6Lookup` (injectable like Node's constructor options).
#[async_trait]
pub trait GeoLookup: Send + Sync {
    async fn v4(&self, proxy_url: &str, timeout_ms: Option<f64>) -> GeoResult;
    async fn v6(&self, proxy_url: &str, timeout_ms: Option<f64>) -> GeoResult;
}

/// The production lookups.
pub struct HttpGeo {
    pub dialer: Arc<dyn Dialer>,
    pub trust: Trust,
    pub env: GeoEnv,
}

#[async_trait]
impl GeoLookup for HttpGeo {
    async fn v4(&self, proxy_url: &str, timeout_ms: Option<f64>) -> GeoResult {
        lookup_proxy_geo(self, proxy_url, None, timeout_ms, None).await
    }
    async fn v6(&self, proxy_url: &str, timeout_ms: Option<f64>) -> GeoResult {
        lookup_proxy_geo_v6(self, proxy_url, timeout_ms, None).await
    }
}

/// `text(value)`: `String(value ?? '').trim() || null` (JSON values stringified like JS).
fn text(v: Option<&Value>) -> Option<String> {
    let s = match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => {
            vm2_slot::jscompat_local::json::js_number_to_string(n.as_f64().unwrap_or(f64::NAN))
        }
        Some(Value::Array(a)) => a
            .iter()
            .map(|x| text(Some(x)).unwrap_or_default())
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".into(),
    };
    let t = vm2_slot::jscompat_local::json::js_trim(&s).to_string();
    (!t.is_empty()).then_some(t)
}

fn js_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// `a || b || c` over JSON values.
fn first<'a>(o: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    let mut last = None;
    for k in keys {
        let v = o.get(*k);
        if js_truthy(v) {
            return v;
        }
        last = v;
    }
    last
}

/// `normalizeGeoPayload(payload)`: `None` = no usable answer, `Some(Err(msg))` = provider error.
pub fn normalize_geo_payload(payload: &Value) -> Option<Result<Value, String>> {
    let o = payload.as_object()?;
    if text(o.get("status"))
        .map(|s| s.to_lowercase())
        .unwrap_or_default()
        == "fail"
        || o.get("status")
            .and_then(Value::as_str)
            .is_some_and(|s| s.to_lowercase() == "fail")
    {
        return Some(Err(
            text(o.get("message")).unwrap_or_else(|| "geo_lookup_failed".into())
        ));
    }
    let tz_raw = first(o, &["timezone", "time_zone", "timeZone"]);
    let timezone = vm2_core::routing::tz::valid_timezone(tz_raw);
    let ip = text(first(o, &["query", "ip"]));
    let country = text(first(o, &["country", "country_name"]));
    let country_code = text(first(o, &["countryCode", "country_code", "country"]))
        .map(|c| crate::anthropic::utf16_slice(&c, 8))
        .filter(|c| !c.is_empty());
    let region = text(first(o, &["regionName", "region", "region_name"]));
    let city = text(o.get("city"));
    let isp = text(first(o, &["isp", "org", "asn"]));
    if ip.is_none() && country.is_none() && timezone.is_empty() {
        return None;
    }
    Some(Ok(json!({
        "ip": ip,
        "country": country,
        "country_code": country_code,
        "region": region,
        "city": city,
        "isp": isp,
        "timezone": if timezone.is_empty() { Value::Null } else { Value::String(timezone) },
    })))
}

/// `parsePlaintextIp(body)`.
pub fn parse_plaintext_ip(body: &str) -> Option<String> {
    let t = vm2_slot::jscompat_local::json::js_trim(body);
    if t.is_empty() {
        return None;
    }
    t.split(char::is_whitespace)
        .next()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// A fetched response: status, ok, body (only read when the caller asks).
struct Fetched {
    head: Head,
    body: Result<Vec<u8>, String>,
    url: String,
}

/// `fetchThroughProxy(url, proxyUrl, { timeoutMs, accept })`: node-fetch GET (redirect follow, up
/// to 20, compress) through `createProxyAgent(socks5→socks5h)`; transport failures come back as
/// `geo_transport_error:<message 120>`.
async fn fetch_through_proxy(
    g: &HttpGeo,
    url: &str,
    proxy_url: &str,
    timeout_ms: Option<f64>,
    accept: &str,
) -> Result<Fetched, String> {
    let ms = timeout_ms
        .filter(|n| n.is_finite() && *n != 0.0)
        .unwrap_or(DEFAULT_GEO_TIMEOUT_MS as f64)
        .max(1000.0);
    let deadline = Duration::from_millis(ms as u64);
    let proxy = if proxy_url.is_empty() {
        None
    } else {
        let geo_url = replace_socks5(proxy_url);
        match ProxyUrl::parse(&geo_url) {
            Some(p) => Some(p),
            // `createProxyAgent` throws inside fetchThroughProxy, before the try: the lookup rejects.
            None => {
                return Err(format!(
                    "geo_transport_error:{}",
                    "unsupported proxy scheme"
                ));
            }
        }
    };
    let run = async {
        let mut current = url.to_string();
        for _ in 0..=20 {
            let fetched = fetch_once(g, &current, proxy.as_ref(), accept).await?;
            if matches!(fetched.head.status, 301 | 302 | 303 | 307 | 308) {
                if let Some(loc) = fetched.head.header("location") {
                    if let Ok(next) = url::Url::parse(&current).and_then(|b| b.join(loc)) {
                        current = next.to_string();
                        continue;
                    }
                }
            }
            return Ok(fetched);
        }
        Err(format!("maximum redirect reached at: {current}"))
    };
    match tokio::time::timeout(deadline, run).await {
        Err(_) => Err(geo_transport("The user aborted a request.")),
        Ok(Err(m)) => Err(geo_transport(&m)),
        Ok(Ok(f)) => Ok(f),
    }
}

fn geo_transport(msg: &str) -> String {
    format!(
        "geo_transport_error:{}",
        crate::anthropic::utf16_slice(msg, 120)
    )
}

/// `String(proxyUrl).replace(/^socks5:/i, 'socks5h:')`.
fn replace_socks5(u: &str) -> String {
    if u.as_bytes()
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"socks5:"))
    {
        format!("socks5h:{}", &u[7..])
    } else {
        u.to_string()
    }
}

async fn fetch_once(
    g: &HttpGeo,
    url: &str,
    proxy: Option<&ProxyUrl>,
    accept: &str,
) -> Result<Fetched, String> {
    let u = url::Url::parse(url).map_err(|_| "Invalid URL".to_string())?;
    let https = u.scheme() == "https";
    if !https && u.scheme() != "http" {
        return Err("Only HTTP(S) protocols are supported".into());
    }
    let host = u
        .host_str()
        .unwrap_or("")
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let port = u
        .port_or_known_default()
        .unwrap_or(if https { 443 } else { 80 });
    // node-fetch reports `request.url` (the parsed, serialised URL: `https://host/`).
    let href = u.as_str().to_string();
    let failed = |reason: &str| format!("request to {href} failed, reason: {reason}");
    let tcp = match proxy {
        None => g
            .dialer
            .connect(&host, port)
            .await
            .map(|(s, _)| s)
            .map_err(|e: NodeError| failed(&e.message))?,
        Some(p) => match p.kind {
            ProxyKind::Http => match http_connect(&*g.dialer, p, &host, port).await {
                Ok(s) => s,
                Err(HttpTunnelError::Status(code)) => {
                    return Ok(Fetched {
                        head: Head {
                            status: code,
                            headers: Vec::new(),
                        },
                        body: Ok(Vec::new()),
                        url: url.to_string(),
                    });
                }
                Err(HttpTunnelError::Io(e)) => return Err(failed(&e.message)),
            },
            ProxyKind::Socks5 | ProxyKind::Socks5h => {
                socks_connect(&*g.dialer, p, &host, port, None)
                    .await
                    .map_err(|e| failed(&e.message))?
            }
        },
    };
    let mut io: BoxStream = if https {
        match verified_handshake(tcp, &host, &g.trust).await {
            Ok(s) => Box::new(s),
            Err(e) => return Err(failed(&e.message)),
        }
    } else {
        Box::new(tcp)
    };
    let req = request_bytes(&u, &[("accept", accept)], true);
    let (head, have) = match send_and_read_head(&mut *io, &req).await {
        Ok(h) => h,
        Err(HeadError::HangUp) => return Err(failed("socket hang up")),
        Err(HeadError::Parse) => return Err(failed("Parse Error: Expected HTTP/")),
        Err(HeadError::Io(e)) => return Err(failed(&e.message)),
    };
    let body = read_body(&mut *io, &head, have).await;
    Ok(Fetched {
        head,
        body,
        url: href.clone(),
    })
}

fn v6_mode(explicit: Option<&str>, env: &GeoEnv) -> String {
    explicit
        .map(str::to_string)
        .filter(|s| !s.is_empty())
        .or_else(|| env.v6_lookup_mode.clone())
        .unwrap_or_else(|| "proxy".into())
}

/// `lookupGeoOnce(url, proxyUrl, ...)` → `(result, terminal)`.
async fn lookup_geo_once(
    g: &HttpGeo,
    url: &str,
    proxy_url: &str,
    timeout_ms: Option<f64>,
    ipv6_mode: Option<&str>,
) -> (Value, bool) {
    let res = match fetch_through_proxy(g, url, proxy_url, timeout_ms, "application/json").await {
        Ok(r) => r,
        Err(e) => {
            if !proxy_url.is_empty()
                && url == DEFAULT_GEO_ENDPOINT
                && v6_mode(ipv6_mode, &g.env) == "control-plane"
            {
                let r = Box::pin(lookup_proxy_geo_v6(
                    g,
                    proxy_url,
                    timeout_ms,
                    Some("control-plane"),
                ))
                .await;
                return (r, true);
            }
            return (err(e), false);
        }
    };
    if !(200..300).contains(&res.head.status) {
        return (err(format!("geo_http_{}", res.head.status)), false);
    }
    let body = match res.body {
        Ok(b) => b,
        Err(m) => {
            return (
                err(format!(
                    "geo_bad_payload:{}",
                    crate::anthropic::utf16_slice(
                        &format!(
                            "Invalid response body while trying to fetch {}: {m}",
                            res.url
                        ),
                        120
                    )
                )),
                false,
            );
        }
    };
    let text_body = String::from_utf8_lossy(&body).into_owned();
    let payload: Value = match serde_json::from_str(&text_body) {
        Ok(v) => v,
        Err(_) => {
            let reason = crate::jsonerr::v8_json_parse_error(&text_body);
            return (
                err(format!(
                    "geo_bad_payload:{}",
                    crate::anthropic::utf16_slice(
                        &format!("invalid json response body at {} reason: {reason}", res.url),
                        120
                    )
                )),
                false,
            );
        }
    };
    match normalize_geo_payload(&payload) {
        None => (err("geo_empty_payload"), false),
        Some(Err(e)) => (err(e), false),
        Some(Ok(geo)) => (ok_geo(geo), false),
    }
}

/// `lookupProxyGeo(proxyUrl, { endpoint, timeoutMs, ipv6Mode })`.
pub async fn lookup_proxy_geo(
    g: &HttpGeo,
    proxy_url: &str,
    endpoint: Option<&str>,
    timeout_ms: Option<f64>,
    ipv6_mode: Option<&str>,
) -> GeoResult {
    let url = endpoint
        .map(str::to_string)
        .or_else(|| g.env.geo_url.clone())
        .unwrap_or_else(|| DEFAULT_GEO_ENDPOINT.into());
    let (first, terminal) = lookup_geo_once(g, &url, proxy_url, timeout_ms, ipv6_mode).await;
    if terminal {
        return first;
    }
    let ok = first.get("ok") == Some(&Value::Bool(true));
    if ok || proxy_url.is_empty() || url != DEFAULT_GEO_ENDPOINT {
        return first;
    }
    let e = first
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if e != "geo_http_403" && !e.starts_with("geo_transport_error") {
        return first;
    }
    let (second, _) =
        lookup_geo_once(g, DEFAULT_GEO_HTTPS_FALLBACK, proxy_url, timeout_ms, None).await;
    if second.get("ok") == Some(&Value::Bool(true)) {
        second
    } else {
        err(e)
    }
}

fn same_ipv6(a: &str, b: &str) -> bool {
    match (
        a.parse::<std::net::Ipv6Addr>(),
        b.parse::<std::net::Ipv6Addr>(),
    ) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// `encodeURIComponent` for an IP literal.
fn enc(s: &str) -> String {
    vm2_slot::socks::encode_uri_component(s)
}

fn geo_lookup_endpoint_for_ip(ip: &str, template: &str) -> String {
    let base = vm2_slot::jscompat_local::json::js_trim(template);
    let fields = "?fields=status,message,query,country,countryCode,regionName,city,timezone,isp";
    if base.contains("{ip}") {
        return base.replacen("{ip}", &enc(ip), 1);
    }
    if base.ends_with('/') {
        return format!("{base}{}{fields}", enc(ip));
    }
    if base.contains('?') {
        return format!("{base}&query={}", enc(ip));
    }
    format!("{base}/{}{fields}", enc(ip))
}

/// `lookupProxyGeoV6(proxyUrl, { lookupMode })`.
pub async fn lookup_proxy_geo_v6(
    g: &HttpGeo,
    proxy_url: &str,
    timeout_ms: Option<f64>,
    lookup_mode: Option<&str>,
) -> GeoResult {
    let mode = v6_mode(lookup_mode, &g.env);
    if mode != "proxy" && mode != "control-plane" {
        return err("geo_ipv6_invalid_lookup_mode");
    }
    let ip_url = g
        .env
        .v6_ip_url
        .clone()
        .unwrap_or_else(|| DEFAULT_GEO_V6_IP_ENDPOINT.into());
    let res = match fetch_through_proxy(g, &ip_url, proxy_url, timeout_ms, "text/plain,*/*").await {
        Ok(r) => r,
        Err(e) => return err(e),
    };
    if !(200..300).contains(&res.head.status) {
        return err(format!("geo_ipv6_http_{}", res.head.status));
    }
    let body = match res.body {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(m) => {
            return err(format!(
                "geo_ipv6_bad_ip_payload:{}",
                crate::anthropic::utf16_slice(&m, 120)
            ));
        }
    };
    let Some(ip) = parse_plaintext_ip(&body) else {
        return err("geo_ipv6_empty_ip");
    };
    if vm2_slot::socks::ip_family(&ip) == 4 {
        return err("geo_ipv6_got_ipv4");
    }
    if vm2_slot::socks::ip_family(&ip) != 6 {
        return err("geo_ipv6_invalid_ip");
    }
    let geo_url = match &g.env.v6_url {
        Some(custom) => custom.replace("{ip}", &enc(&ip)),
        None => geo_lookup_endpoint_for_ip(&ip, DEFAULT_GEO_V6_LOOKUP_ENDPOINT),
    };
    let via = if mode == "control-plane" {
        ""
    } else {
        proxy_url
    };
    let r = Box::pin(lookup_proxy_geo(
        g,
        via,
        Some(&geo_url),
        timeout_ms,
        Some("proxy"),
    ))
    .await;
    if r.get("ok") != Some(&Value::Bool(true)) {
        return r;
    }
    let returned = r
        .pointer("/geo/ip")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if vm2_slot::socks::ip_family(&returned) == 4 {
        return err("geo_ipv6_got_ipv4");
    }
    if !same_ipv6(&returned, &ip) {
        return err("geo_ipv6_ip_mismatch");
    }
    let mut geo = r["geo"].clone();
    geo["ip"] = Value::String(ip);
    ok_geo(geo)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_socks5_utf8_multibyte_does_not_panic() {
        assert_eq!(replace_socks5("中文代理"), "中文代理");
        assert_eq!(
            replace_socks5("SOCKS5://1.2.3.4:1080"),
            "socks5h://1.2.3.4:1080"
        );
    }
}
