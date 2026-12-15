//! Client IP for rate limiting (http/client-ip.mjs). nginx overwrites `X-Real-IP` / `X-Forwarded-For`
//! with `$remote_addr`, so the headers are trusted when present; otherwise the socket peer is used.

use crate::jscompat_local::string::js_trim;

/// `clientIp(req)`: `x-real-ip`, else the first `x-forwarded-for` entry, else the peer address;
/// a leading `::ffff:` (IPv4-mapped) is removed.
pub fn client_ip(
    x_real_ip: Option<&str>,
    x_forwarded_for: Option<&str>,
    peer: Option<&str>,
) -> String {
    let real = js_trim(x_real_ip.unwrap_or(""));
    if !real.is_empty() {
        return normalize_ip(real);
    }
    let fwd = x_forwarded_for
        .unwrap_or("")
        .split(',')
        .next()
        .unwrap_or("");
    let fwd = js_trim(fwd);
    if !fwd.is_empty() {
        return normalize_ip(fwd);
    }
    normalize_ip(peer.unwrap_or(""))
}

/// `cameThroughProxy(req)`.
pub fn came_through_proxy(x_real_ip: Option<&str>, x_forwarded_for: Option<&str>) -> bool {
    !js_trim(x_real_ip.unwrap_or("")).is_empty()
        || !js_trim(x_forwarded_for.unwrap_or("")).is_empty()
}

fn normalize_ip(value: &str) -> String {
    let ip = js_trim(value);
    ip.strip_prefix("::ffff:").unwrap_or(ip).to_owned()
}

/// Convenience over an `http::HeaderMap`-like lookup.
pub fn client_ip_from<'a>(header: impl Fn(&str) -> Option<&'a str>, peer: Option<&str>) -> String {
    client_ip(header("x-real-ip"), header("x-forwarded-for"), peer)
}
